//! Remote delegates end to end against a simulated delegate host: the origin's
//! `hc` reaches host B's real `remote` verbs in process, and host B's local
//! `hc` is a small terminal table. No network and no real Herdr.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use clap::Parser;
use serde_json::{Value, json};

use super::adapter::{
    App, AppSnapshot, AppSpace, AppTab, AppTerm, CoreInfo, Exec, ExecReply, Hc, HcError, Listing,
    MachineInfo, RunSpec, SendOutcome, Term,
};
use super::caller::Caller;
use super::cli::{self, CoordCommand};
use super::host::{self, Filing};
use super::ids::{TaskId, WsId};
use super::kinds::{AttachmentMode, Kind, ResType};
use super::paths::CoordPaths;
use super::remote::{Host, HostIncarnation};
use super::rules::{self, Facts};
use super::state::TaskState;
use super::{Ctx, error, ingest, place, reconcile, release};

const MACHINE: &str = "host-b";
const ORIGIN: &str = "core-a";
const CORE_B: &str = "core-b";
const NOW: u64 = 1_800_000_000_000;

type Tamper = Box<dyn Fn(&str, &mut Value) + Send>;

/// Both machines as the tests see them.
struct World {
    /// Host B's terminals by local address.
    terms: BTreeMap<String, Term>,
    /// The origin's own terminals.
    local: BTreeMap<String, Term>,
    /// The origin's app view, remote spaces included.
    spaces: Vec<AppSpace>,
    next: u32,
    /// Host B's local `hc` mutations.
    host_calls: Vec<String>,
    /// Host verbs and app commands the origin issued.
    execs: Vec<String>,
    sends: Vec<(String, String)>,
    runs: Vec<RunSpec>,
    run_mode: &'static str,
    machine_state: String,
    machine_id: String,
    core_b: String,
    tamper: Option<Tamper>,
    fail_once: Vec<String>,
    truncate: Option<String>,
    /// The origin's `herdr-app ls` fails.
    app_down: bool,
    /// Host B's next this many `hc get`s of an agent report no foreground yet.
    fg_pending: u32,
    /// Host B reports this program as every agent's settled foreground.
    fg_program: Option<String>,
    pid: u32,
}
type Shared = Arc<Mutex<World>>;

fn term_json(address: &str, labels: Value, pid: u32, created_ms: u64, program: &str) -> Term {
    serde_json::from_value(json!({
        "address": address, "state": "live",
        "status": {"state": "idle", "app": "omp", "kind": null, "msg": null},
        "status_ms": NOW, "turn": 1, "reported": true, "labels": labels,
        "pid": pid, "created_ms": created_ms, "cwd": "/",
        "foreground": {"pid": pid, "name": program, "cwd": "/"},
        "reason": null, "name": null
    }))
    .unwrap()
}
fn unavailable() -> anyhow::Error {
    HcError {
        kind: Some("unavailable".into()),
        text: r#"{"error":{"kind":"unavailable"}}"#.into(),
    }
    .into()
}

/// Host B's local `hc`.
struct HostHc(Shared);
impl Hc for HostHc {
    fn run(&self, _: &RunSpec) -> Result<Term> {
        unreachable!("a host never starts terminals")
    }
    fn get(&self, terminal: &str) -> Result<Option<Term>> {
        let mut w = self.0.lock().unwrap();
        let Some(mut term) = w.terms.get(terminal).cloned() else {
            return Ok(None);
        };
        if terminal != "t0" {
            if let (Some(name), Some(fg)) = (w.fg_program.clone(), term.foreground.as_mut()) {
                fg.name = name;
            }
            if w.fg_pending > 0 {
                w.fg_pending -= 1;
                term.foreground = None;
            }
        }
        Ok(Some(term))
    }
    fn list(&self, _: bool, _: Option<(&str, &str)>) -> Result<Vec<String>> {
        Ok(self.0.lock().unwrap().terms.keys().cloned().collect())
    }
    fn send(&self, _: &str, _: &str) -> Result<SendOutcome> {
        unreachable!("a host never sends")
    }
    fn send_command(&self, _: &str, _: &str) -> Command {
        unreachable!("a host never sends")
    }
    fn label(&self, terminal: &str, labels: &[(&str, &str)]) -> Result<()> {
        let mut w = self.0.lock().unwrap();
        w.host_calls.push(format!("label {terminal} {labels:?}"));
        let term = w.terms.get_mut(terminal).expect("labelled terminal");
        for (k, v) in labels {
            term.labels.insert((*k).into(), (*v).into());
        }
        Ok(())
    }
    fn kill(&self, terminal: &str) -> Result<()> {
        let mut w = self.0.lock().unwrap();
        w.host_calls.push(format!("kill {terminal}"));
        w.terms.get_mut(terminal).expect("killed terminal").state = "finished".into();
        Ok(())
    }
    fn rm(&self, terminal: &str) -> Result<()> {
        let mut w = self.0.lock().unwrap();
        w.host_calls.push(format!("rm {terminal}"));
        w.terms.remove(terminal);
        Ok(())
    }
    fn events_command(&self) -> Command {
        Command::new("false")
    }
    fn core(&self) -> Result<CoreInfo> {
        Ok(CoreInfo {
            id: self.0.lock().unwrap().core_b.clone(),
            name: Some(MACHINE.into()),
        })
    }
}

#[derive(Parser)]
struct Parsed {
    #[command(flatten)]
    coord: cli::CoordArgs,
}
fn remote_args(argv: impl IntoIterator<Item = String>) -> cli::RemoteArgs {
    let parsed =
        Parsed::try_parse_from(std::iter::once("kit-coord".to_owned()).chain(argv)).unwrap();
    let CoordCommand::Remote(args) = parsed.coord.command else {
        unreachable!("a remote verb")
    };
    args
}

/// `hc exec --on host-b`, served by host B's real verbs.
struct SimExec {
    world: Shared,
    root: PathBuf,
}
impl Exec for SimExec {
    fn exec(
        &self,
        machine: &str,
        argv: &[String],
        input: Option<&[u8]>,
        _: u64,
    ) -> Result<ExecReply> {
        assert_eq!(machine, MACHINE);
        let at = argv.iter().position(|a| a == "remote").expect("remote verb");
        let verb = argv[at + 1].clone();
        {
            let mut w = self.world.lock().unwrap();
            if w.machine_state != "connected" {
                return Err(unavailable());
            }
            w.execs.push(verb.clone());
            if let Some(i) = w.fail_once.iter().position(|v| *v == verb) {
                w.fail_once.remove(i);
                anyhow::bail!("connection lost during {verb}");
            }
        }
        let args = remote_args(argv[at..].iter().cloned());
        let ctx = host_ctx(&self.root, self.world.clone());
        let input = input.unwrap_or_default().to_vec();
        let (mut value, code) = match host::serve(&ctx, None, &args, &mut || Ok(input.clone())) {
            Ok(v) => (v, 0),
            Err(e) => {
                let (code, exit) = error::exit_of(&e);
                (kit_core::error::json(&e, code), exit)
            }
        };
        let w = self.world.lock().unwrap();
        if let Some(tamper) = &w.tamper {
            tamper(&verb, &mut value);
        }
        Ok(ExecReply {
            code: Some(code),
            stdout: serde_json::to_vec(&value)?,
            stderr: Vec::new(),
            timed_out: false,
            truncated: w.truncate.as_deref() == Some(verb.as_str()),
        })
    }
}

/// The origin's `hc`: its own terminals plus federated `host-b/tN` addresses.
struct OriginHc {
    world: Shared,
    host_root: PathBuf,
}
fn remote_local(address: &str) -> Option<&str> {
    address.strip_prefix("host-b/")
}
impl Hc for OriginHc {
    fn run(&self, spec: &RunSpec) -> Result<Term> {
        let mut w = self.world.lock().unwrap();
        assert_eq!(spec.on.as_deref(), Some(MACHINE));
        w.runs.push(spec.clone());
        match w.run_mode {
            "name_taken" => {
                return Err(HcError {
                    kind: Some("name_taken".into()),
                    text: r#"{"error":{"kind":"name_taken"}}"#.into(),
                }
                .into());
            }
            "unavailable" => return Err(unavailable()),
            _ => {}
        }
        w.next += 1;
        let local = format!("t{}", w.next);
        let labels: BTreeMap<_, _> = spec.labels.iter().cloned().collect();
        let program = Path::new(&spec.argv[0])
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let pid = w.pid;
        // The agent writes its session file into the host's session directory.
        if let Some(at) = spec.argv.iter().position(|a| a == "--session-dir") {
            let dir = Path::new(&spec.argv[at + 1]);
            std::fs::write(dir.join(format!("2026-01-01_sess-{local}.jsonl")), "{}\n").unwrap();
        }
        let mut term = term_json(
            &local,
            json!(labels),
            pid,
            5000 + u64::from(w.next),
            &program,
        );
        term.cwd = spec.cwd.to_string_lossy().into_owned();
        term.name = Some(spec.name.clone());
        w.terms.insert(local.clone(), term.clone());
        let address = format!("{MACHINE}/{local}");
        let space = format!("{MACHINE}/{}", labels["herdr.space"]);
        if let Some(s) = w.spaces.iter_mut().find(|s| s.id == space) {
            s.tabs.push(AppTab {
                id: format!("{MACHINE}/tab-{local}"),
                name: "tab".into(),
                terminals: vec![AppTerm {
                    terminal: address.clone(),
                    pane: "p".into(),
                }],
            });
        }
        if w.run_mode == "lost" {
            anyhow::bail!("connection reset before the run reply");
        }
        term.address = address;
        Ok(term)
    }
    fn get(&self, terminal: &str) -> Result<Option<Term>> {
        let w = self.world.lock().unwrap();
        let Some(local) = remote_local(terminal) else {
            return Ok(w.local.get(terminal).cloned());
        };
        if w.machine_state != "connected" {
            return Err(unavailable());
        }
        Ok(w.terms.get(local).cloned().map(|mut t| {
            t.address = terminal.into();
            t
        }))
    }
    fn list(&self, all: bool, label: Option<(&str, &str)>) -> Result<Vec<String>> {
        Ok(self.listing(all, label)?.terminals)
    }
    fn listing(&self, _: bool, label: Option<(&str, &str)>) -> Result<Listing> {
        let w = self.world.lock().unwrap();
        let matches = |t: &Term| label.is_none_or(|(k, v)| t.label(k) == Some(v));
        let mut terminals: Vec<String> = w
            .local
            .iter()
            .filter(|(_, t)| matches(t))
            .map(|(a, _)| a.clone())
            .collect();
        let mut unreachable = Vec::new();
        if w.machine_state == "connected" {
            terminals.extend(
                w.terms
                    .iter()
                    .filter(|(_, t)| matches(t))
                    .map(|(a, _)| format!("{MACHINE}/{a}")),
            );
        } else {
            unreachable.push(MachineInfo {
                name: MACHINE.into(),
                id: None,
                state: w.machine_state.clone(),
            });
        }
        Ok(Listing {
            terminals,
            unreachable,
        })
    }
    fn send(&self, terminal: &str, text: &str) -> Result<SendOutcome> {
        self.world
            .lock()
            .unwrap()
            .sends
            .push((terminal.into(), text.into()));
        Ok(SendOutcome {
            turn: 2,
            started: Some(true),
            status: None,
        })
    }
    fn send_command(&self, _: &str, _: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", r#"printf '{"turn":2,"started":true,"status":null}'"#]);
        cmd
    }
    fn label(&self, terminal: &str, labels: &[(&str, &str)]) -> Result<()> {
        let local = remote_local(terminal).expect("only remote terminals are relabelled here");
        HostHc(self.world.clone()).label(local, labels)
    }
    fn kill(&self, terminal: &str) -> Result<()> {
        panic!("the origin never kills {terminal} itself")
    }
    fn rm(&self, terminal: &str) -> Result<()> {
        panic!("the origin never removes {terminal} itself")
    }
    fn events_command(&self) -> Command {
        Command::new("false")
    }
    fn executor(&self) -> Arc<dyn Exec> {
        Arc::new(SimExec {
            world: self.world.clone(),
            root: self.host_root.clone(),
        })
    }
    fn machines(&self) -> Result<Vec<MachineInfo>> {
        let w = self.world.lock().unwrap();
        Ok(vec![MachineInfo {
            name: MACHINE.into(),
            id: Some(w.machine_id.clone()),
            state: w.machine_state.clone(),
        }])
    }
    fn core(&self) -> Result<CoreInfo> {
        Ok(CoreInfo {
            id: ORIGIN.into(),
            name: Some("host-a".into()),
        })
    }
}

/// The origin's app view.
struct SimApp(Shared);
impl App for SimApp {
    fn ls(&self) -> Result<AppSnapshot> {
        let w = self.0.lock().unwrap();
        anyhow::ensure!(!w.app_down, "herdr-app is not running");
        Ok(AppSnapshot {
            spaces: w.spaces.clone(),
        })
    }
    fn command(&self, name: &str, args: Value) -> Result<Value> {
        let mut w = self.0.lock().unwrap();
        let id = args["id"].as_str().unwrap_or_default().to_owned();
        w.execs.push(format!("app {name} {id}"));
        if name == "tab.close" {
            for s in &mut w.spaces {
                s.tabs.retain(|t| t.id != id);
            }
        }
        Ok(json!({}))
    }
}

fn host_ctx(root: &Path, world: Shared) -> Ctx {
    Ctx {
        root: root.into(),
        paths: CoordPaths::new(root),
        hc: Box::new(HostHc(world)),
        app: Box::new(super::adapter::fake::FakeApp::default()),
        clock: Box::new(|| NOW),
        op: "host".into(),
        cause: None,
        path: super::stub_path(root),
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = kit_core::git_env::git()
        .env("HOME", dir)
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Env {
    world: Shared,
    a: tempfile::TempDir,
    b: tempfile::TempDir,
    /// A checkout on host B under its allowed root.
    repo: PathBuf,
    clock: Arc<AtomicU64>,
}
impl Env {
    fn new() -> Env {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let work = std::fs::canonicalize(b.path()).unwrap().join("work");
        let repo = work.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "x",
            ],
        );
        let host = CoordPaths::new(b.path());
        host.ensure().unwrap();
        std::fs::write(
            host.dir.join("delegate.json"),
            json!({"origins":{ORIGIN:{"name":"host-a","cwd_roots":[work],
                "roles":["coord-default","claude-role","spent","unsigned"]}}})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            host.roles.join("claude-role.md"),
            "---\nharness: claude\nstart: claude {brief}\nsession: none\n---\nBody\n",
        )
        .unwrap();
        for (name, model) in [
            ("spent", "anthropic/claude-opus-5-5"),
            ("unsigned", "github-copilot/gpt-6"),
        ] {
            std::fs::write(
                host.roles.join(format!("{name}.md")),
                format!("---\nharness: omp\nmodel: {model}\nstart: omp --session-dir {{session_dir}} {{brief}}\nsession: dir\n---\nBody\n"),
            )
            .unwrap();
        }
        let origin = CoordPaths::new(a.path());
        origin.ensure().unwrap();
        std::fs::write(
            origin.dir.join("machines.json"),
            json!({"machines":{MACHINE:{"core_id":CORE_B,
                "cli":["/path/to/kit-coord","--data-dir","/path/to/root"]}}})
            .to_string(),
        )
        .unwrap();
        let person = term_json("t0", json!({}), 1, 1, "bash");
        let world = World {
            terms: BTreeMap::from([("t0".to_owned(), person)]),
            local: BTreeMap::new(),
            spaces: vec![AppSpace {
                id: format!("{MACHINE}/sp1"),
                name: "Repo".into(),
                folder: repo.to_string_lossy().into_owned(),
                machine: Some(MACHINE.into()),
                tabs: vec![AppTab {
                    id: format!("{MACHINE}/tab-person"),
                    name: "shell".into(),
                    terminals: vec![AppTerm {
                        terminal: format!("{MACHINE}/t0"),
                        pane: "p".into(),
                    }],
                }],
            }],
            next: 0,
            host_calls: Vec::new(),
            execs: Vec::new(),
            sends: Vec::new(),
            runs: Vec::new(),
            run_mode: "ok",
            machine_state: "connected".into(),
            machine_id: CORE_B.into(),
            core_b: CORE_B.into(),
            tamper: None,
            fail_once: Vec::new(),
            truncate: None,
            app_down: false,
            fg_pending: 0,
            fg_program: None,
            pid: std::process::id(),
        };
        Env {
            world: Arc::new(Mutex::new(world)),
            a,
            b,
            repo,
            clock: Arc::new(AtomicU64::new(NOW)),
        }
    }
    fn w(&self) -> std::sync::MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }
    fn origin(&self) -> Ctx {
        let clock = self.clock.clone();
        Ctx {
            root: self.a.path().into(),
            paths: CoordPaths::new(self.a.path()),
            hc: Box::new(OriginHc {
                world: self.world.clone(),
                host_root: self.b.path().into(),
            }),
            app: Box::new(SimApp(self.world.clone())),
            clock: Box::new(move || clock.load(Ordering::SeqCst)),
            op: "origin".into(),
            cause: None,
            path: super::stub_path(self.a.path()),
        }
    }
    fn host(&self) -> Ctx {
        host_ctx(self.b.path(), self.world.clone())
    }
    fn later(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }
    fn ws(&self, ctx: &Ctx) -> WsId {
        let opened = place::ws_open(
            ctx,
            &person(),
            &cli::WsOpen {
                title: "Remote work".into(),
                target: "delivery".into(),
                repo: None,
                delivery_branch: None,
                purpose: None,
                request: None,
            },
        )
        .unwrap();
        WsId::parse(opened["ws"].as_str().unwrap()).unwrap()
    }
    fn args(&self, ws: &WsId, role: &str) -> cli::TaskStart {
        let brief = self.a.path().join("brief");
        std::fs::write(&brief, "Do the remote work").unwrap();
        cli::TaskStart {
            ws: ws.as_str().into(),
            rung: 3,
            reason: "repo lives there".into(),
            brief,
            role: Some(role.into()),
            rejected: vec!["1=no session".into(), "2=no space".into()],
            title: Some("Remote task".into()),
            session_of: None,
            space: Some(format!("{MACHINE}/sp1")),
            branch: None,
            base: None,
            folder: None,
            request: None,
            follows: None,
            relation: None,
            allow_exhausted: false,
            on: None,
        }
    }
    /// A running remote task.
    fn started(&self, ctx: &Ctx) -> (WsId, TaskId) {
        let ws = self.ws(ctx);
        let out = place::task_start(ctx, &person(), &self.args(&ws, "coord-default")).unwrap();
        (ws, TaskId::parse(out["task"].as_str().unwrap()).unwrap())
    }
    fn journal(&self, ctx: &Ctx) -> Vec<String> {
        ctx.journal()
            .unwrap()
            .read_after(0)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }
    fn host_dir(&self, task: &TaskId) -> PathBuf {
        CoordPaths::new(self.b.path())
            .dir
            .join("remote")
            .join(ORIGIN)
            .join(task.as_str())
    }
    /// The delegate's own `kit-coord report` or `note` on host B.
    fn report(&self, task: &TaskId, filing: Filing<'_>) -> Value {
        let ctx = self.host();
        let term = self.w().terms["t1"].clone();
        let caller = host::recognize(&ctx, "t1", &term).unwrap();
        assert!(matches!(&caller, Caller::RemoteDelegate { task: t, .. } if t == task));
        host::file(&ctx, &caller, filing).unwrap()
    }
    fn pinned(&self, ctx: &Ctx) -> Host {
        Host::pin(ctx, MACHINE).unwrap()
    }
    fn outbox_len(&self, task: &TaskId) -> usize {
        std::fs::read_dir(self.host_dir(task).join("outbox"))
            .unwrap()
            .count()
    }
}
fn person() -> Caller {
    Caller::Person { terminal: None }
}
fn code(e: &anyhow::Error) -> &'static str {
    error::exit_of(e).0
}
fn done(summary: &str) -> Filing<'_> {
    Filing::Report {
        outcome: cli::ReportKind::Done,
        summary,
        result: None,
        attach: &[],
        attach_ref: &[],
    }
}
fn kinds_of(ctx: &Ctx, kind: &str) -> Vec<super::kinds::Entry> {
    ctx.journal()
        .unwrap()
        .read_after(0)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .collect()
}

#[test]
fn remote_placement_runs_on_the_host_with_origin_labels_and_bound_incarnation() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let out = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap();
    let task = TaskId::parse(out["task"].as_str().unwrap()).unwrap();
    assert_eq!(out["terminal"], format!("{MACHINE}/t1"));
    assert_eq!(out["host"], json!({"machine": MACHINE, "core_id": CORE_B}));
    assert_eq!(out["usage"]["source"], "unknown_provider");
    let dir = env.host_dir(&task);
    {
        let w = env.w();
        let spec = &w.runs[0];
        assert_eq!(spec.name, task.as_str());
        assert_eq!(spec.cwd, env.repo);
        assert_eq!(
            spec.labels,
            vec![
                ("herdr.space".to_owned(), "sp1".to_owned()),
                ("coord.managed".into(), "1".into()),
                ("coord.role".into(), "delegate".into()),
                ("coord.ws".into(), ws.as_str().into()),
                ("coord.task".into(), task.as_str().into()),
                ("coord.origin".into(), ORIGIN.into()),
            ]
        );
        // The launch command and the brief's footer are host B's, never the origin's.
        assert_eq!(spec.argv[0], "omp");
        assert_eq!(spec.argv[2], dir.join("session").to_string_lossy());
        let first = spec.argv.last().unwrap();
        assert!(first.contains(&*dir.join("result.md").to_string_lossy()));
        assert!(!first.contains(&*env.a.path().to_string_lossy()));
        assert_eq!(
            w.execs,
            [
                "hello",
                "prepare",
                "bind",
                "app tab.rename host-b/tab-t1",
                "session"
            ]
        );
    }
    let binding: HostIncarnation =
        serde_json::from_slice(&std::fs::read(dir.join("binding.json")).unwrap()).unwrap();
    assert_eq!(
        (binding.terminal.as_str(), binding.pid),
        ("t1", std::process::id())
    );
    let state = ctx.journal().unwrap().read_state().unwrap();
    let t = &state.tasks[&task];
    assert_eq!(t.state, TaskState::Running);
    assert_eq!(t.host.as_ref().unwrap().core_id, CORE_B);
    assert_eq!(
        t.remote.as_ref().unwrap().incarnation.starttime,
        binding.starttime
    );
    assert_eq!(t.tab.as_deref(), Some("host-b/tab-t1"));
    assert!(state.resources.iter().any(|r| r.r.r#type == ResType::Space
        && r.r.name == "host-b/sp1"
        && !r.owned));
    assert!(
        state
            .resources
            .iter()
            .any(|r| r.r.r#type == ResType::Tab && r.r.name == "host-b/t1" && r.owned)
    );
    assert_eq!(
        env.journal(&ctx)[1..],
        [
            "task.placed",
            "res.adopted",
            "res.intent",
            "res.created",
            "task.started",
            "task.launch_details"
        ]
    );
}

type Setup = Box<dyn Fn(&Env, &mut cli::TaskStart)>;

#[test]
fn remote_refusals_happen_before_any_journal_change_or_launch() {
    let cases: Vec<(&str, Setup, &str)> = vec![
        (
            "unreachable",
            Box::new(|e, _| e.w().machine_state = "unreachable".into()),
            "remote_unreachable",
        ),
        (
            "pin",
            Box::new(|e, _| e.w().machine_id = "other-core".into()),
            "remote_identity_mismatch",
        ),
        (
            "reply core",
            Box::new(|e, _| e.w().core_b = "other-core".into()),
            "remote_identity_mismatch",
        ),
        (
            "protocol",
            Box::new(|e, _| {
                e.w().tamper = Some(Box::new(|verb, v| {
                    if verb == "hello" {
                        v["protocol"] = json!(2)
                    }
                }))
            }),
            "remote_version_unsupported",
        ),
        (
            "not enrolled",
            Box::new(|_, a| a.space = Some("host-c/sp1".into())),
            "remote_not_enrolled",
        ),
        (
            "role",
            Box::new(|_, a| a.role = Some("secret-role".into())),
            "remote_role_not_allowed",
        ),
        (
            "harness",
            Box::new(|_, a| a.role = Some("claude-role".into())),
            "remote_harness_unsupported",
        ),
        (
            "rung 4",
            Box::new(|_, a| {
                a.rung = 4;
                a.space = None;
                a.branch = Some("topic".into());
                a.rejected.push("3=no".into());
                a.on = Some(MACHINE.into());
            }),
            "remote_rung_unsupported",
        ),
        (
            "rung 5",
            Box::new(|_, a| {
                a.rung = 5;
                a.space = None;
                a.folder = Some("/path/to/new".into());
                a.rejected.extend(["3=no".into(), "4=no".into()]);
                a.on = Some(MACHINE.into());
            }),
            "remote_rung_unsupported",
        ),
        (
            "cwd",
            Box::new(|e, _| e.w().spaces[0].folder = "/path/outside/roots".into()),
            "remote_cwd_not_allowed",
        ),
        (
            "raw id",
            Box::new(|e, a| {
                e.w().spaces[0].id = "sp1".into();
                a.space = Some("sp1".into());
            }),
            "remote_placement_unsupported",
        ),
        (
            "other machine",
            Box::new(|e, _| e.w().spaces[0].machine = Some("host-c".into())),
            "space_unavailable",
        ),
    ];
    for (name, setup, expected) in cases {
        let env = Env::new();
        let ctx = env.origin();
        let ws = env.ws(&ctx);
        let mut a = env.args(&ws, "coord-default");
        setup(&env, &mut a);
        let before = env.journal(&ctx);
        let err = place::task_start(&ctx, &person(), &a).unwrap_err();
        assert_eq!(code(&err), expected, "{name}: {err:#}");
        assert_eq!(env.journal(&ctx), before, "{name}");
        assert!(env.w().runs.is_empty(), "{name}");
        assert!(!env.w().execs.iter().any(|v| v == "prepare"), "{name}");
    }
}

#[test]
fn cold_resume_of_a_remote_task_is_refused_without_effects() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, task) = env.started(&ctx);
    ctx.journal()
        .unwrap()
        .lock()
        .unwrap()
        .append(
            &person().actor(),
            NOW,
            vec![(
                Some(ws.clone()),
                Some(task.clone()),
                Kind::TaskSession {
                    session: super::kinds::SessionRef {
                        mode: super::kinds::SessionMode::Dir,
                        id: Some("s1".into()),
                        dir: None,
                    },
                },
            )],
        )
        .unwrap();
    // The agent ended: a remote session is resumed neither by send nor by rung 1.
    env.w().terms.get_mut("t1").unwrap().state = "finished".into();
    let before = env.journal(&ctx);
    let err = place::task_send(&ctx, &person(), &task, "more").unwrap_err();
    assert_eq!(code(&err), "remote_resume_unsupported");
    let mut a = env.args(&ws, "coord-default");
    a.rung = 1;
    a.space = None;
    a.rejected.clear();
    a.session_of = Some(task.as_str().into());
    let err = place::task_start(&ctx, &person(), &a).unwrap_err();
    assert_eq!(code(&err), "remote_resume_unsupported");
    assert_eq!(env.journal(&ctx), before);
    assert_eq!(env.w().runs.len(), 1);
    assert!(env.w().sends.is_empty());
}

#[test]
fn rung_one_hands_a_follow_up_to_the_running_remote_agent() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, first) = env.started(&ctx);
    let session = super::kinds::SessionRef {
        mode: super::kinds::SessionMode::Dir,
        id: Some("s1".into()),
        dir: None,
    };
    ctx.journal()
        .unwrap()
        .lock()
        .unwrap()
        .append(
            &person().actor(),
            NOW,
            vec![(
                Some(ws.clone()),
                Some(first.clone()),
                Kind::TaskSession { session },
            )],
        )
        .unwrap();
    let mut a = env.args(&ws, "coord-default");
    a.rung = 1;
    a.space = None;
    a.rejected.clear();
    a.session_of = Some(first.as_str().into());
    let out = place::task_start(&ctx, &person(), &a).unwrap();
    let next = TaskId::parse(out["task"].as_str().unwrap()).unwrap();
    assert_eq!(out["terminal"], "host-b/t1");
    let w = env.w();
    assert_eq!(w.runs.len(), 1);
    assert_eq!(w.sends.len(), 1);
    assert!(
        w.sends[0]
            .1
            .contains(&*env.host_dir(&next).join("result.md").to_string_lossy())
    );
    assert_eq!(w.terms["t1"].label("coord.task"), Some(next.as_str()));
    drop(w);
    assert!(env.host_dir(&next).join("binding.json").is_file());
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert_eq!(state.tasks[&first].state, TaskState::Closed);
    assert_eq!(state.tasks[&next].state, TaskState::Running);
    // The next task's agent reports as itself.
    let reply = env.report(&next, done("handed over"));
    assert_eq!(reply["seq"], 1);
}

#[test]
fn host_usage_gates_remote_placement_like_local_usage() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    // Host B's own usage cache: Claude exhausted, Copilot signed out.
    let usage = env.b.path().join("usage");
    std::fs::create_dir_all(&usage).unwrap();
    std::fs::set_permissions(&usage, std::fs::Permissions::from_mode(0o700)).unwrap();
    let snapshot = json!({"schema": 3,
        "omp": {"attempted_at_ms": NOW, "succeeded_at_ms": NOW, "next_attempt_at_ms": NOW + 300_000,
            "failures": 0, "providers": [
                {"provider": "codex", "state": "available", "error": null,
                 "accounts": [{"fetched_at_ms": NOW, "limits": [{"id": "codex:7d:0", "window": "7d",
                    "tier": null, "unit": "percent", "used_fraction": 0.1, "used": null, "limit": null,
                    "remaining": null, "unlimited": false, "level": "ok",
                    "resets_at_ms": NOW + 600_000}]}]},
                {"provider": "claude", "state": "available", "error": null,
                 "accounts": [{"fetched_at_ms": NOW, "limits": [{"id": "claude:5h:0", "window": "5h",
                    "tier": null, "unit": "percent", "used_fraction": 1.0, "used": null, "limit": null,
                    "remaining": null, "unlimited": false, "level": "exhausted",
                    "resets_at_ms": NOW + 600_000}]}]},
                {"provider": "copilot", "state": "not_signed_in", "error": "not_signed_in", "accounts": []}]},
        "antigravity": {"attempted_at_ms": null, "next_attempt_at_ms": 0, "failures": 0, "providers": []}});
    let path = usage.join("snapshot.json");
    std::fs::write(&path, snapshot.to_string()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let ctx = env.origin();
    for (role, expected) in [
        ("spent", "subscription_exhausted"),
        ("unsigned", "subscription_not_signed_in"),
    ] {
        let ws = env.ws(&ctx);
        let before = env.journal(&ctx);
        let err = place::task_start(&ctx, &person(), &env.args(&ws, role)).unwrap_err();
        assert_eq!(code(&err), expected, "{err:#}");
        assert_eq!(env.journal(&ctx), before);
        let mut a = env.args(&ws, role);
        a.allow_exhausted = true;
        let out = place::task_start(&ctx, &person(), &a).unwrap();
        assert_eq!(out["usage"]["source"], "host");
        assert_eq!(out["usage"]["overridden"], true);
        let placed = kinds_of(&ctx, "task.placed").pop().unwrap();
        assert_eq!(placed.data["usage"]["status"], out["usage"]["status"]);
        assert_eq!(placed.data["host"]["machine"], MACHINE);
    }
}

#[test]
fn name_taken_keeps_the_intent_and_a_lost_run_reply_is_adopted_by_bind_without_a_second_run() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().run_mode = "name_taken";
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "name_taken");
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert_eq!(state.intents.len(), 1);
    assert!(state.tasks.values().all(|t| t.state == TaskState::Placed));

    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().run_mode = "lost";
    assert!(place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).is_err());
    let task = ctx
        .journal()
        .unwrap()
        .read_state()
        .unwrap()
        .tasks
        .keys()
        .next()
        .unwrap()
        .clone();
    let j = ctx.journal().unwrap();
    // A young intent is left to its command; a stale one binds what runs.
    reconcile::reconcile(&ctx, &j, &mut Facts::default()).unwrap();
    assert_eq!(j.read_state().unwrap().intents.len(), 1);
    env.later(121_000);
    reconcile::reconcile(&ctx, &j, &mut Facts::default()).unwrap();
    let state = j.read_state().unwrap();
    let t = &state.tasks[&task];
    assert_eq!(t.state, TaskState::Running);
    assert_eq!(t.terminal.as_deref(), Some("host-b/t1"));
    assert!(t.remote.is_some());
    assert!(state.intents.is_empty());
    assert_eq!(env.w().runs.len(), 1);
    assert!(env.host_dir(&task).join("binding.json").is_file());
}

#[test]
fn reconcile_abandons_a_remote_intent_only_when_the_host_confirms_nothing_started() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().run_mode = "unavailable";
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable");
    env.later(121_000);
    let j = ctx.journal().unwrap();
    // While the host is unreachable the intent is never abandoned.
    env.w().machine_state = "unreachable".into();
    reconcile::reconcile(&ctx, &j, &mut Facts::default()).unwrap();
    assert_eq!(j.read_state().unwrap().intents.len(), 1);
    // Connected, pinned, no terminal and no binding: it never started.
    env.w().machine_state = "connected".into();
    reconcile::reconcile(&ctx, &j, &mut Facts::default()).unwrap();
    let state = j.read_state().unwrap();
    assert!(state.intents.is_empty());
    assert!(state.tasks.values().all(|t| t.state == TaskState::Closed));
}

#[test]
fn an_unreachable_host_is_unknown_not_gone_while_local_tasks_reconcile() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    // A local task whose terminal vanished is reconciled as before.
    let local_ws = env.ws(&ctx);
    let local = TaskId::new(&local_ws, 1);
    let j = ctx.journal().unwrap();
    let entry = |kind: Value| {
        (
            Some(local_ws.clone()),
            Some(local.clone()),
            serde_json::from_value::<Kind>(kind).unwrap(),
        )
    };
    j.lock()
        .unwrap()
        .append(
            &person().actor(),
            NOW,
            vec![
                entry(
                    json!({"kind":"task.placed","data":{"rung":2,"reason":"r","rejected":[],"role":"r","harness":"omp","title":"local","brief":"/b"}}),
                ),
                entry(json!({"kind":"res.created","data":{"type":"tab","name":"t9","space":"sp"}})),
                entry(
                    json!({"kind":"task.started","data":{"terminal":"t9","tab_name":"local","space":"sp","cwd":"/","pid":9,"created_ms":9,"resumed":false}}),
                ),
            ],
        )
        .unwrap();
    env.w().machine_state = "unreachable".into();
    let mut facts = Facts::default();
    reconcile::reconcile(&ctx, &j, &mut facts).unwrap();
    let cfg = super::config::Config::default();
    let appended = |facts: &Facts| -> Vec<(Option<TaskId>, Kind)> {
        rules::evaluate(&j.read_state().unwrap(), facts, &cfg, ctx.now())
            .into_iter()
            .filter_map(|a| match a {
                rules::Action::Append { task, kind, .. } => Some((task, kind)),
                _ => None,
            })
            .collect()
    };
    let kinds = appended(&facts);
    let of = |id: &TaskId, pred: &dyn Fn(&Kind) -> bool| {
        kinds
            .iter()
            .any(|(t, k)| t.as_ref() == Some(id) && pred(k))
    };
    assert!(of(&local, &|k| matches!(k, Kind::TaskDormant { .. })));
    assert!(!of(&task, &|k| matches!(k, Kind::TaskDormant { .. })));
    assert!(of(
        &task,
        &|k| matches!(k, Kind::TaskHost { state, .. } if state == "unreachable")
    ));
    let state = j.read_state().unwrap();
    assert!(
        state
            .resources
            .iter()
            .any(|r| r.r.name == "host-b/t1" && !r.released)
    );
    // The episode is journaled once and the board shows it.
    for (t, kind) in kinds
        .into_iter()
        .filter(|(t, _)| t.as_ref() == Some(&task))
    {
        j.lock()
            .unwrap()
            .append(
                &super::kinds::Actor::Watcher,
                NOW,
                vec![(Some(task.ws()), t, kind)],
            )
            .unwrap();
    }
    assert!(
        !appended(&facts)
            .iter()
            .any(|(_, k)| matches!(k, Kind::TaskHost { .. }))
    );
    let state = j.read_state().unwrap();
    let board = super::views::board(&state, None, NOW, false);
    let shown = board["workstreams"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|w| w["tasks"].as_array().unwrap())
        .find(|t| t["id"] == task.as_str())
        .unwrap()
        .clone();
    assert_eq!(shown["host"], MACHINE);
    assert_eq!(shown["host_state"], "unreachable");
    assert!(super::views::board_text(&state, NOW, false).contains("[host host-b: unreachable]"));
    // Nothing is sent to it and its release is retained, never taken as gone.
    assert_eq!(
        code(&place::task_send(&ctx, &person(), &task, "hi").unwrap_err()),
        "remote_unreachable"
    );
    let checks = release::release_task_tab(&ctx, &j, &person().actor(), &task).unwrap();
    assert!(checks.iter().any(|c| c.name == "host_pinned" && !c.ok));
    assert!(
        !j.read_state()
            .unwrap()
            .resources
            .iter()
            .any(|r| r.r.name == "host-b/t1" && r.released)
    );
    // Reconnected: the episode closes.
    env.w().machine_state = "connected".into();
    reconcile::reconcile(&ctx, &j, &mut facts).unwrap();
    assert!(
        appended(&facts)
            .iter()
            .any(|(_, k)| matches!(k, Kind::TaskHost { state, .. } if state == "connected"))
    );
}

#[test]
fn a_reboot_like_restart_is_retained_without_send_or_kill() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    // Same address, created_ms and labels; another process.
    {
        let mut w = env.w();
        let t1 = w.terms.get_mut("t1").unwrap();
        t1.pid = Some(std::os::unix::process::parent_id());
        t1.foreground.as_mut().unwrap().pid =
            i32::try_from(std::os::unix::process::parent_id()).unwrap();
    }
    let host = env.pinned(&ctx);
    assert_eq!(host.verify(task.as_str()).unwrap().state, "replaced");
    assert!(place::task_send(&ctx, &person(), &task, "hi").is_err());
    let j = ctx.journal().unwrap();
    let mut facts = Facts::default();
    reconcile::reconcile(&ctx, &j, &mut facts).unwrap();
    let actions = rules::evaluate(
        &j.read_state().unwrap(),
        &facts,
        &super::config::Config::default(),
        ctx.now(),
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, rules::Action::CloseLeftover { .. }))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, rules::Action::Send { .. }))
    );
    let checks = release::release_task_tab(&ctx, &j, &person().actor(), &task).unwrap();
    assert!(checks.iter().any(|c| !c.ok));
    let err = host
        .call("kill", &super::remote::task_arg(task.as_str()), None)
        .unwrap_err();
    assert_eq!(super::remote::refusal(&err), Some("incarnation_mismatch"));
    let w = env.w();
    assert!(w.sends.is_empty());
    assert!(
        !w.host_calls
            .iter()
            .any(|c| c.starts_with("kill") || c.starts_with("rm"))
    );
    assert!(w.terms.contains_key("t1"));
}

#[test]
fn remote_send_is_confirmed_by_the_host_and_carries_its_footer() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let out = place::task_send(&ctx, &person(), &task, "Next step").unwrap();
    assert_eq!(out["sent"], true);
    let w = env.w();
    assert_eq!(w.sends.len(), 1);
    assert_eq!(w.sends[0].0, "host-b/t1");
    assert!(
        w.sends[0]
            .1
            .contains(&*env.host_dir(&task).join("result.md").to_string_lossy())
    );
    assert_eq!(w.execs.last().map(String::as_str), Some("verify"));
}

#[test]
fn drain_ingests_exactly_once_across_a_crash_between_append_and_ack() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let result = env.repo.join("result.md");
    std::fs::write(&result, "Long result").unwrap();
    let reply = env.report(
        &task,
        Filing::Report {
            outcome: cli::ReportKind::Done,
            summary: "finished",
            result: Some(&result),
            attach: &[],
            attach_ref: &[],
        },
    );
    assert_eq!(reply["seq"], 1);
    assert_eq!(env.w().terms["t1"].label("coord.outbox"), Some("1"));
    let host = env.pinned(&ctx);
    env.w().fail_once.push("ack".into());
    assert!(ingest::drain(&host, &ctx.paths, &task, &|| NOW).is_err());
    assert_eq!(env.outbox_len(&task), 1);
    ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
    let reports = kinds_of(&ctx, "task.reported");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].actor, super::kinds::Actor::Task(task.clone()));
    assert_eq!(reports[0].data["remote"]["seq"], 1);
    assert_eq!(
        std::fs::read_to_string(ctx.paths.result(&task)).unwrap(),
        "Long result"
    );
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert_eq!(state.tasks[&task].remote_seq, 1);
    assert_eq!(state.tasks[&task].state, TaskState::Reported);
    assert_eq!(env.outbox_len(&task), 0);
    assert!(
        !ctx.paths
            .dir
            .read_dir()
            .unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".ingest-"))
    );
}

#[test]
fn drain_skips_duplicate_sequences_and_rejects_another_incarnation() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(&task, Filing::Note("scope changed"));
    env.w().tamper = Some(Box::new(|verb, v| {
        if verb == "drain" {
            if let Some(first) = v["entries"].get(0).cloned() {
                v["entries"].as_array_mut().unwrap().push(first);
            }
        }
    }));
    let host = env.pinned(&ctx);
    ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
    assert_eq!(kinds_of(&ctx, "task.note").len(), 1);

    env.report(&task, done("forged"));
    env.w().tamper = Some(Box::new(|verb, v| {
        if verb == "drain" {
            for e in v["entries"].as_array_mut().unwrap() {
                e["incarnation"]["starttime"] = json!(1);
            }
        }
    }));
    ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
    assert!(kinds_of(&ctx, "task.reported").is_empty());
    let rejected: Vec<_> = kinds_of(&ctx, "reconcile.finding")
        .into_iter()
        .filter(|e| e.data["code"] == "remote_report_rejected")
        .collect();
    assert_eq!(rejected.len(), 1);
    assert!(
        !rejected[0].data["summary"]
            .as_str()
            .unwrap()
            .contains("forged")
    );
    // Acknowledged, so it cannot loop.
    assert_eq!(env.outbox_len(&task), 0);
}

#[test]
fn drain_fetches_large_attachments_in_checked_chunks_and_refs_over_cap_files() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let big = env.repo.join("trace.log");
    let bytes: Vec<u8> = (0..5 * 1024 * 1024 + 123).map(|i| (i % 251) as u8).collect();
    std::fs::write(&big, &bytes).unwrap();
    let huge = env.repo.join("huge.bin");
    std::fs::File::create(&huge)
        .unwrap()
        .set_len(11 * 1024 * 1024)
        .unwrap();
    let reply = env.report(
        &task,
        Filing::Report {
            outcome: cli::ReportKind::Progress,
            summary: "evidence",
            result: None,
            attach: &[big, huge],
            attach_ref: &[PathBuf::from("/path/to/remote/report.html")],
        },
    );
    assert_eq!(reply["warnings"].as_array().unwrap().len(), 1);
    let host = env.pinned(&ctx);
    ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
    assert_eq!(env.w().execs.iter().filter(|v| *v == "blob").count(), 2);
    let state = ctx.journal().unwrap().read_state().unwrap();
    let atts = &state.tasks[&task].attachments;
    assert_eq!(atts.len(), 3);
    assert_eq!(atts[0].mode, AttachmentMode::Staged);
    assert_eq!(atts[0].machine.as_deref(), Some(MACHINE));
    let stored = ctx.paths.artifacts.join(atts[0].stored_path.as_ref().unwrap());
    assert_eq!(std::fs::read(stored).unwrap(), bytes);
    assert_eq!(atts[1].mode, AttachmentMode::Ref);
    assert_eq!(atts[1].reason.as_deref(), Some("exceeds_stage_limit"));
    assert_eq!(atts[1].bytes, Some(11 * 1024 * 1024));
    assert_eq!(atts[2].mode, AttachmentMode::Ref);
    assert_eq!(atts[2].source_path, "/path/to/remote/report.html");
    assert_eq!(atts[2].machine.as_deref(), Some(MACHINE));
}

#[test]
fn a_truncated_host_reply_is_a_failure_and_never_parsed() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(&task, done("finished"));
    env.w().truncate = Some("drain".into());
    let host = env.pinned(&ctx);
    assert!(ingest::drain(&host, &ctx.paths, &task, &|| NOW).is_err());
    assert!(kinds_of(&ctx, "task.reported").is_empty());
    assert_eq!(env.outbox_len(&task), 1);
}

#[test]
fn release_keeps_the_persons_space_open_and_ends_only_the_bound_agent() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, task) = env.started(&ctx);
    env.report(&task, done("finished"));
    let j = ctx.journal().unwrap();
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    // Our tab also holds a person terminal: retained.
    env.w().spaces[0].tabs[1].terminals.push(AppTerm {
        terminal: "host-b/t0".into(),
        pane: "p2".into(),
    });
    let checks = release::release_task_tab(&ctx, &j, &person().actor(), &task).unwrap();
    assert!(checks.iter().any(|c| c.name == "own_tab_only" && !c.ok));
    env.w().spaces[0].tabs[1].terminals.pop();
    // Our tab is the space's last: retained, so the person's Space stays open.
    let person_tab = env.w().spaces[0].tabs.remove(0);
    let checks = release::release_task_tab(&ctx, &j, &person().actor(), &task).unwrap();
    assert!(checks.iter().any(|c| c.name == "not_last_tab" && !c.ok));
    assert!(env.w().host_calls.iter().all(|c| !c.starts_with("kill")));
    env.w().spaces[0].tabs.insert(0, person_tab);
    // Another tab remains: the host ends exactly the bound terminal.
    let checks = release::release_task_tab(&ctx, &j, &person().actor(), &task).unwrap();
    assert!(checks.iter().all(|c| c.ok), "{checks:?}");
    {
        let w = env.w();
        let kills: Vec<_> = w
            .host_calls
            .iter()
            .filter(|c| c.starts_with("kill"))
            .collect();
        assert_eq!(kills, ["kill t1"]);
        assert!(w.terms.contains_key("t0"));
        assert!(!w.terms.contains_key("t1"));
        assert!(w.execs.iter().any(|v| v == "forget"));
    }
    assert!(!env.host_dir(&task).exists());
    let state = j.read_state().unwrap();
    assert!(
        state
            .resources
            .iter()
            .any(|r| r.r.name == "host-b/t1" && r.released)
    );
    let note = kinds_of(&ctx, "res.released").pop().unwrap();
    assert_eq!(note.data["note"], format!("ended on {MACHINE} ({CORE_B})"));
    // The adopted space is never closed.
    assert!(
        state
            .resources
            .iter()
            .any(|r| r.r.name == "host-b/sp1" && !r.owned && !r.released)
    );
    assert!(state.workstreams[&ws].space.is_some());
    assert!(!env.w().execs.iter().any(|v| v.starts_with("app space.close")));
}

#[test]
fn foreign_remote_terminals_are_never_adopted() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    {
        let mut w = env.w();
        let pid = w.pid;
        w.terms.insert(
            "t7".into(),
            term_json(
                "t7",
                json!({"coord.managed":"1","coord.role":"coordinator"}),
                pid,
                7,
                "omp",
            ),
        );
        w.terms.insert(
            "t8".into(),
            term_json(
                "t8",
                json!({"coord.managed":"1","coord.role":"delegate",
                    "coord.task": task.as_str(), "coord.origin": "core-z"}),
                pid,
                8,
                "omp",
            ),
        );
    }
    let j = ctx.journal().unwrap();
    let mut facts = Facts::default();
    reconcile::reconcile(&ctx, &j, &mut facts).unwrap();
    assert!(facts.terms.contains_key("host-b/t1"));
    for foreign in ["host-b/t0", "host-b/t7", "host-b/t8"] {
        assert!(!facts.terms.contains_key(foreign), "{foreign}");
    }
}

#[test]
fn host_verbs_guard_prepare_bind_verify_kill_and_forget() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, task) = env.started(&ctx);
    let host = env.pinned(&ctx);
    let args = |extra: &[&str]| {
        let mut a = super::remote::task_arg(task.as_str());
        a.extend(extra.iter().map(|s| (*s).to_owned()));
        a
    };
    let repo = env.repo.to_string_lossy().into_owned();
    let prepare = |brief: &str| {
        host.call(
            "prepare",
            &args(&[
                "--ws",
                ws.as_str(),
                "--role",
                "coord-default",
                "--cwd",
                &repo,
                "--title",
                "Remote task",
            ]),
            Some(brief.as_bytes()),
        )
    };
    // Idempotent for the same brief, refused for another.
    let again = prepare("Do the remote work").unwrap();
    assert_eq!(
        again["session"]["dir"],
        json!(env.host_dir(&task).join("session"))
    );
    assert_eq!(
        super::remote::refusal(&prepare("Other work").unwrap_err()),
        Some("task_exists")
    );
    // Binding: the same incarnation again is fine; another process conflicts.
    assert!(host.call("bind", &args(&["--terminal", "t1"]), None).is_ok());
    // Another process now runs the agent in the same terminal.
    let replace = |pid: u32| {
        let mut w = env.w();
        let term = w.terms.get_mut("t1").unwrap();
        term.pid = Some(pid);
        term.foreground.as_mut().unwrap().pid = pid as i32;
    };
    replace(std::os::unix::process::parent_id());
    let err = host
        .call("bind", &args(&["--terminal", "t1"]), None)
        .unwrap_err();
    assert_eq!(super::remote::refusal(&err), Some("binding_conflict"));
    replace(std::process::id());
    // Verify: bound, then finished, then missing; forget only when both allow it.
    assert_eq!(host.verify(task.as_str()).unwrap().state, "bound");
    env.report(&task, done("finished"));
    let refused = |verb: &str| super::remote::refusal(&host.call(verb, &args(&[]), None).unwrap_err()).map(str::to_owned);
    assert_eq!(refused("forget").as_deref(), Some("outbox_not_empty"));
    host.call("ack", &args(&["--upto", "1"]), None).unwrap();
    assert_eq!(refused("forget").as_deref(), Some("terminal_live"));
    env.w().terms.get_mut("t1").unwrap().state = "finished".into();
    assert_eq!(host.verify(task.as_str()).unwrap().state, "finished");
    assert_eq!(host.call("kill", &args(&[]), None).unwrap()["removed"], true);
    assert_eq!(host.verify(task.as_str()).unwrap().state, "missing");
    assert_eq!(host.call("kill", &args(&[]), None).unwrap()["gone"], true);
    assert!(!env.w().host_calls.iter().any(|c| c.starts_with("kill")));
    host.call("forget", &args(&[]), None).unwrap();
    assert!(!env.host_dir(&task).exists());
    // An unknown task, an unenrolled origin and a terminal caller are refused.
    let hctx = env.host();
    let serve = |origin: &str, verb: &[&str], terminal: Option<&str>| {
        let argv = ["remote"]
            .into_iter()
            .chain(verb.iter().copied())
            .chain(["--origin", origin, "--json"])
            .map(str::to_owned);
        host::serve(&hctx, terminal, &remote_args(argv), &mut || Ok(Vec::new()))
    };
    let task_args = ["verify", "--task", task.as_str()];
    assert_eq!(code(&serve(ORIGIN, &task_args, None).unwrap_err()), "not_prepared");
    assert_eq!(
        code(&serve("core-z", &["hello"], None).unwrap_err()),
        "remote_not_enrolled"
    );
    assert_eq!(
        code(&serve(ORIGIN, &["hello"], Some("t3")).unwrap_err()),
        "remote_from_terminal"
    );
    let hello = serve(ORIGIN, &["hello"], None).unwrap();
    assert_eq!(hello["protocol"], 1);
    assert_eq!(hello["core"]["id"], CORE_B);
    let roles = hello["roles"].as_array().unwrap();
    let spent = roles.iter().find(|r| r["name"] == "spent").unwrap();
    assert_eq!(spent["usage"]["status"], "unknown");
    assert_eq!(spent["usage"]["source"], "no_host_cache");
}

#[test]
fn outbox_entries_are_atomic_sequenced_and_budgeted() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    assert_eq!(env.report(&task, Filing::Note("one"))["seq"], 1);
    assert_eq!(env.report(&task, done("two"))["seq"], 2);
    let outbox = env.host_dir(&task).join("outbox");
    let mut names: Vec<_> = std::fs::read_dir(&outbox)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["1", "2"]);
    let entry: Value =
        serde_json::from_slice(&std::fs::read(outbox.join("2/entry.json")).unwrap()).unwrap();
    assert_eq!(entry["kind"], "done");
    assert_eq!(entry["summary"], "two");
    assert_eq!(entry["incarnation"]["terminal"], "t1");
    // The per-task budget turns a further attachment into a truthful reference.
    std::fs::File::create(outbox.join("1/filler"))
        .unwrap()
        .set_len(50 * 1024 * 1024)
        .unwrap();
    let small = env.repo.join("small.txt");
    std::fs::write(&small, "evidence").unwrap();
    let reply = env.report(
        &task,
        Filing::Report {
            outcome: cli::ReportKind::Progress,
            summary: "more",
            result: None,
            attach: &[small],
            attach_ref: &[],
        },
    );
    assert_eq!(reply["seq"], 3);
    let entry: Value =
        serde_json::from_slice(&std::fs::read(outbox.join("3/entry.json")).unwrap()).unwrap();
    assert_eq!(entry["attachments"][0]["mode"], "ref");
    assert_eq!(entry["attachments"][0]["reason"], "budget_exceeded");
    // A result over 1 MiB is refused and leaves no entry behind.
    let large = env.repo.join("large.md");
    std::fs::File::create(&large)
        .unwrap()
        .set_len(1024 * 1024 + 1)
        .unwrap();
    let hctx = env.host();
    let term = env.w().terms["t1"].clone();
    let caller = host::recognize(&hctx, "t1", &term).unwrap();
    let err = host::file(
        &hctx,
        &caller,
        Filing::Report {
            outcome: cli::ReportKind::Done,
            summary: "x",
            result: Some(&large),
            attach: &[],
            attach_ref: &[],
        },
    )
    .unwrap_err();
    assert_eq!(code(&err), "result_too_large");
    assert_eq!(std::fs::read_dir(&outbox).unwrap().count(), 3);
    // A terminal that is not the bound agent of a prepared task is not a delegate.
    let mut other = term.clone();
    other
        .labels
        .insert("coord.task".into(), "ws-zzzzzz-t1".into());
    assert_eq!(
        code(&host::recognize(&hctx, "t1", &other).unwrap_err()),
        "not_a_delegate"
    );
    env.w().terms.get_mut("t1").unwrap().pid = Some(std::os::unix::process::parent_id());
    assert_eq!(
        code(&host::recognize(&hctx, "t1", &term).unwrap_err()),
        "not_a_delegate"
    );
}

#[tokio::test]
async fn watcher_drains_on_the_outbox_hint_and_confirms_remote_nudges_with_the_host() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(&task, Filing::Note("hinted"));
    let j = ctx.journal().unwrap();
    let mut core = super::watch::Core::new("development".into(), 0);
    reconcile::reconcile(&ctx, &j, &mut core.facts).unwrap();
    assert_eq!(
        core.facts.terms["host-b/t1"].label("coord.outbox"),
        Some("1")
    );
    let cfg = super::config::Config {
        nudge_delegate_secs: 1,
        ..super::config::Config::default()
    };
    env.later(5_000);
    for _ in 0..500 {
        core.tick(&ctx, &j, &cfg).unwrap();
        if !kinds_of(&ctx, "task.note").is_empty() && !kinds_of(&ctx, "nudge.sent").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(kinds_of(&ctx, "task.note").len(), 1);
    assert_eq!(kinds_of(&ctx, "nudge.sent").len(), 1);
    let w = env.w();
    assert!(w.execs.iter().any(|v| v == "drain"));
    assert!(w.execs.iter().any(|v| v == "verify"));
}

/// Review 1, fix 1: an entry too large for any drain reply is rejected and
/// acknowledged, so the reports after it still arrive; new summaries are capped.
#[test]
fn an_oversized_outbox_entry_is_rejected_and_never_stalls_later_reports() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let long = "x".repeat(64 * 1024 + 1);
    let hctx = env.host();
    let term = env.w().terms["t1"].clone();
    let caller = host::recognize(&hctx, "t1", &term).unwrap();
    let err = host::file(&hctx, &caller, done(&long)).unwrap_err();
    assert_eq!(code(&err), "summary_too_large");
    let err = host::file(&hctx, &caller, Filing::Note(&long)).unwrap_err();
    assert_eq!(code(&err), "summary_too_large");
    assert!(!env.host_dir(&task).join("outbox").join("1").exists());
    // An entry written before the cap, too large for any reply.
    env.report(&task, Filing::Note("first"));
    let entry = env.host_dir(&task).join("outbox/1/entry.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&entry).unwrap()).unwrap();
    value["text"] = json!("x".repeat(1_100_000));
    std::fs::write(&entry, serde_json::to_vec(&value).unwrap()).unwrap();
    env.report(&task, done("second"));
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    assert!(kinds_of(&ctx, "task.note").is_empty());
    let rejected: Vec<_> = kinds_of(&ctx, "reconcile.finding")
        .into_iter()
        .filter(|e| e.data["code"] == "remote_report_rejected")
        .collect();
    assert_eq!(rejected.len(), 1);
    assert!(rejected[0].data["summary"].as_str().unwrap().contains("entry 1 "));
    let reports = kinds_of(&ctx, "task.reported");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].data["summary"], "second");
    assert_eq!(env.outbox_len(&task), 0);
}

/// Review 1, fix 2: a failed result or attachment transfer keeps the report;
/// a transport failure keeps the entry on the host for a later drain.
#[test]
fn a_failed_transfer_keeps_the_report_and_a_lost_host_keeps_the_entry() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let result = env.repo.join("result.md");
    std::fs::write(&result, "Long result").unwrap();
    let shot = env.repo.join("shot.png");
    std::fs::write(&shot, b"png").unwrap();
    let attach = [shot];
    let filing = || Filing::Report {
        outcome: cli::ReportKind::Question,
        summary: "which API?",
        result: Some(&result),
        attach: &attach,
        attach_ref: &[],
    };
    env.report(&task, filing());
    let host = env.pinned(&ctx);
    // Transport failure mid-transfer: nothing journaled, nothing acknowledged.
    env.w().fail_once.push("blob".into());
    assert!(ingest::drain(&host, &ctx.paths, &task, &|| NOW).is_err());
    assert!(kinds_of(&ctx, "task.reported").is_empty());
    assert_eq!(env.outbox_len(&task), 1);
    // Every blob now fails its digest check: the question still arrives.
    env.w().tamper = Some(Box::new(|verb, v| {
        if verb == "blob" {
            v["sha256"] = json!("0".repeat(64));
        }
    }));
    ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
    let reports = kinds_of(&ctx, "task.reported");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].data["summary"], "which API?");
    assert_eq!(reports[0].data["outcome"], "question");
    assert!(reports[0].data["result"].is_null());
    assert!(!ctx.paths.result(&task).exists());
    let state = ctx.journal().unwrap().read_state().unwrap();
    let att = &state.tasks[&task].attachments[0];
    assert_eq!(att.mode, AttachmentMode::Ref);
    assert_eq!(att.machine.as_deref(), Some(MACHINE));
    assert!(
        att.reason
            .as_deref()
            .unwrap()
            .starts_with("transfer_failed: "),
        "{att:?}"
    );
    let codes: Vec<_> = kinds_of(&ctx, "reconcile.finding")
        .into_iter()
        .map(|e| e.data["code"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(codes, ["remote_attachment_rejected", "remote_result_rejected"]);
    assert_eq!(env.outbox_len(&task), 0);
}

/// Review 1, fix 3: release never acts on a tab it cannot see exactly once.
#[test]
fn release_retains_a_remote_tab_it_cannot_see() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, task) = env.started(&ctx);
    env.report(&task, done("finished"));
    let j = ctx.journal().unwrap();
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    let retained = |checks: &[super::kinds::Check]| {
        assert!(checks.iter().any(|c| c.name == "tab_visible" && !c.ok), "{checks:?}");
        let state = j.read_state().unwrap();
        let rec = state.resources.iter().find(|r| r.r.name == "host-b/t1").unwrap();
        assert!(!rec.released);
        assert!(!rec.last_checks["tab_visible"].0);
    };
    // The snapshot no longer shows our terminal in the recorded space.
    let ours = env.w().spaces[0].tabs.remove(1);
    retained(&release::release_task_tab(&ctx, &j, &person().actor(), &task).unwrap());
    // Our terminal appears in two tabs.
    let mut twin = ours.clone();
    twin.id = format!("{MACHINE}/tab-twin");
    env.w().spaces[0].tabs.extend([ours, twin]);
    retained(&release::release_task_tab(&ctx, &j, &person().actor(), &task).unwrap());
    env.w().spaces[0].tabs.pop();
    // The app snapshot fails.
    env.w().app_down = true;
    retained(&release::release_task_tab(&ctx, &j, &person().actor(), &task).unwrap());
    // Closing the workstream retains it for the same reason.
    j.lock()
        .unwrap()
        .append(
            &person().actor(),
            NOW,
            vec![(
                Some(ws.clone()),
                None,
                Kind::WsClosed {
                    summary: "done".into(),
                    outcome: None,
                },
            )],
        )
        .unwrap();
    let outcome =
        release::release_ws(&ctx, &j, &person().actor(), &ws, release::Mode::Command).unwrap();
    assert_eq!(outcome.retained.unwrap().reason_code, "tab_unknown");
    let w = env.w();
    assert!(w.host_calls.iter().all(|c| !c.starts_with("kill")));
    assert!(!w.execs.iter().any(|v| v == "kill" || v.starts_with("app tab.close")));
    assert!(w.terms.contains_key("t1"));
}

/// Review 1, fix 4: a qualified address is never sent to without a pinned
/// host that confirms the agent.
#[test]
fn qualified_addresses_get_no_unconfirmed_sends() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, first) = env.started(&ctx);
    let t = ctx.journal().unwrap().read_state().unwrap().tasks[&first].clone();
    let confirm = super::watch::send_confirmation;
    assert!(matches!(confirm(&ctx, Some(&t), "host-b/t1"), Some(Some(_))));
    assert!(matches!(confirm(&ctx, None, "t5"), Some(None)));
    assert!(confirm(&ctx, None, "host-b/t1").is_none());
    assert!(confirm(&ctx, Some(&t), "host-c/t1").is_none());
    assert!(confirm(&ctx, Some(&t), "t1").is_none());
    let mut local = t.clone();
    local.host = None;
    assert!(confirm(&ctx, Some(&local), "host-b/t1").is_none());
    env.w().machine_id = "core-other".into();
    assert!(confirm(&ctx, Some(&t), "host-b/t1").is_none());
    env.w().machine_id = CORE_B.into();

    // A rung-1 handover whose agent the host now binds as another process.
    ctx.journal()
        .unwrap()
        .lock()
        .unwrap()
        .append(
            &person().actor(),
            NOW,
            vec![(
                Some(ws.clone()),
                Some(first.clone()),
                Kind::TaskSession {
                    session: super::kinds::SessionRef {
                        mode: super::kinds::SessionMode::Dir,
                        id: Some("s1".into()),
                        dir: None,
                    },
                },
            )],
        )
        .unwrap();
    env.w().tamper = Some(Box::new(|verb, v| {
        if verb == "bind" {
            v["incarnation"]["starttime"] = json!(1);
        }
    }));
    let mut a = env.args(&ws, "coord-default");
    a.rung = 1;
    a.space = None;
    a.rejected.clear();
    a.session_of = Some(first.as_str().into());
    let err = place::task_start(&ctx, &person(), &a).unwrap_err();
    assert_eq!(code(&err), "incarnation_mismatch");
    assert!(env.w().sends.is_empty());
}

/// Review 2: right after `hc run` the agent's foreground may not be reported
/// yet; `bind` waits for it to settle instead of refusing, but a settled
/// foreign program is still refused at once.
#[test]
fn bind_waits_for_the_launched_program_and_refuses_a_settled_foreign_one() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().fg_pending = 2;
    let out = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap();
    let task = TaskId::parse(out["task"].as_str().unwrap()).unwrap();
    assert_eq!(env.w().fg_pending, 0);
    assert_eq!(kinds_of(&ctx, "task.started").len(), 1);
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert_eq!(state.tasks[&task].state, TaskState::Running);
    assert!(env.host_dir(&task).join("binding.json").is_file());
    assert_eq!(env.w().runs.len(), 1);
    // The agent can report as itself right away.
    assert_eq!(env.report(&task, Filing::Note("on it"))["seq"], 1);

    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().fg_program = Some("bash".into());
    let began = std::time::Instant::now();
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert!(began.elapsed() < std::time::Duration::from_secs(5));
    assert!(
        format!("{err:#}").contains("foreground program is not the role program"),
        "{err:#}"
    );
    assert!(kinds_of(&ctx, "task.started").is_empty());
    let task = TaskId::new(&ws, 1);
    assert!(!env.host_dir(&task).join("binding.json").exists());
    assert_eq!(env.w().runs.len(), 1);
}
