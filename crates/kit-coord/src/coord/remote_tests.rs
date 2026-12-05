//! Remote delegates end to end against a simulated delegate host. The
//! origin's `hc exec`, addressed by core id, reaches host B's real signed
//! `remote serve` in process; host B's local `hc` is a small terminal table.
//! No network and no real Herdr.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use super::adapter::{
    App, AppSnapshot, AppSpace, AppTab, AppTerm, CoreInfo, Exec, ExecReply, Hc, HcError, Listing,
    MachineInfo, RunSpec, SendOutcome, Term,
};
use super::caller::Caller;
use super::cli;
use super::host::{self, Filing};
use super::ids::{TaskId, WsId};
use super::kinds::{AttachmentMode, Kind, ResType};
use super::paths::CoordPaths;
use super::remote::{self, Header, Host, Key};
use super::state::{TaskState, WsState};
use super::watch::Core;
use super::{Ctx, error, ingest, place, release};

const MACHINE: &str = "host-b";
const ORIGIN: &str = "core-a";
const CORE_B: &str = "core-b";
const NOW: u64 = 1_800_000_000_000;

type Tamper = Box<dyn Fn(&str, &mut Value) + Send>;
type Stall = Arc<(Mutex<bool>, Condvar)>;
/// An exec of `verb` that waits on `gate` before host B serves it, or after
/// (`served`), holding back its reply.
struct Hold {
    verb: &'static str,
    served: bool,
    gate: Stall,
}

/// Both machines as the tests see them.
struct World {
    /// Host B's terminals by local address.
    terms: BTreeMap<String, Term>,
    /// The origin's own terminals.
    local: BTreeMap<String, Term>,
    /// The origin's app view of host B's spaces.
    spaces: Vec<AppSpace>,
    next: u32,
    /// Host B's local `hc` mutations.
    host_calls: Vec<String>,
    /// Requests the transport handed to host B, by verb.
    execs: Vec<String>,
    /// Origin app commands.
    app_calls: Vec<String>,
    sends: Vec<(String, String)>,
    machine_state: String,
    /// The core id `hc machine ls` reports for the machine.
    machine_id: String,
    /// The core that actually answers under the machine.
    core_b: String,
    tamper: Option<Tamper>,
    /// Verbs whose request is lost before host B sees it.
    fail_once: Vec<String>,
    /// Verbs host B serves but whose reply is lost.
    lose_reply: Vec<String>,
    /// Verbs whose exec times out.
    time_out: Vec<String>,
    truncate: Option<String>,
    /// The hc error kind the origin's next send fails with.
    send_error: Option<&'static str>,
    /// Every exec waits on this until released.
    stall: Option<Stall>,
    app_down: bool,
    /// Host B's next this many `hc get`s of an agent report no foreground yet.
    fg_pending: u32,
    /// Host B reports another process as every agent's foreground.
    fg_foreign: bool,
    /// Runs right after host B's hc started a terminal.
    after_run: Option<Box<dyn Fn() + Send>>,
    /// Host B's native `hc run` child is killed before it answers: the run
    /// is handed to the core, which creates its terminal only later.
    deferred_run: bool,
    /// The run the core has not finished yet.
    pending_run: Option<RunSpec>,
    /// An exec of one verb that waits on its gate.
    hold: Option<Hold>,
    /// Further names `hc machine ls` reports for core B. Real Herdr forbids
    /// two names for one core; tests use them for the origin's map alone.
    aliases: Vec<String>,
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
fn hc_error(kind: &str) -> anyhow::Error {
    HcError {
        kind: Some(kind.into()),
        text: format!(r#"{{"error":{{"kind":"{kind}"}}}}"#),
    }
    .into()
}

/// Host B's local `hc`.
struct HostHc(Shared);
impl Hc for HostHc {
    fn run(&self, spec: &RunSpec) -> Result<Term> {
        assert!(spec.on.is_none(), "a host runs only locally");
        let mut w = self.0.lock().unwrap();
        if w.terms
            .values()
            .any(|t| t.name.as_deref() == Some(spec.name.as_str()))
        {
            return Err(hc_error("name_taken"));
        }
        w.host_calls.push(format!("run {}", spec.name));
        if w.deferred_run {
            w.pending_run = Some(spec.clone());
            anyhow::bail!("the native hc run was killed before it answered");
        }
        let term = create_term(&mut w, spec);
        if let Some(after) = &w.after_run {
            after();
        }
        Ok(term)
    }
    fn get(&self, terminal: &str) -> Result<Option<Term>> {
        let mut w = self.0.lock().unwrap();
        let Some(mut term) = w.terms.get(terminal).cloned() else {
            return Ok(None);
        };
        if terminal != "t0" && w.fg_foreign {
            term.foreground.as_mut().unwrap().pid = 1;
        }
        if terminal != "t0" && w.fg_pending > 0 {
            w.fg_pending -= 1;
            term.foreground = None;
        }
        Ok(Some(term))
    }
    fn list(&self, _: bool, label: Option<(&str, &str)>) -> Result<Vec<String>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .terms
            .iter()
            .filter(|(_, t)| label.is_none_or(|(k, v)| t.label(k) == Some(v)))
            .map(|(a, _)| a.clone())
            .collect())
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
        // The app drops the ended pane, and a tab it emptied.
        let shown = format!("{MACHINE}/{terminal}");
        for s in &mut w.spaces {
            for t in &mut s.tabs {
                t.terminals.retain(|p| p.terminal != shown);
            }
            s.tabs.retain(|t| !t.terminals.is_empty());
        }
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
/// The terminal host B's core creates for `spec`, shown in its space.
fn create_term(w: &mut World, spec: &RunSpec) -> Term {
    w.next += 1;
    let local = format!("t{}", w.next);
    let labels: BTreeMap<_, _> = spec.labels.iter().cloned().collect();
    let program = Path::new(&spec.argv[0])
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    if let Some(at) = spec.argv.iter().position(|a| a == "--session-dir") {
        let dir = Path::new(&spec.argv[at + 1]);
        std::fs::write(dir.join(format!("2026-01-01_sess-{local}.jsonl")), "{}\n").unwrap();
    }
    let pid = w.pid;
    let mut term = term_json(&local, json!(labels), pid, 5000 + u64::from(w.next), &program);
    term.cwd = spec.cwd.to_string_lossy().into_owned();
    term.name = Some(spec.name.clone());
    w.terms.insert(local.clone(), term.clone());
    let space = format!("{MACHINE}/{}", labels["herdr.space"]);
    if let Some(s) = w.spaces.iter_mut().find(|s| s.id == space) {
        s.tabs.push(AppTab {
            id: format!("{MACHINE}/tab-{local}"),
            name: "tab".into(),
            terminals: vec![AppTerm {
                terminal: format!("{MACHINE}/{local}"),
                pane: "p".into(),
            }],
        });
    }
    term
}

/// Waits until `gate` is released, for at most 40 s.
fn wait_for(gate: &Stall) {
    let (lock, cv) = &**gate;
    let released = lock.lock().unwrap();
    let _ = cv
        .wait_timeout_while(released, Duration::from_secs(40), |r| !*r)
        .unwrap();
}
fn release(gate: &Stall) {
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
}

/// `hc exec --on <core id>`, served by host B's real `remote` verbs. Herdr
/// checks the core on connect: addressed to any other core, nothing arrives.
struct SimExec {
    world: Shared,
    root: PathBuf,
}
impl Exec for SimExec {
    fn exec(&self, on: &str, argv: &[String], input: Option<&[u8]>, _: u64) -> Result<ExecReply> {
        assert_ne!(on, MACHINE, "operations are addressed by core id, never by name");
        let stall = self.world.lock().unwrap().stall.clone();
        if let Some(stall) = stall {
            wait_for(&stall);
        }
        let input = input.unwrap_or_default().to_vec();
        let at = argv.iter().position(|a| a == "remote").expect("remote verb");
        let verb = {
            let mut w = self.world.lock().unwrap();
            if w.machine_state != "connected" || on != w.core_b {
                return Err(hc_error("unavailable"));
            }
            let verb = match argv[at + 1].as_str() {
                "serve" => {
                    let line = input.split(|b| *b == b'\n').next().unwrap_or_default();
                    Header::parse(line).map_or("?".into(), |(h, _)| h.verb)
                }
                other => other.to_owned(),
            };
            if let Some(i) = w.fail_once.iter().position(|v| *v == verb) {
                w.fail_once.remove(i);
                anyhow::bail!("connection lost during {verb}");
            }
            w.execs.push(verb.clone());
            if let Some(i) = w.time_out.iter().position(|v| *v == verb) {
                w.time_out.remove(i);
                return Ok(ExecReply {
                    timed_out: true,
                    ..ExecReply::default()
                });
            }
            verb
        };
        let held = |served: bool| {
            let w = self.world.lock().unwrap();
            let gate = w.hold.as_ref().filter(|h| h.verb == verb && h.served == served);
            let gate = gate.map(|h| h.gate.clone());
            drop(w);
            if let Some(gate) = gate {
                wait_for(&gate);
            }
        };
        held(false);
        let ctx = host_ctx(&self.root, self.world.clone());
        let (mut reply, code) = match argv[at + 1].as_str() {
            "serve" => {
                let answer = host::serve(&ctx, None, &input);
                (answer.reply, answer.exit)
            }
            other => panic!("unknown remote command {other}"),
        };
        held(true);
        let mut w = self.world.lock().unwrap();
        if let Some(i) = w.lose_reply.iter().position(|v| *v == verb) {
            w.lose_reply.remove(i);
            anyhow::bail!("connection reset before the {verb} reply");
        }
        if let (Some(tamper), Some(payload)) = (&w.tamper, reply["payload"].as_str()) {
            // A tampering host still signs what it sends.
            let mut payload: Value = serde_json::from_str(payload).unwrap();
            if let Some(ok) = payload.get_mut("ok") {
                tamper(&verb, ok);
            }
            let key = remote::load_key(&remote::host_key_path(&CoordPaths::new(&self.root), ORIGIN))
                .unwrap()
                .unwrap();
            reply = remote::sign_reply(&key, &payload);
        }
        Ok(ExecReply {
            code: Some(code),
            stdout: serde_json::to_vec(&reply)?,
            stderr: Vec::new(),
            timed_out: false,
            truncated: w.truncate.as_deref() == Some(verb.as_str()),
        })
    }
}

/// The origin's `hc`: its own terminals plus host B's, addressed by core id.
struct OriginHc {
    world: Shared,
    host_root: PathBuf,
}
impl Hc for OriginHc {
    fn run(&self, spec: &RunSpec) -> Result<Term> {
        panic!("the origin never starts {} itself", spec.name)
    }
    fn get(&self, terminal: &str) -> Result<Option<Term>> {
        let w = self.world.lock().unwrap();
        let Some((core, local)) = terminal.split_once('/') else {
            return Ok(w.local.get(terminal).cloned());
        };
        if w.machine_state != "connected" || core != w.core_b {
            return Err(hc_error("unavailable"));
        }
        // As ProcHc normalizes it: the address asked for.
        Ok(w.terms.get(local).cloned().map(|mut t| {
            t.address = terminal.to_owned();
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
        terminals.extend(
            w.terms
                .iter()
                .filter(|(_, t)| matches(t))
                .map(|(a, _)| format!("{MACHINE}/{a}")),
        );
        Ok(Listing {
            terminals,
            unreachable: Vec::new(),
        })
    }
    fn send(&self, terminal: &str, text: &str) -> Result<SendOutcome> {
        let mut w = self.world.lock().unwrap();
        if let Some(kind) = w.send_error.take() {
            return Err(hc_error(kind));
        }
        w.sends.push((terminal.into(), text.into()));
        Ok(SendOutcome {
            turn: 2,
            started: Some(true),
            status: None,
        })
    }
    fn send_command(&self, terminal: &str, text: &str) -> Command {
        self.world
            .lock()
            .unwrap()
            .sends
            .push((terminal.into(), text.into()));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", r#"printf '{"turn":2,"started":true,"status":null}'"#]);
        cmd
    }
    fn label(&self, terminal: &str, _: &[(&str, &str)]) -> Result<()> {
        panic!("the origin never labels {terminal}")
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
        let mut machines = vec![MachineInfo {
            name: MACHINE.into(),
            id: Some(w.machine_id.clone()),
            state: w.machine_state.clone(),
        }];
        machines.extend(w.aliases.iter().map(|name| MachineInfo {
            name: name.clone(),
            id: Some(w.machine_id.clone()),
            state: w.machine_state.clone(),
        }));
        Ok(machines)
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
        w.app_calls.push(format!("{name} {id}"));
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
        path: vec![root.join("bin")],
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
    /// Both machines paired with one key file and the machine enrolled.
    fn new() -> Env {
        let env = Env::unpaired();
        let file = env.keygen("pair.key");
        host::pair(&env.host(), ORIGIN, &file).unwrap();
        let enrolled = env.enroll(&env.origin(), &file).unwrap();
        assert_eq!(enrolled["core_id"], CORE_B);
        env.w().execs.clear();
        env
    }
    /// A new pairing key file in the origin's scratch space.
    fn keygen(&self, name: &str) -> PathBuf {
        let file = self.a.path().join(name);
        remote::keygen(&file).unwrap();
        file
    }
    fn enroll(&self, ctx: &Ctx, file: &Path) -> Result<Value> {
        remote::enroll(ctx, MACHINE, Path::new("/path/to/kit-coord"), self.b.path(), file)
    }
    /// Both machines, the host listing this origin, nothing paired yet.
    fn unpaired() -> Env {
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
        // The host's OMP is a native executable: this test binary.
        let bin = b.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), bin.join("omp")).unwrap();
        let script = bin.join("omp-script");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            host.dir.join("delegate.json"),
            json!({"origins":{
                ORIGIN:{"name":"host-a","cwd_roots":[work],
                    "roles":["coord-default","claude-role","spent","unsigned","script-role","relative-role"]},
                "core-c":{"name":"other","cwd_roots":[work],"roles":["coord-default"]}}})
            .to_string(),
        )
        .unwrap();
        let role = |name: &str, harness: &str, start: &str, model: Option<&str>| {
            let model = model.map(|m| format!("model: {m}\n")).unwrap_or_default();
            std::fs::write(
                host.roles.join(format!("{name}.md")),
                format!("---\nharness: {harness}\n{model}start: {start}\nsession: dir\n---\nBody\n"),
            )
            .unwrap();
        };
        std::fs::write(
            host.roles.join("claude-role.md"),
            "---\nharness: claude\nstart: claude {brief}\nsession: none\n---\nBody\n",
        )
        .unwrap();
        role(
            "spent",
            "omp",
            "omp --session-dir {session_dir} {brief}",
            Some("anthropic/claude-opus-5-5"),
        );
        role(
            "unsigned",
            "omp",
            "omp --session-dir {session_dir} {brief}",
            Some("github-copilot/gpt-6"),
        );
        role("script-role", "omp", "omp-script --session-dir {session_dir} {brief}", None);
        role("relative-role", "omp", "./omp --session-dir {session_dir} {brief}", None);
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
            app_calls: Vec::new(),
            sends: Vec::new(),
            machine_state: "connected".into(),
            machine_id: CORE_B.into(),
            core_b: CORE_B.into(),
            tamper: None,
            fail_once: Vec::new(),
            lose_reply: Vec::new(),
            time_out: Vec::new(),
            truncate: None,
            send_error: None,
            stall: None,
            hold: None,
            aliases: Vec::new(),
            app_down: false,
            fg_pending: 0,
            fg_foreign: false,
            after_run: None,
            deferred_run: false,
            pending_run: None,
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
    /// Whether the host keeps nothing of the task but its seal.
    fn tombstone_only(&self, task: &TaskId) -> bool {
        let names: Vec<_> = std::fs::read_dir(self.host_dir(task))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names == ["sealed.json"]
    }
    /// The roles host B allows this origin.
    fn allow_roles(&self, roles: &[&str]) {
        let path = CoordPaths::new(self.b.path()).dir.join("delegate.json");
        let mut delegation: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        delegation["origins"][ORIGIN]["roles"] = json!(roles);
        std::fs::write(&path, delegation.to_string()).unwrap();
    }
    /// The delegate's own `kit-coord report` or `note` on host B.
    fn file(&self, filing: Filing<'_>) -> Result<Value> {
        let ctx = self.host();
        let term = self.w().terms["t1"].clone();
        let caller = host::recognize(&ctx, "t1", &term)?;
        host::file(&ctx, &caller, filing)
    }
    fn report(&self, filing: Filing<'_>) -> Value {
        self.file(filing).unwrap()
    }
    fn pinned(&self, ctx: &Ctx) -> Host {
        Host::pin(ctx, MACHINE).unwrap()
    }
    fn outbox_len(&self, task: &TaskId) -> usize {
        std::fs::read_dir(self.host_dir(task).join("outbox"))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            })
            .count()
    }
    fn runs(&self) -> usize {
        self.w()
            .host_calls
            .iter()
            .filter(|c| c.starts_with("run "))
            .count()
    }
    /// The agent's process ends on host B.
    fn finish(&self, local: &str) {
        self.w().terms.get_mut(local).unwrap().state = "finished".into();
    }
    /// Host B's core finishes the deferred native run: its terminal appears.
    fn appear(&self) {
        let mut w = self.w();
        let spec = w.pending_run.take().expect("a deferred run");
        create_term(&mut w, &spec);
    }
    /// Host B's core restarts and `--keep` revives the terminal: same address,
    /// creation time and labels, another process.
    fn revive(&self, local: &str) {
        let pid = std::os::unix::process::parent_id();
        let mut w = self.w();
        let term = w.terms.get_mut(local).unwrap();
        term.pid = Some(pid);
        term.foreground.as_mut().unwrap().pid = pid as i32;
    }
    /// A watcher loop that finished all remote work it started.
    fn watch(&self, ctx: &Ctx, core: &mut Core) {
        let j = ctx.journal().unwrap();
        core.reconcile(ctx, &j).unwrap();
        core.settle_remote(ctx, &j);
        core.tick(ctx, &j, &super::config::Config::default()).unwrap();
        core.settle_remote(ctx, &j);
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
fn question(summary: &str) -> Filing<'_> {
    Filing::Report {
        outcome: cli::ReportKind::Question,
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
fn task_of(ctx: &Ctx, task: &TaskId) -> super::state::Task {
    ctx.journal().unwrap().read_state().unwrap().tasks[task].clone()
}
fn address(local: &str) -> String {
    format!("{CORE_B}/{local}")
}

#[test]
fn placement_is_journaled_first_and_launched_by_the_host_with_a_pinned_program() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, task) = env.started(&ctx);
    let kinds = env.journal(&ctx);
    let at = |k: &str| kinds.iter().position(|x| x == k).unwrap();
    assert!(at("task.placed") < at("res.intent"));
    assert!(at("res.intent") < at("task.remote_prepared"));
    assert!(at("task.remote_prepared") < at("res.created"));
    assert_eq!(at("res.created") + 1, at("task.started"));
    {
        let w = env.w();
        assert_eq!(w.execs, ["hello", "prepare", "launch", "session"]);
        let t1 = &w.terms["t1"];
        assert_eq!(t1.label("coord.origin"), Some(ORIGIN));
        assert_eq!(t1.label("coord.task"), Some(task.as_str()));
        assert_eq!(t1.label("coord.ws"), Some(ws.as_str()));
        assert_eq!(t1.label("herdr.space"), Some("sp1"));
        // Only the tab holding exactly our terminal is renamed.
        assert_eq!(w.app_calls, [format!("tab.rename {MACHINE}/tab-t1")]);
    }
    let t = task_of(&ctx, &task);
    assert_eq!(t.state, TaskState::Running);
    assert_eq!(t.terminal.as_deref(), Some(address("t1").as_str()));
    assert_eq!(t.tab.as_deref(), Some(format!("{MACHINE}/tab-t1").as_str()));
    let binding = t.remote_binding.unwrap();
    assert_eq!(binding.core_id, CORE_B);
    assert_eq!(binding.incarnation.pid, std::process::id());
    assert_eq!(
        binding.exe,
        std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
    );
    assert!(env.host_dir(&task).join("launch.json").is_file());
    let prepared: Value =
        serde_json::from_slice(&std::fs::read(env.host_dir(&task).join("prepared.json")).unwrap())
            .unwrap();
    assert_eq!(prepared["argv"][0], json!(binding.exe));
}

#[test]
fn remote_refusals_happen_before_any_journal_change_or_launch() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let before = env.journal(&ctx);
    let refused = |mutate: &dyn Fn(&mut cli::TaskStart), expected: &str| {
        let mut a = env.args(&ws, "coord-default");
        mutate(&mut a);
        let err = place::task_start(&ctx, &person(), &a).unwrap_err();
        assert_eq!(code(&err), expected, "{err:#}");
        assert_eq!(env.journal(&ctx), before);
        assert_eq!(env.runs(), 0);
    };
    refused(&|a| a.role = Some("claude-role".into()), "remote_harness_unsupported");
    refused(&|a| a.role = Some("nobody".into()), "remote_role_not_allowed");
    refused(&|a| a.role = Some("script-role".into()), "remote_program_unpinned");
    refused(&|a| a.role = Some("relative-role".into()), "remote_program_unpinned");
    refused(&|a| a.space = Some("sp1".into()), "space_unavailable");
    refused(&|a| a.on = Some("host-c".into()), "space_unavailable");
    refused(
        &|a| {
            a.rung = 5;
            a.space = None;
            a.folder = Some(PathBuf::from("/path/to/folder"));
            a.rejected.extend(["3=no".into(), "4=no".into()]);
            a.on = Some(MACHINE.into());
        },
        "remote_rung_unsupported",
    );
    env.w().machine_state = "unreachable".into();
    refused(&|_| {}, "remote_unreachable");
    env.w().machine_state = "connected".into();
    env.w().machine_id = "core-x".into();
    refused(&|_| {}, "remote_identity_mismatch");
    env.w().machine_id = CORE_B.into();
    // The host's own folder check, passed on before anything is recorded.
    env.w().spaces[0].folder = "/elsewhere".into();
    refused(&|_| {}, "remote_cwd_not_allowed");
}

#[test]
fn host_usage_gates_remote_placement_like_local_usage() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    // Host B's own usage cache: Claude exhausted, Copilot signed out.
    let usage = env.b.path().join("usage");
    std::fs::create_dir_all(&usage).unwrap();
    std::fs::set_permissions(&usage, std::fs::Permissions::from_mode(0o700)).unwrap();
    let limit = |provider: &str, window: &str, used: f64, level: &str| {
        json!({"fetched_at_ms": NOW, "limits": [{"id": format!("{provider}:{window}:0"),
            "window": window, "tier": null, "unit": "percent", "used_fraction": used, "used": null,
            "limit": null, "remaining": null, "unlimited": false, "level": level,
            "resets_at_ms": NOW + 600_000}]})
    };
    let snapshot = json!({"schema": 3,
        "omp": {"attempted_at_ms": NOW, "succeeded_at_ms": NOW, "next_attempt_at_ms": NOW + 300_000,
            "failures": 0, "providers": [
                {"provider": "codex", "state": "available", "error": null,
                 "accounts": [limit("codex", "7d", 0.1, "ok")]},
                {"provider": "claude", "state": "available", "error": null,
                 "accounts": [limit("claude", "5h", 1.0, "exhausted")]},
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
        assert_eq!(placed.data["host"]["core_id"], CORE_B);
    }
}
fn remote_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Fault 1: a question with an attachment filed while the watcher is down,
/// then the agent is gone or replaced before the watcher reconnects.
#[test]
fn a_queued_question_survives_the_agent_ending_or_being_replaced_exactly_once() {
    for replaced in [false, true] {
        let env = Env::new();
        let ctx = env.origin();
        let (_, task) = env.started(&ctx);
        let shot = env.repo.join("shot.png");
        std::fs::write(&shot, b"png").unwrap();
        env.report(Filing::Report {
            outcome: cli::ReportKind::Question,
            summary: "red or blue?",
            result: None,
            attach: &[shot],
            attach_ref: &[],
        });
        if replaced {
            env.revive("t1");
        } else {
            env.finish("t1");
        }
        let mut core = Core::new("development".into(), 0);
        env.watch(&ctx, &mut core);
        env.later(60_000);
        env.watch(&ctx, &mut core);
        let reports = kinds_of(&ctx, "task.reported");
        assert_eq!(reports.len(), 1, "replaced={replaced}");
        assert_eq!(reports[0].data["outcome"], "question");
        assert_eq!(kinds_of(&ctx, "task.dormant").len(), 1);
        assert!(kinds_of(&ctx, "task.remote_rejected").is_empty());
        let t = task_of(&ctx, &task);
        assert_eq!(t.state, TaskState::Dormant);
        assert_eq!(t.summary.as_deref(), Some("red or blue?"));
        assert_eq!(
            t.blocked.as_ref().unwrap().outcome,
            super::kinds::Outcome::Question
        );
        assert_eq!(t.attachments.len(), 1);
        assert_eq!(t.attachments[0].mode, AttachmentMode::Staged);
        assert_eq!(env.outbox_len(&task), 0);
        // Never killed: a replaced terminal may hold the person's work.
        assert!(env.w().host_calls.iter().all(|c| !c.starts_with("kill")));
    }
}

/// Fault 2: the largest entry a host accepts fits the origin's journal; an
/// entry too large for it is rejected for good and wedges nothing.
#[test]
fn a_maximal_entry_appends_and_an_oversize_one_is_rejected_without_wedging() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    // Summary at its encoded cap, eight references at their label and source caps.
    let summary = "\u{1}".repeat(host::MAX_SUMMARY / 6 - 1);
    assert!(host::encoded_len(&summary) <= host::MAX_SUMMARY);
    let refs: Vec<PathBuf> = (0..8)
        .map(|i| {
            let name = format!("{i}{}", "n".repeat(250));
            let dirs = "d".repeat(host::MAX_FIELD - 256 - 4);
            PathBuf::from(format!("/{dirs}/{name}"))
        })
        .collect();
    env.report(Filing::Report {
        outcome: cli::ReportKind::Progress,
        summary: &summary,
        result: None,
        attach: &[],
        attach_ref: &refs,
    });
    // Filed before the caps existed: far too large for any journal entry.
    env.report(Filing::Note("placeholder"));
    let entry = env.host_dir(&task).join("outbox/2/entry.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&entry).unwrap()).unwrap();
    value["text"] = json!("x".repeat(70_000));
    std::fs::write(&entry, serde_json::to_vec(&value).unwrap()).unwrap();
    env.report(question("which API?"));
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    let progress = kinds_of(&ctx, "task.progress");
    assert_eq!(progress.len(), 1);
    assert_eq!(progress[0].data["attachments"].as_array().unwrap().len(), 8);
    let rejected = kinds_of(&ctx, "task.remote_rejected");
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].data["seq"], 2);
    assert_eq!(kinds_of(&ctx, "task.reported")[0].data["summary"], "which API?");
    assert_eq!(task_of(&ctx, &task).remote_seq, 3);
    assert_eq!(env.outbox_len(&task), 0);
    // An entry over the host's own caps is never accepted.
    let err = env.file(question(&"x".repeat(host::MAX_SUMMARY))).unwrap_err();
    assert_eq!(code(&err), "summary_too_large");
}

/// Fault 3: an acknowledgement interrupted mid-delete, or after detaching
/// the entry, never stops later entries.
#[test]
fn an_interrupted_ack_never_poisons_later_entries() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let host = env.pinned(&ctx);
    env.report(Filing::Note("one"));
    env.w().fail_once.push("ack".into());
    assert!(ingest::drain(&host, &ctx.paths, &task, &|| NOW).is_err());
    // The ack process died after unlinking the metadata of entry 1.
    std::fs::remove_file(env.host_dir(&task).join("outbox/1/entry.json")).unwrap();
    env.report(Filing::Note("two"));
    ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
    let notes: Vec<_> = kinds_of(&ctx, "task.note")
        .iter()
        .map(|e| e.data["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(notes, ["one", "two"]);
    assert!(kinds_of(&ctx, "task.remote_rejected").is_empty());
    assert_eq!(env.outbox_len(&task), 0);
    // An ack that detached entry 3 but died before deleting it.
    env.report(Filing::Note("three"));
    env.w().fail_once.push("ack".into());
    assert!(ingest::drain(&host, &ctx.paths, &task, &|| NOW).is_err());
    let outbox = env.host_dir(&task).join("outbox");
    std::fs::rename(outbox.join("3"), outbox.join(".acked-3-0123456789ab")).unwrap();
    env.report(Filing::Note("four"));
    ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
    assert_eq!(kinds_of(&ctx, "task.note").len(), 4);
    assert_eq!(std::fs::read_dir(&outbox).unwrap().count(), 0);
}

/// Fault 4: a live remote agent is never handed a new task.
#[test]
fn remote_rung_one_handover_is_refused_before_any_change() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, first) = env.started(&ctx);
    let before = env.journal(&ctx);
    env.w().execs.clear();
    let mut a = env.args(&ws, "coord-default");
    a.rung = 1;
    a.space = None;
    a.rejected.clear();
    a.session_of = Some(first.as_str().into());
    let err = place::task_start(&ctx, &person(), &a).unwrap_err();
    assert_eq!(code(&err), "remote_handover_unsupported");
    assert_eq!(env.journal(&ctx), before);
    assert!(env.w().execs.is_empty());
    assert!(env.w().sends.is_empty());
    // A dormant one cannot be resumed either.
    env.finish("t1");
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    let err = place::task_start(&ctx, &person(), &a).unwrap_err();
    assert_eq!(code(&err), "remote_resume_unsupported");
}

/// Fault 5: closing fences the host outbox and drains it first; an
/// unreachable host is refused unless the person discards what it holds.
#[test]
fn close_drains_what_the_host_accepted_and_is_fenced() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    // Accepted by the host, not yet seen by the origin.
    env.report(done("finished"));
    // A drain racing the close waits for it, never ingests beside it.
    let lock = ingest::drain_lock(&ctx.paths, &task, Duration::from_secs(1)).unwrap();
    let err = ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap_err();
    assert_eq!(code(&err), "task_busy");
    assert_eq!(env.outbox_len(&task), 1);
    drop(lock);
    // Even as the Space's last occupant, release keeps the agent running.
    env.w().spaces[0].tabs.remove(0);
    let out = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    assert_eq!(out["remote_final_seq"], 1);
    let kinds = env.journal(&ctx);
    let reported = kinds.iter().position(|k| k == "task.reported").unwrap();
    let closed = kinds.iter().position(|k| k == "task.closed").unwrap();
    assert!(reported < closed);
    let close = kinds_of(&ctx, "task.closed").pop().unwrap();
    assert_eq!(close.data["remote"]["final_seq"], 1);
    // Sealed: nothing more is accepted from the agent.
    let err = env.file(Filing::Note("late")).unwrap_err();
    assert_eq!(code(&err), "task_sealed");
    assert!(env.w().host_calls.iter().all(|c| !c.starts_with("kill")));
}

#[test]
fn close_while_disconnected_is_refused_or_discards_explicitly() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(done("finished"));
    env.w().machine_state = "unreachable".into();
    let before = env.journal(&ctx);
    let err = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable");
    assert_eq!(env.journal(&ctx), before);
    place::task_close(&ctx, &person(), &task, "done", None, true).unwrap();
    let t = task_of(&ctx, &task);
    assert_eq!(t.state, TaskState::Closed);
    assert!(t.remote_close.unwrap().discard_unread);
    assert!(t.remote_cleanup.is_some());
    assert!(env.host_dir(&task).exists());
    // Once reachable, the host's records are removed and cleanup is recorded.
    env.w().machine_state = "connected".into();
    env.finish("t1");
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert!(env.tombstone_only(&task));
    assert!(kinds_of(&ctx, "task.reported").is_empty());
}

/// A filing interrupted after it reserved its number but before publishing
/// leaves a gap: the seal names the last published or acknowledged entry, so
/// an ordinary close still finishes.
#[test]
fn a_reserved_but_unpublished_number_never_blocks_close() {
    for drained in [false, true] {
        let env = Env::new();
        let ctx = env.origin();
        let (_, task) = env.started(&ctx);
        env.report(Filing::Note("one"));
        if drained {
            ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
            assert_eq!(env.outbox_len(&task), 0);
        }
        // What the crash leaves: the counter moved, the entry never appeared.
        std::fs::write(env.host_dir(&task).join("outbox.seq"), "2").unwrap();
        let out = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
        assert_eq!(out["remote_final_seq"], 1, "drained={drained}");
        let kinds = env.journal(&ctx);
        let note = kinds.iter().position(|k| k == "task.note").unwrap();
        let closed = kinds.iter().position(|k| k == "task.closed").unwrap();
        assert!(note < closed);
        assert_eq!(task_of(&ctx, &task).state, TaskState::Closed);
    }
}

/// A report filed after such a gap is ingested, and close waits for it.
#[test]
fn a_report_after_an_unpublished_number_is_ingested_before_close() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(Filing::Note("one"));
    std::fs::write(env.host_dir(&task).join("outbox.seq"), "2").unwrap();
    assert_eq!(env.report(question("red or blue?"))["seq"], 3);
    // While entry 3 has not arrived the close is refused and nothing closes.
    env.w().tamper = Some(Box::new(|verb, v| {
        if verb == "drain" {
            v["entries"].as_array_mut().unwrap().retain(|e| e["seq"] != 3);
        }
    }));
    let err = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap_err();
    assert_eq!(code(&err), "remote_unread");
    assert!(kinds_of(&ctx, "task.closed").is_empty());
    assert_eq!(task_of(&ctx, &task).remote_seq, 1);
    env.w().tamper = None;
    let out = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    assert_eq!(out["remote_final_seq"], 3);
    let kinds = env.journal(&ctx);
    let reported = kinds.iter().position(|k| k == "task.reported").unwrap();
    let closed = kinds.iter().position(|k| k == "task.closed").unwrap();
    assert!(reported < closed);
    assert_eq!(kinds_of(&ctx, "task.note").len(), 1);
    assert_eq!(task_of(&ctx, &task).remote_seq, 3);
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A close that wins against placement before the host prepared anything
/// leaves a tombstone: the starter's later prepare and launch are refused
/// before anything runs, its intent is abandoned, and the close stays ordinary.
#[test]
fn a_close_before_prepare_fences_the_start() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "prepare",
        served: false,
        gate: gate.clone(),
    });
    let args = env.args(&ws, "coord-default");
    std::thread::scope(|scope| {
        let starter = scope.spawn(|| place::task_start(&env.origin(), &person(), &args));
        wait_until("the placement", || !kinds_of(&ctx, "task.placed").is_empty());
        let out = place::task_close(&ctx, &person(), &task, "not needed", None, false).unwrap();
        assert_eq!(out["remote_final_seq"], 0);
        release(&gate);
        let err = starter.join().unwrap().unwrap_err();
        assert_eq!(code(&err), "task_sealed", "{err:#}");
    });
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert!(state.intents.is_empty());
    assert!(state.anomalies.is_empty());
    let t = &state.tasks[&task];
    assert_eq!(t.state, TaskState::Closed);
    assert!(t.outcome.is_none(), "closed by the person, not abandoned");
    assert!(!t.remote_close.as_ref().unwrap().discard_unread);
    let closed = kinds_of(&ctx, "task.closed");
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].data["reason"], "not needed");
    assert!(!env.host_dir(&task).join("prepared.json").exists());
    let err = env
        .pinned(&ctx)
        .call("launch", &remote::task_arg(task.as_str()), None)
        .unwrap_err();
    assert_eq!(remote::refusal(&err), Some("task_sealed"));
    assert_eq!(env.runs(), 0);
}

/// A close racing a launch the origin has not recorded yet: the seal returns
/// the host's launch record, the close records the agent as the task's and
/// drains what it filed against it, release checks keep it, and the
/// starter's late reply adds nothing.
#[test]
fn a_close_during_an_unrecorded_launch_owns_and_drains_the_agent() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "launch",
        served: true,
        gate: gate.clone(),
    });
    let args = env.args(&ws, "coord-default");
    let out = std::thread::scope(|scope| {
        let starter = scope.spawn(|| place::task_start(&env.origin(), &person(), &args));
        wait_until("the launch", || env.host_dir(&task).join("launch.json").is_file());
        // Accepted by the host before the origin knows the agent.
        env.report(question("red or blue?"));
        let out = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
        release(&gate);
        let err = starter.join().unwrap().unwrap_err();
        assert_eq!(code(&err), "task_closed", "{err:#}");
        out
    });
    assert_eq!(out["remote_final_seq"], 1);
    let kinds = env.journal(&ctx);
    let at = |k: &str| kinds.iter().position(|x| x == k).unwrap();
    assert!(at("task.started") < at("task.reported"));
    assert!(at("task.reported") < at("task.closed"));
    assert_eq!(kinds_of(&ctx, "res.created").len(), 1);
    assert_eq!(kinds_of(&ctx, "task.started").len(), 1);
    assert_eq!(kinds_of(&ctx, "task.reported").len(), 1);
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert!(state.anomalies.is_empty());
    assert!(state.intents.is_empty());
    let t = &state.tasks[&task];
    assert_eq!(t.state, TaskState::Closed);
    assert_eq!(t.remote_seq, 1);
    assert_eq!(t.remote_binding.as_ref().unwrap().incarnation.terminal, "t1");
    // Owned once, and kept: release never ends a remote pane.
    let tabs: Vec<_> = state
        .resources
        .iter()
        .filter(|r| r.r.r#type == ResType::Tab)
        .collect();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].r.name, address("t1"));
    assert_eq!(tabs[0].task.as_ref(), Some(&task));
    assert!(tabs[0].owned && !tabs[0].released);
    let checks = out["checks"].as_array().unwrap();
    assert!(checks.iter().any(|c| c["ok"] == false), "{checks:?}");
    assert!(env.w().host_calls.iter().all(|c| !c.starts_with("kill")));
    assert_eq!(env.runs(), 1);
}

/// Fault 6: a link that drops after the host confirmed the agent but before
/// the send leaves the question open.
#[test]
fn a_send_that_may_not_have_arrived_leaves_the_question_open() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(question("red or blue?"));
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    for (kind, expected, recorded) in [
        ("unavailable", "send_unconfirmed", "task.send_unconfirmed"),
        ("not_found", "operation_failed", "task.send_failed"),
    ] {
        env.w().send_error = Some(kind);
        let err = place::task_send(&ctx, &person(), &task, "blue").unwrap_err();
        assert_eq!(code(&err), expected, "{err:#}");
        assert_eq!(kinds_of(&ctx, recorded).len(), 1);
        let t = task_of(&ctx, &task);
        assert!(t.blocked.is_some(), "the question stays open");
        assert!(t.send_pending.is_none());
    }
    assert_eq!(kinds_of(&ctx, "task.send_pending").len(), 2);
    assert!(kinds_of(&ctx, "task.sent").is_empty());
    assert!(env.w().sends.is_empty());
    // Confirmed delivery answers it.
    place::task_send(&ctx, &person(), &task, "blue").unwrap();
    assert_eq!(kinds_of(&ctx, "task.sent").len(), 1);
    assert!(task_of(&ctx, &task).blocked.is_none());
    assert_eq!(env.w().sends[0].0, address("t1"));
}

/// Finding 6: a question the agent files while the answer to an earlier one
/// is delivered stays open with the person's question about it; the answer
/// closes only the earlier one. With nothing newer, an answer closes all.
#[test]
fn a_confirmed_answer_closes_only_the_question_it_answered() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, task) = env.started(&ctx);
    let drain = || ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    let ask = |qid: &str| {
        let asked = Kind::QuestionAsked {
            qid: qid.into(),
            text: qid.into(),
            options: None,
        };
        let j = ctx.journal().unwrap();
        j.lock()
            .unwrap()
            .append(
                &super::kinds::Actor::Coordinator,
                NOW,
                vec![(Some(ws.clone()), Some(task.clone()), asked)],
            )
            .unwrap();
    };
    env.report(question("red or blue?"));
    drain();
    ask("q1");
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "verify",
        served: true,
        gate: gate.clone(),
    });
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| place::task_send(&env.origin(), &person(), &task, "blue"));
        wait_until("the pending send", || {
            !kinds_of(&ctx, "task.send_pending").is_empty()
        });
        env.report(question("light or dark?"));
        drain();
        ask("q2");
        release(&gate);
        sender.join().unwrap().unwrap();
    });
    let pending = &kinds_of(&ctx, "task.send_pending")[0];
    let sent = &kinds_of(&ctx, "task.sent")[0];
    let newer = kinds_of(&ctx, "task.reported")[1].seq;
    assert_eq!(pending.data["answers_upto"], sent.data["answers_upto"]);
    assert!(sent.data["answers_upto"].as_u64().unwrap() < pending.seq);
    assert!(pending.seq < newer && newer < sent.seq);
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert!(state.anomalies.is_empty(), "{:?}", state.anomalies);
    let t = &state.tasks[&task];
    assert_eq!(t.state, TaskState::Reported);
    assert_eq!(t.blocked.as_ref().unwrap().text, "light or dark?");
    assert!(state.questions["q1"].answered.is_some(), "the answered one closes");
    assert!(state.questions["q2"].answered.is_none());
    let items = super::views::attention(&state, None);
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(
        (items[0].kind.as_str(), items[0].text.as_str()),
        ("task_question", "light or dark?")
    );
    assert_eq!(items[0].qid.as_deref(), Some("q2"));
    let board = super::views::board(&state, None, NOW, false);
    assert_eq!(board["open_questions"].as_array().unwrap().len(), 1);
    assert_eq!(board["open_questions"][0]["qid"], "q2");
    assert_eq!(board["workstreams"][0]["tasks"][0]["needs_you"], true);
    // Nothing newer: the answer closes the question as before.
    place::task_send(&ctx, &person(), &task, "dark").unwrap();
    let state = ctx.journal().unwrap().read_state().unwrap();
    let t = &state.tasks[&task];
    assert_eq!(t.state, TaskState::Running);
    assert!(t.blocked.is_none());
    assert!(state.questions["q2"].answered.is_some());
    assert!(super::views::attention(&state, None).is_empty());
    assert_eq!(
        super::views::board(&state, None, NOW, false)["open_questions"],
        json!([])
    );
}

/// Fault 7: a start interrupted after the host launched is finished from
/// the recorded placement, whatever the workstream folder says now.
#[test]
fn an_interrupted_start_recovers_from_its_recorded_placement() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().lose_reply.push("launch".into());
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable");
    let task = TaskId::new(&ws, 1);
    assert_eq!(task_of(&ctx, &task).state, TaskState::Placed);
    assert!(env.host_dir(&task).join("launch.json").is_file());
    // The workstream's folder moves on before recovery.
    let mut other = super::kinds::ResourceRef::new(ResType::Space, format!("{MACHINE}/sp2"));
    other.folder = Some("/elsewhere".into());
    ctx.journal()
        .unwrap()
        .lock()
        .unwrap()
        .append(
            &person().actor(),
            NOW,
            vec![(Some(ws.clone()), None, Kind::ResAdopted(other))],
        )
        .unwrap();
    // A crash between the two lines of the start had already written the tab.
    let mut tab = super::kinds::ResourceRef::new(ResType::Tab, address("t1"));
    tab.space = Some(format!("{MACHINE}/sp1"));
    ctx.journal()
        .unwrap()
        .lock()
        .unwrap()
        .append(
            &person().actor(),
            NOW,
            vec![(Some(ws.clone()), Some(task.clone()), Kind::ResCreated(tab))],
        )
        .unwrap();
    env.later(130_000);
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    let t = task_of(&ctx, &task);
    assert_eq!(t.state, TaskState::Running);
    assert_eq!(t.cwd.as_deref(), Some(env.repo.as_path()));
    assert_eq!(kinds_of(&ctx, "res.created").len(), 1);
    assert_eq!(kinds_of(&ctx, "task.started").len(), 1);
    assert!(ctx.journal().unwrap().read_state().unwrap().intents.is_empty());
    assert_eq!(env.runs(), 1);
}

/// Fault 8: a host that cannot be read is unknown, never gone, and a stalled
/// host never delays local watcher work.
#[test]
fn an_unreadable_host_is_unknown_and_a_stalled_one_never_blocks_the_loop() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.finish("t1");
    let mut core = Core::new("development".into(), 0);
    for fault in ["fail", "time_out"] {
        match fault {
            "fail" => env.w().fail_once.push("verify".into()),
            _ => env.w().time_out.push("verify".into()),
        }
        let j = ctx.journal().unwrap();
        core.reconcile(&ctx, &j).unwrap();
        core.settle_remote(&ctx, &j);
        core.tick(&ctx, &j, &super::config::Config::default()).unwrap();
        assert!(kinds_of(&ctx, "task.dormant").is_empty(), "{fault}");
        assert_eq!(task_of(&ctx, &task).state, TaskState::Running);
    }
    // Every host call now stalls for up to 40 s.
    let stall: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().stall = Some(stall.clone());
    let j = ctx.journal().unwrap();
    let began = Instant::now();
    core.reconcile(&ctx, &j).unwrap();
    for _ in 0..3 {
        core.tick(&ctx, &j, &super::config::Config::default()).unwrap();
        core.on_line(
            super::watch::Line::Event {
                terminal: format!("{MACHINE}/t1"),
                kind: "status".into(),
            },
            ctx.hc.as_ref(),
        )
        .unwrap();
    }
    super::watch::prepare_heartbeat(
        &ctx,
        &j,
        &core,
        &None,
        &mut crate::deployment::Replacement::default(),
    )
    .unwrap();
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    *stall.0.lock().unwrap() = true;
    stall.1.notify_all();
    core.settle_remote(&ctx, &j);
}

/// Release never ends a remote pane: Herdr closes a Space whose last pane
/// ends and has no conditional operation. An idle delegate with its result
/// recorded is retained, sole occupant or not, and nothing is killed or
/// removed; once its agent ends, the watcher removes the host's records and
/// releases the tab, and the workstream is cleaned.
#[test]
fn release_retains_remote_panes_and_cleans_up_once_the_agent_ends() {
    for sole in [false, true] {
        let env = Env::new();
        let ctx = env.origin();
        let (ws, task) = env.started(&ctx);
        env.report(done("finished"));
        ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
        if sole {
            env.w().spaces[0].tabs.remove(0);
        }
        let unfenced = |checks: &[super::kinds::Check]| {
            checks.iter().any(|c| c.name == "remote_pane_unfenced" && !c.ok)
        };
        let out = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
        let checks: Vec<super::kinds::Check> =
            serde_json::from_value(out["checks"].clone()).unwrap();
        assert!(unfenced(&checks), "{checks:?}");
        let j = ctx.journal().unwrap();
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
        let retained = outcome.retained.unwrap();
        assert_eq!(retained.reason_code, "remote_pane_unfenced");
        assert!(unfenced(&retained.checks));
        // The agent still runs, so its host keeps the records.
        let mut core = Core::new("development".into(), 0);
        env.watch(&ctx, &mut core);
        assert!(env.host_dir(&task).exists());
        assert!(task_of(&ctx, &task).remote_cleanup.is_some());
        // The person ends the pane.
        env.finish("t1");
        env.watch(&ctx, &mut core);
        assert!(env.tombstone_only(&task));
        assert!(task_of(&ctx, &task).remote_cleanup.is_none());
        env.watch(&ctx, &mut core);
        let state = j.read_state().unwrap();
        assert!(
            state
                .resources
                .iter()
                .filter(|r| r.r.r#type == ResType::Tab)
                .all(|r| r.released)
        );
        assert_eq!(state.workstreams[&ws].state, WsState::Cleaned);
        let w = env.w();
        let calls = &w.host_calls;
        assert!(calls.iter().all(|c| !c.starts_with("kill") && !c.starts_with("rm")), "{calls:?}");
        assert!(w.terms.contains_key("t0") && w.terms.contains_key("t1"));
        assert!(
            w.app_calls
                .iter()
                .all(|c| !c.starts_with("tab.close") && !c.starts_with("space.close"))
        );
    }
}

/// A Herdr core restart on the host revives a closed task's agent as another
/// process: the bound incarnation is gone, yet the revived agent still works
/// in the person's pane. Cleanup waits for it like for the bound agent; only
/// once it ended are the records removed and the tab released.
#[test]
fn cleanup_waits_for_a_revived_terminal_of_the_task() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(done("finished"));
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    env.revive("t1");
    let tab_released = || {
        ctx.journal()
            .unwrap()
            .read_state()
            .unwrap()
            .resources
            .iter()
            .filter(|r| r.task.as_ref() == Some(&task) && r.r.r#type == ResType::Tab)
            .all(|r| r.released)
    };
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    let err = env
        .pinned(&ctx)
        .call("forget", &remote::task_arg(task.as_str()), None)
        .unwrap_err();
    assert_eq!(remote::refusal(&err), Some("terminal_live"));
    assert!(!env.tombstone_only(&task));
    assert!(env.host_dir(&task).join("launch.json").exists());
    assert!(task_of(&ctx, &task).remote_cleanup.is_some());
    assert!(!tab_released());
    // The person ends the revived agent's pane.
    env.finish("t1");
    env.watch(&ctx, &mut core);
    assert!(env.tombstone_only(&task));
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert!(tab_released());
    assert!(env.w().host_calls.iter().all(|c| !c.starts_with("kill")));
}

/// Fault 10: no nudge while the outbox is ahead of the journal, and a later
/// generic blocked report keeps the question the person must answer.
#[test]
fn a_reconnect_nudge_waits_for_the_outbox_and_keeps_the_question() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(question("reply red or blue"));
    let cfg = super::config::Config {
        nudge_delegate_secs: 1,
        ..super::config::Config::default()
    };
    let j = ctx.journal().unwrap();
    let mut core = Core::new("development".into(), 0);
    env.w().fail_once.push("drain".into());
    core.reconcile(&ctx, &j).unwrap();
    core.settle_remote(&ctx, &j);
    env.later(5_000);
    for _ in 0..3 {
        core.tick(&ctx, &j, &cfg).unwrap();
        core.settle_remote(&ctx, &j);
    }
    assert!(kinds_of(&ctx, "nudge.sent").is_empty());
    assert!(env.w().sends.is_empty());
    env.later(31_000);
    core.reconcile(&ctx, &j).unwrap();
    core.settle_remote(&ctx, &j);
    env.report(Filing::Report {
        outcome: cli::ReportKind::Blocked,
        summary: "waiting",
        result: None,
        attach: &[],
        attach_ref: &[],
    });
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    let t = task_of(&ctx, &task);
    assert_eq!(t.summary.as_deref(), Some("reply red or blue"));
    assert_eq!(
        t.blocked.unwrap().outcome,
        super::kinds::Outcome::Question
    );
    core.tick(&ctx, &j, &cfg).unwrap();
    assert!(kinds_of(&ctx, "nudge.sent").is_empty());
}

#[tokio::test]
async fn an_idle_remote_agent_is_nudged_only_after_its_host_confirms_it() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, _task) = env.started(&ctx);
    let j = ctx.journal().unwrap();
    let mut core = Core::new("development".into(), 0);
    core.reconcile(&ctx, &j).unwrap();
    core.settle_remote(&ctx, &j);
    let cfg = super::config::Config {
        nudge_delegate_secs: 1,
        ..super::config::Config::default()
    };
    env.later(5_000);
    env.w().execs.clear();
    for _ in 0..500 {
        core.tick(&ctx, &j, &cfg).unwrap();
        if !kinds_of(&ctx, "nudge.sent").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(kinds_of(&ctx, "nudge.sent").len(), 1);
    let w = env.w();
    assert!(w.execs.iter().any(|v| v == "verify"));
    assert_eq!(w.sends[0].0, address("t1"));
}

/// A request to host B signed with `key`.
fn request(key: &Key, origin: &str, dest: &str, verb: &str, ts_ms: u64, body: &[u8]) -> Vec<u8> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).unwrap();
    let header = Header {
        v: remote::PROTOCOL,
        origin: origin.into(),
        dest: dest.into(),
        verb: verb.into(),
        args: BTreeMap::new(),
        ts_ms,
        nonce: remote::hex(&nonce),
        body_len: body.len() as u64,
        body_sha256: remote::sha256_hex(body),
    };
    let mut input = header.line(key);
    input.extend_from_slice(body);
    input
}

/// Fault 11: anything but a fresh request signed with this origin's key for
/// this core is refused with no effect.
#[test]
fn unauthenticated_requests_are_refused_without_effects() {
    let env = Env::new();
    let hctx = env.host();
    let key = remote::load_key(&remote::host_key_path(&hctx.paths, ORIGIN))
        .unwrap()
        .unwrap();
    let other = Key::generate().unwrap();
    remote::store_new_key(&remote::host_key_path(&hctx.paths, "core-c"), &other).unwrap();
    let now = remote_now();
    let refused = |input: &[u8], expected: &str| {
        let remote_dir = hctx.paths.dir.join("remote");
        let before = walk(&remote_dir);
        let answer = host::serve(&hctx, None, input);
        assert_eq!(answer.exit, 3);
        assert_eq!(answer.reply["error"]["code"], expected);
        assert!(answer.reply.get("payload").is_none());
        assert_eq!(walk(&remote_dir), before);
    };
    let good = request(&key, ORIGIN, CORE_B, "hello", now, b"");
    let answer = host::serve(&hctx, None, &good);
    assert_eq!(answer.exit, 0);
    assert!(answer.reply["payload"].is_string());
    refused(&request(&other, ORIGIN, CORE_B, "hello", now, b""), "remote_unauthenticated");
    refused(&request(&key, ORIGIN, "core-x", "hello", now, b""), "remote_wrong_destination");
    refused(
        &request(&key, ORIGIN, CORE_B, "hello", now - 400_000, b""),
        "remote_unauthenticated",
    );
    refused(&request(&key, "core-z", CORE_B, "hello", now, b""), "remote_unauthenticated");
    let mut forged = request(&key, ORIGIN, CORE_B, "prepare", now, b"one brief");
    forged.truncate(forged.len() - 9);
    forged.extend_from_slice(b"two brief");
    refused(&forged, "remote_unauthenticated");
    refused(b"not a request", "remote_unauthenticated");
    // The same request again is a replay.
    let answer = host::serve(&hctx, None, &good);
    assert_eq!(answer.reply["error"]["code"], "remote_unauthenticated");
    // A terminal never reaches the gate.
    assert_eq!(
        host::serve(&hctx, Some("t3"), &good).reply["error"]["code"],
        "remote_from_terminal"
    );
    // Another origin's valid key opens only that origin's namespace.
    let theirs = request(&other, "core-c", CORE_B, "verify", now, b"");
    let answer = host::serve(&hctx, None, &theirs);
    assert_eq!(answer.exit, 0);
}
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name();
            if name.to_string_lossy().starts_with("nonces") {
                continue;
            }
            out.push(e.path());
            out.extend(walk(&e.path()));
        }
    }
    out.sort();
    out
}

/// Fault 12: when the machine's name answers for another core, the request
/// addressed to the pinned core never leaves; the brief is never sent.
#[test]
fn a_retargeted_alias_receives_nothing() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    // `hc machine ls` still shows the old id; Herdr refuses the core on connect.
    env.w().core_b = "core-imposter".into();
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable", "{err:#}");
    let w = env.w();
    assert!(w.execs.is_empty(), "{:?}", w.execs);
    assert!(w.host_calls.is_empty());
    drop(w);
    // Enrolment's signed hello left only the nonce log; no task records.
    let remote_dir = CoordPaths::new(env.b.path()).dir.join("remote");
    assert_eq!(walk(&remote_dir), [remote_dir.join(ORIGIN)]);
    assert!(env.journal(&ctx).iter().all(|k| k != "task.placed"));
}

/// Rung 2 reuses the workstream's remote Space only on the core, app Space
/// and folder it was adopted with; anything else is refused before any host
/// call and changes nothing.
#[test]
fn rung_two_needs_the_adopted_space_on_its_core() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, _) = env.started(&ctx);
    let rung_two = || {
        let mut a = env.args(&ws, "coord-default");
        a.rung = 2;
        a.space = None;
        a.rejected = vec!["1=no session".into()];
        a
    };
    let refused = || {
        env.w().execs.clear();
        let before = env.journal(&ctx);
        let err = place::task_start(&ctx, &person(), &rung_two()).unwrap_err();
        assert_eq!(code(&err), "remote_space_changed", "{err:#}");
        let execs = env.w().execs.clone();
        assert!(execs.is_empty(), "{execs:?}");
        assert_eq!(env.journal(&ctx), before);
        assert_eq!(env.runs(), 1);
    };
    // The app no longer shows the Space.
    let space = env.w().spaces.remove(0);
    refused();
    // It shows it with another folder.
    let mut moved = space.clone();
    moved.folder = env.b.path().join("work").to_string_lossy().into_owned();
    env.w().spaces.push(moved);
    refused();
    env.w().spaces[0] = space;
    // The alias is enrolled again, on another core that shows the same Space.
    let enrol = |core: &str| {
        remote::Machines::update(&ctx.paths, |machines| {
            machines.get_mut(MACHINE).unwrap().core_id = core.into();
        })
        .unwrap();
        let mut w = env.w();
        w.machine_id = core.into();
        w.core_b = core.into();
    };
    enrol("core-b2");
    refused();
    // Back on the adopted core, Space and folder: rung 2 places.
    enrol(CORE_B);
    let out = place::task_start(&ctx, &person(), &rung_two()).unwrap();
    assert_eq!(out["host"]["core_id"], CORE_B);
    assert_eq!(out["space"], format!("{MACHINE}/sp1"));
    assert_eq!(env.runs(), 2);
}

/// Fault 13: a lost launch reply is recovered without a second run.
#[test]
fn a_lost_launch_reply_never_launches_twice() {
    // No restart: recovery records the original agent.
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().lose_reply.push("launch".into());
    place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    env.later(130_000);
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    let task = TaskId::new(&ws, 1);
    let t = task_of(&ctx, &task);
    assert_eq!(t.state, TaskState::Running);
    assert_eq!(t.remote_binding.unwrap().incarnation.pid, std::process::id());
    assert_eq!(env.runs(), 1);

    // The host crashed before recording its launch: a named terminal alone is never bound.
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().lose_reply.push("launch".into());
    place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    let task = TaskId::new(&ws, 1);
    std::fs::remove_file(env.host_dir(&task).join("launch.json")).unwrap();
    env.later(130_000);
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    let t = task_of(&ctx, &task);
    assert!(t.remote_ambiguous.as_deref().unwrap().contains("launch_ambiguous"));
    assert_eq!(env.runs(), 1);
}

/// A lost launch reply, a question from the original agent, then a host
/// restart that revives it as another process before recovery: the original
/// is recorded, its question arrives once, and the replacement is never owned.
#[test]
fn a_lost_launch_reply_keeps_the_originals_question_when_it_was_replaced() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    env.w().lose_reply.push("launch".into());
    place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    env.report(question("red or blue?"));
    env.revive("t1");
    env.later(130_000);
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    env.later(60_000);
    env.watch(&ctx, &mut core);
    let t = task_of(&ctx, &task);
    assert_eq!(t.state, TaskState::Dormant);
    assert!(t.remote_ambiguous.is_none());
    assert!(t.terminal.is_none());
    assert_eq!(
        t.remote_binding.as_ref().unwrap().incarnation.pid,
        std::process::id()
    );
    let reports = kinds_of(&ctx, "task.reported");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].data["outcome"], "question");
    assert_eq!(
        t.blocked.as_ref().unwrap().outcome,
        super::kinds::Outcome::Question
    );
    let dormant = kinds_of(&ctx, "task.dormant");
    assert_eq!(dormant.len(), 1);
    assert_eq!(dormant[0].data["reason"], "replaced_after_restart");
    assert!(kinds_of(&ctx, "task.remote_rejected").is_empty());
    assert_eq!(env.runs(), 1);
    let err = place::task_send(&ctx, &person(), &task, "blue").unwrap_err();
    assert_eq!(code(&err), "remote_resume_unsupported");
    assert!(env.w().sends.is_empty());
    // Close drains through the host's final sequence; release never ends the replacement.
    let out = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    assert_eq!(out["remote_final_seq"], 1);
    assert_eq!(kinds_of(&ctx, "task.reported").len(), 1);
    assert_eq!(task_of(&ctx, &task).state, TaskState::Closed);
    assert!(env.w().host_calls.iter().all(|c| !c.starts_with("kill")));
}

/// Fault 14: only the pinned native program, as the terminal's own
/// foreground process, is ever bound.
#[test]
fn launch_binds_only_the_pinned_program_as_its_own_foreground() {
    // A slow foreground settles within the wait and binds.
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().fg_pending = 2;
    place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap();
    assert_eq!(kinds_of(&ctx, "task.started").len(), 1);

    // A foreground that never becomes the terminal's own process is never bound.
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().fg_foreign = true;
    let began = Instant::now();
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "launch_ambiguous", "{err:#}");
    assert!(began.elapsed() >= Duration::from_secs(1), "waited for it to settle");
    assert!(kinds_of(&ctx, "task.started").is_empty());
    // Started by this launch, so possibly the agent: never ended either.
    assert!(env.w().host_calls.iter().all(|c| !c.starts_with("kill")));

    // The process runs another executable than the pinned one.
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    env.w().pid = sleeper.id();
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "launch_ambiguous", "{err:#}");
    assert!(format!("{err:#}").contains("another executable"));
    assert!(kinds_of(&ctx, "task.started").is_empty());
    let _ = sleeper.kill();
    let _ = sleeper.wait();
}

/// A launch that fails after the host handed it to hc may have started the
/// agent: it is ambiguous on the origin, retained and never ended, and the
/// host never launches it again.
#[test]
fn a_launch_failing_after_dispatch_is_ambiguous_and_never_ended() {
    for fault in ["record", "bind"] {
        let env = Env::new();
        let ctx = env.origin();
        let ws = env.ws(&ctx);
        let task = TaskId::new(&ws, 1);
        let record = env.host_dir(&task).join("launch.json");
        match fault {
            "record" => {
                let blocked = record.clone();
                env.w().after_run = Some(Box::new(move || std::fs::create_dir(&blocked).unwrap()));
            }
            _ => env.w().fg_foreign = true,
        }
        let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
        assert_eq!(code(&err), "launch_ambiguous", "{fault}: {err:#}");
        let t = task_of(&ctx, &task);
        assert_eq!(t.state, TaskState::Placed, "{fault}");
        assert!(t.remote_ambiguous.is_some());
        assert!(t.remote_binding.is_none());
        assert!(kinds_of(&ctx, "task.closed").is_empty());
        assert!(ctx.journal().unwrap().read_state().unwrap().intents.is_empty());
        // The watcher sends nothing and ends nothing.
        let mut core = Core::new("development".into(), 0);
        env.later(130_000);
        env.watch(&ctx, &mut core);
        assert!(env.w().sends.is_empty());
        assert!(env.w().host_calls.iter().all(|c| !c.starts_with("kill") && !c.starts_with("rm")));
        assert_eq!(env.w().terms["t1"].state, "live");
        // Asked again once the fault is gone, the host still cannot say.
        env.w().after_run = None;
        env.w().fg_foreign = false;
        if fault == "record" {
            std::fs::remove_dir(&record).unwrap();
        }
        let again = env
            .pinned(&ctx)
            .call("launch", &remote::task_arg(task.as_str()), None)
            .unwrap_err();
        assert_eq!(remote::refusal(&again), Some("launch_ambiguous"), "{fault}");
        assert_eq!(env.runs(), 1);
    }
}

/// Fault 15: a result under protected paths is refused like an attachment,
/// the outbox budget counts results and metadata, and staged copies read
/// through Kit's artifacts.
#[test]
fn results_are_barred_like_attachments_budgeted_and_staged_copies_read() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let hctx = env.host();
    let key = hctx.paths.dir.join("origin-keys").join(format!("{ORIGIN}.key"));
    for protected in [key, hctx.paths.journal.join("x")] {
        let err = env
            .file(Filing::Report {
                outcome: cli::ReportKind::Done,
                summary: "done",
                result: Some(&protected),
                attach: &[],
                attach_ref: &[],
            })
            .unwrap_err();
        assert_eq!(code(&err), "unsafe_attachment_path", "{err:#}");
        let err = env
            .file(Filing::Report {
                outcome: cli::ReportKind::Done,
                summary: "done",
                result: None,
                attach: std::slice::from_ref(&protected),
                attach_ref: &[],
            })
            .unwrap_err();
        assert_eq!(code(&err), "unsafe_attachment_path", "{err:#}");
    }
    // A staged attachment reads and previews through Kit like a local one.
    let notes = env.repo.join("notes.txt");
    std::fs::write(&notes, "remote notes").unwrap();
    env.report(Filing::Report {
        outcome: cli::ReportKind::Progress,
        summary: "evidence",
        result: None,
        attach: &[notes],
        attach_ref: &[PathBuf::from("/path/to/remote/report.html")],
    });
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    let t = task_of(&ctx, &task);
    let staged = &t.attachments[0];
    assert_eq!(staged.machine.as_deref(), Some(MACHINE));
    let read = super::artifacts::read_text(&ctx, &staged.id, 1024).unwrap();
    assert!(read.to_string().contains("remote notes"), "{read}");
    let listed = super::artifacts::list(&ctx, None, Some(task.as_str())).unwrap();
    let items = listed["items"].as_array().or(listed["attachments"].as_array()).unwrap();
    let reference = items.iter().find(|i| i["mode"] == "ref").unwrap();
    assert_eq!(reference["availability"], "remote");
    assert!(reference["resolved_path"].is_null());
    let err = super::artifacts::read_text(&ctx, reference["id"].as_str().unwrap(), 1024).unwrap_err();
    assert_eq!(code(&err), "artifact_remote");
    // The budget counts what is already there, metadata included.
    let filler = env.host_dir(&task).join("outbox").join(".filler");
    std::fs::create_dir_all(&filler).unwrap();
    let ballast = std::fs::File::create(filler.join("x")).unwrap();
    ballast.set_len(50 * 1024 * 1024 - 16 * 1024).unwrap();
    // The ballast is not swept: it lives in a non-staging dot directory.
    let result = env.repo.join("result.md");
    std::fs::write(&result, "small").unwrap();
    let err = env
        .file(Filing::Report {
            outcome: cli::ReportKind::Done,
            summary: "done",
            result: Some(&result),
            attach: &[],
            attach_ref: &[],
        })
        .unwrap_err();
    assert_eq!(code(&err), "outbox_full", "{err:#}");
}

/// The result file the first message designates is the one file inside the
/// host's state a delegate may file; everything else there stays barred.
#[test]
fn the_designated_result_file_is_filed_and_ingested() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    // The path exactly as the footer of the delegate's first message gives it.
    let brief = std::fs::read_to_string(env.host_dir(&task).join("brief.md")).unwrap();
    let footer = brief.rsplit("--result ").next().unwrap();
    let designated = PathBuf::from(footer.split_whitespace().next().unwrap());
    assert_eq!(designated, env.host_dir(&task).join("result.md"));
    std::fs::write(&designated, "the full answer").unwrap();
    env.report(Filing::Report {
        outcome: cli::ReportKind::Question,
        summary: "red or blue?",
        result: Some(&designated),
        attach: &[],
        attach_ref: &[],
    });
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    assert_eq!(
        std::fs::read_to_string(ctx.paths.result(&task)).unwrap(),
        "the full answer"
    );
    // Another task's designated file, a link to this one, and a key are barred.
    let other = env.host_dir(&TaskId::new(&task.ws(), 9)).join("result.md");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, "not yours").unwrap();
    let link = env.repo.join("result-link.md");
    std::os::unix::fs::symlink(&designated, &link).unwrap();
    let key = env.host().paths.dir.join("origin-keys").join(format!("{ORIGIN}.key"));
    for barred in [other, link, key] {
        let err = env
            .file(Filing::Report {
                outcome: cli::ReportKind::Done,
                summary: "done",
                result: Some(&barred),
                attach: &[],
                attach_ref: &[],
            })
            .unwrap_err();
        assert_eq!(code(&err), "unsafe_attachment_path", "{}: {err:#}", barred.display());
    }
}

/// What passes the result and attachment checks is exactly what is copied:
/// a path replaced after its checks, by another file or by a link to a key,
/// still yields the checked original, and the replaced path is refused.
#[test]
fn a_file_replaced_after_its_checks_is_copied_as_checked() {
    use sha2::{Digest, Sha256};
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let hctx = env.host();
    let task_dir = env.host_dir(&task);
    let designated = task_dir.join("result.md");
    let notes = env.repo.join("notes.txt");
    let key = remote::host_key_path(&hctx.paths, ORIGIN);
    let original = b"the checked original";
    let digest: String = Sha256::digest(original)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let out = tempfile::tempdir().unwrap();
    let mut n = 0;
    for path in [&designated, &notes] {
        for to_link in [false, true] {
            std::fs::write(path, original).unwrap();
            let mut file = if path == &designated {
                let (file, bytes) = host::designated_result(&hctx.paths, &task_dir, path)
                    .unwrap()
                    .unwrap();
                assert_eq!(bytes, original.len() as u64);
                file
            } else {
                super::artifacts::validate_local_regular_file(path, &hctx.paths)
                    .unwrap()
                    .file
            };
            if to_link {
                std::fs::remove_file(path).unwrap();
                std::os::unix::fs::symlink(&key, path).unwrap();
            } else {
                let other = env.repo.join("replacement");
                std::fs::write(&other, "the replacement, longer than the original").unwrap();
                std::fs::rename(&other, path).unwrap();
            }
            n += 1;
            let target = out.path().join(format!("copy{n}"));
            let (size, sha256) = super::artifacts::copy_capped(&mut file, &target, 1 << 20)
                .unwrap()
                .unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), original);
            assert_eq!(
                (size, sha256.as_str()),
                (original.len() as u64, digest.as_str())
            );
            if to_link {
                let err = env
                    .file(Filing::Report {
                        outcome: cli::ReportKind::Done,
                        summary: "done",
                        result: Some(path),
                        attach: &[],
                        attach_ref: &[],
                    })
                    .unwrap_err();
                assert_eq!(code(&err), "unsafe_attachment_path", "{err:#}");
                std::fs::remove_file(path).unwrap();
            }
        }
    }
    assert_eq!(env.outbox_len(&task), 0);
}

/// The designated name cannot alias another file through a hard link, and
/// a FIFO there is refused at once instead of blocking the report.
#[test]
fn a_hard_linked_or_fifo_designated_result_is_refused() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let designated = env.host_dir(&task).join("result.md");
    let key = remote::host_key_path(&env.host().paths, ORIGIN);
    let report = || {
        env.file(Filing::Report {
            outcome: cli::ReportKind::Done,
            summary: "done",
            result: Some(&designated),
            attach: &[],
            attach_ref: &[],
        })
        .unwrap_err()
    };
    std::fs::hard_link(&key, &designated).unwrap();
    let err = report();
    assert_eq!(code(&err), "unsafe_attachment_path", "{err:#}");
    assert_eq!(env.outbox_len(&task), 0);
    std::fs::remove_file(&designated).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &designated,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    let started = Instant::now();
    let err = report();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(code(&err), "unsafe_attachment_path", "{err:#}");
    assert_eq!(env.outbox_len(&task), 0);
}

/// Reachability before every mutation: an unreachable or retargeted host
/// receives no send, seal, close, release kill or forget, and enrolment
/// installs no key.
#[test]
fn every_mutation_needs_the_pinned_host_connected() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(done("finished"));
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    for (state, id, expected) in [
        ("unreachable", CORE_B, "remote_unreachable"),
        ("connected", "core-x", "remote_identity_mismatch"),
    ] {
        {
            let mut w = env.w();
            w.machine_state = state.into();
            w.machine_id = id.into();
            w.execs.clear();
        }
        let err = place::task_send(&ctx, &person(), &task, "more").unwrap_err();
        assert_eq!(code(&err), expected);
        let err = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap_err();
        assert_eq!(code(&err), expected);
        let j = ctx.journal().unwrap();
        let checks = release::release_task_tab(&ctx, &j, &person().actor(), &task).unwrap();
        assert!(checks.iter().any(|c| c.name == "remote_pane_unfenced" && !c.ok));
        let w = env.w();
        assert!(w.execs.is_empty(), "{:?}", w.execs);
        assert!(w.sends.is_empty());
        assert!(w.host_calls.iter().all(|c| !c.starts_with("kill")));
    }
    // Enrolment installs no key unless the machine is connected.
    let other = Env::unpaired();
    let file = other.keygen("pair.key");
    host::pair(&other.host(), ORIGIN, &file).unwrap();
    other.w().machine_state = "unreachable".into();
    let err = other.enroll(&other.origin(), &file).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable");
    assert!(!remote::origin_key_path(&other.origin().paths, MACHINE).exists());
    assert!(other.w().execs.is_empty());
}

#[test]
fn drain_rejects_another_incarnation_and_keeps_reports_whose_transfer_fails() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let host = env.pinned(&ctx);
    // Every blob fails its digest: the question still arrives.
    let result = env.repo.join("result.md");
    std::fs::write(&result, "Long result").unwrap();
    let shot = env.repo.join("shot.png");
    std::fs::write(&shot, b"png").unwrap();
    env.report(Filing::Report {
        outcome: cli::ReportKind::Question,
        summary: "which API?",
        result: Some(&result),
        attach: &[shot],
        attach_ref: &[],
    });
    env.w().tamper = Some(Box::new(|verb, v| {
        if verb == "blob" {
            v["sha256"] = json!("0".repeat(64));
        }
    }));
    ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
    let reports = kinds_of(&ctx, "task.reported");
    assert_eq!(reports.len(), 1);
    assert!(reports[0].data["result"].is_null());
    let t = task_of(&ctx, &task);
    assert!(t.attachments[0].reason.as_deref().unwrap().starts_with("transfer_failed: "));
    // An entry from another process is rejected for good and acknowledged.
    env.report(done("forged"));
    env.w().tamper = Some(Box::new(|verb, v| {
        if verb == "drain" {
            for e in v["entries"].as_array_mut().unwrap() {
                e["incarnation"]["starttime"] = json!(1);
            }
        }
    }));
    ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
    assert_eq!(kinds_of(&ctx, "task.reported").len(), 1);
    assert_eq!(kinds_of(&ctx, "task.remote_rejected").len(), 1);
    assert_eq!(env.outbox_len(&task), 0);
    // A truncated reply is a failure and never parsed.
    env.w().tamper = None;
    env.report(done("later"));
    env.w().truncate = Some("drain".into());
    assert!(ingest::drain(&host, &ctx.paths, &task, &|| NOW).is_err());
    assert_eq!(env.outbox_len(&task), 1);
}

/// A blob the host no longer has is a permanent loss for that blob only:
/// the report is kept with a finding and acknowledged, later reports still
/// arrive and close finishes. A transport failure records nothing.
#[test]
fn a_report_whose_blob_is_gone_is_kept_and_later_reports_still_arrive() {
    for (gone, finding) in [
        ("result", "remote_result_rejected"),
        ("a1", "remote_attachment_rejected"),
    ] {
        let env = Env::new();
        let ctx = env.origin();
        let (_, task) = env.started(&ctx);
        let host = env.pinned(&ctx);
        let result = env.repo.join("result.md");
        std::fs::write(&result, "Long result").unwrap();
        let shot = env.repo.join("shot.png");
        std::fs::write(&shot, b"png").unwrap();
        env.report(Filing::Report {
            outcome: cli::ReportKind::Question,
            summary: "which API?",
            result: Some(&result),
            attach: &[shot],
            attach_ref: &[],
        });
        env.report(question("red or blue?"));
        std::fs::remove_file(env.host_dir(&task).join("outbox/1").join(gone)).unwrap();
        env.w().fail_once.push("blob".into());
        assert!(ingest::drain(&host, &ctx.paths, &task, &|| NOW).is_err());
        assert!(kinds_of(&ctx, "task.reported").is_empty(), "{gone}");
        assert!(kinds_of(&ctx, "reconcile.finding").is_empty(), "{gone}");
        assert_eq!(env.outbox_len(&task), 2);
        ingest::drain(&host, &ctx.paths, &task, &|| NOW).unwrap();
        let reports = kinds_of(&ctx, "task.reported");
        let summaries: Vec<_> = reports.iter().map(|r| r.data["summary"].clone()).collect();
        assert_eq!(summaries, ["which API?", "red or blue?"], "{gone}");
        assert_eq!(reports[0].data["result"].is_null(), gone == "result");
        let findings: Vec<_> = kinds_of(&ctx, "reconcile.finding")
            .into_iter()
            .map(|e| (e.data["code"].clone(), e.data["summary"].clone()))
            .collect();
        assert_eq!(findings.len(), 1, "{gone}: {findings:?}");
        assert_eq!(findings[0].0, finding);
        assert!(findings[0].1.as_str().unwrap().contains("is missing"), "{findings:?}");
        let t = task_of(&ctx, &task);
        assert_eq!(t.remote_seq, 2);
        let staged = t.attachments[0].mode == AttachmentMode::Staged;
        assert_eq!(staged, gone == "result");
        if !staged {
            assert!(t.attachments[0].reason.as_deref().unwrap().starts_with("transfer_failed: "));
        }
        assert_eq!(env.outbox_len(&task), 0);
        let out = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
        assert_eq!(out["remote_final_seq"], 2);
    }
}

#[test]
fn drain_fetches_large_attachments_in_checked_chunks() {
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
    env.report(Filing::Report {
        outcome: cli::ReportKind::Progress,
        summary: "evidence",
        result: None,
        attach: &[big, huge],
        attach_ref: &[],
    });
    env.w().execs.clear();
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    assert_eq!(env.w().execs.iter().filter(|v| *v == "blob").count(), 2);
    let atts = task_of(&ctx, &task).attachments;
    assert_eq!(atts[0].mode, AttachmentMode::Staged);
    let stored = ctx.paths.artifacts.join(atts[0].stored_path.as_ref().unwrap());
    assert_eq!(std::fs::read(stored).unwrap(), bytes);
    assert_eq!(atts[1].mode, AttachmentMode::Ref);
    assert_eq!(atts[1].reason.as_deref(), Some("exceeds_stage_limit"));
}

/// Finding 1: no request through `remote serve` installs a key. A listed
/// origin with an empty key slot stays unpaired whatever it sends, the old
/// bootstrap request included.
#[test]
fn no_key_is_installed_through_remote_serve() {
    let env = Env::unpaired();
    let hctx = env.host();
    let claimed = Key::generate().unwrap();
    let now = remote_now();
    for verb in ["accept-origin", "pair", "hello", "unpair"] {
        let input = request(&claimed, ORIGIN, CORE_B, verb, now, claimed.bytes());
        let answer = host::serve(&hctx, None, &input);
        assert_eq!(answer.exit, 3, "{verb}");
        assert_eq!(answer.reply["error"]["code"], "remote_unauthenticated");
    }
    assert!(!hctx.paths.dir.join("origin-keys").exists());
    // The person pairs on the host; a request signed with the claimed key
    // still fails, one with the paired key passes.
    let file = env.keygen("pair.key");
    host::pair(&hctx, ORIGIN, &file).unwrap();
    let answer = host::serve(&hctx, None, &request(&claimed, ORIGIN, CORE_B, "hello", now, b""));
    assert_eq!(answer.reply["error"]["code"], "remote_unauthenticated");
    let paired = remote::read_pairing_file(&file).unwrap();
    let answer = host::serve(&hctx, None, &request(&paired, ORIGIN, CORE_B, "hello", now, b""));
    assert_eq!(answer.exit, 0);
}

/// Finding 1: enrolment proves the pairing with a signed `hello` before it
/// writes anything; a host paired with no key or another key leaves no key
/// or configuration on either side, and the error says how to pair.
#[test]
fn enrolment_needs_the_same_key_paired_on_the_host() {
    let env = Env::unpaired();
    let (ctx, hctx) = (env.origin(), env.host());
    let file = env.keygen("pair.key");
    let secret = remote::hex(&std::fs::read(&file).unwrap());
    let unenrolled = || {
        assert!(!remote::origin_key_path(&ctx.paths, MACHINE).exists());
        assert!(!remote::Machines::path(&ctx.paths).exists());
    };
    let err = env.enroll(&ctx, &file).unwrap_err();
    assert_eq!(code(&err), "remote_not_enrolled", "{err:#}");
    let message = format!("{err:#}");
    let pair = format!(
        "`/path/to/kit-coord --data-dir {} remote pair --origin {ORIGIN} --key-file {}`",
        env.b.path().display(),
        file.display()
    );
    assert!(message.contains(&pair), "{message}");
    assert!(!message.contains(&secret));
    unenrolled();
    assert!(!remote::host_key_path(&hctx.paths, ORIGIN).exists());
    // The host holds another key: the signed hello fails cleanly.
    let other = env.keygen("other.key");
    host::pair(&hctx, ORIGIN, &other).unwrap();
    let err = env.enroll(&ctx, &file).unwrap_err();
    assert_eq!(code(&err), "remote_not_enrolled", "{err:#}");
    unenrolled();
    // The same file on both sides pairs them, and placement works.
    let enrolled = env.enroll(&ctx, &other).unwrap();
    let key = remote::read_pairing_file(&other).unwrap();
    assert_eq!(enrolled["fingerprint"], key.fingerprint());
    assert_eq!(
        remote::load_key(&remote::origin_key_path(&ctx.paths, MACHINE))
            .unwrap()
            .unwrap()
            .bytes(),
        key.bytes()
    );
    env.started(&ctx);
    assert_eq!(env.runs(), 1);
}

/// Finding 1: `remote pair` installs a key only for a listed origin with an
/// empty slot, from a private regular file; `machines keygen` never
/// replaces a path or follows a link.
#[test]
fn remote_pair_refuses_unlisted_origins_existing_keys_and_insecure_files() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let hctx = env.host();
    let file = env.keygen("next.key");
    let err = host::pair(&hctx, "core-z", &file).unwrap_err();
    assert_eq!(code(&err), "remote_not_enrolled");
    assert!(!remote::host_key_path(&hctx.paths, "core-z").exists());
    let slot = remote::host_key_path(&hctx.paths, ORIGIN);
    let before = std::fs::read(&slot).unwrap();
    assert_eq!(code(&host::pair(&hctx, ORIGIN, &file).unwrap_err()), "remote_key_exists");
    assert_eq!(std::fs::read(&slot).unwrap(), before);
    // core-c is listed and unpaired.
    let link = env.a.path().join("link.key");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert_eq!(code(&host::pair(&hctx, "core-c", &link).unwrap_err()), "remote_key_insecure");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(code(&host::pair(&hctx, "core-c", &file).unwrap_err()), "remote_key_insecure");
    assert!(!remote::host_key_path(&hctx.paths, "core-c").exists());
    assert_eq!(code(&remote::keygen(&file).unwrap_err()), "remote_key_exists");
    let dangling = env.a.path().join("dangling.key");
    std::os::unix::fs::symlink(env.a.path().join("nowhere"), &dangling).unwrap();
    assert_eq!(code(&remote::keygen(&dangling).unwrap_err()), "remote_key_exists");
    assert!(!env.a.path().join("nowhere").exists());
}

/// Unenrolment is a signed request: the host forgets the origin's key once
/// it holds no task records, then the origin forgets the machine and its key,
/// and the same pairing file can pair them again.
#[test]
fn unenrolment_removes_both_keys_over_the_signed_channel() {
    let busy = Env::new();
    let ctx = busy.origin();
    busy.started(&ctx);
    let err = remote::unenroll(&ctx, &person().actor(), MACHINE, false).unwrap_err();
    assert_eq!(code(&err), "remote_tasks_remain", "{err:#}");
    assert!(remote::host_key_path(&busy.host().paths, ORIGIN).exists());
    assert!(remote::origin_key_path(&ctx.paths, MACHINE).exists());

    let env = Env::new();
    let (ctx, hctx) = (env.origin(), env.host());
    remote::unenroll(&ctx, &person().actor(), MACHINE, false).unwrap();
    assert_eq!(env.w().execs, ["unpair"]);
    assert!(!remote::host_key_path(&hctx.paths, ORIGIN).exists());
    assert!(!remote::origin_key_path(&ctx.paths, MACHINE).exists());
    assert!(remote::Machines::load(&ctx.paths).unwrap().machines.is_empty());
    let file = env.a.path().join("pair.key");
    host::pair(&hctx, ORIGIN, &file).unwrap();
    env.enroll(&ctx, &file).unwrap();
}

/// t9 finding 1: an unenrolment waits for a start that already passed its
/// `hello`, then sees the task it reserved: nothing is revoked under it.
#[test]
fn unenroll_waits_for_a_start_that_passed_hello() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "hello",
        served: true,
        gate: gate.clone(),
    });
    let args = env.args(&ws, "coord-default");
    let (started, unenrolled) = std::thread::scope(|scope| {
        let starter = scope.spawn(|| place::task_start(&env.origin(), &person(), &args));
        wait_until("the hello", || env.w().execs.iter().any(|v| v == "hello"));
        let unenroll =
            scope.spawn(|| remote::unenroll(&env.origin(), &person().actor(), MACHINE, false));
        std::thread::sleep(Duration::from_millis(300));
        release(&gate);
        (starter.join().unwrap(), unenroll.join().unwrap())
    });
    started.unwrap();
    let err = unenrolled.unwrap_err();
    assert_eq!(code(&err), "remote_tasks_remain", "{err:#}");
    assert!(env.w().execs.iter().all(|v| v != "unpair"));
    assert_eq!(task_of(&ctx, &task).state, TaskState::Running);
    assert!(remote::host_key_path(&env.host().paths, ORIGIN).exists());
    assert!(remote::origin_key_path(&ctx.paths, MACHINE).exists());
    assert!(remote::Machines::load(&ctx.paths).unwrap().machines.contains_key(MACHINE));
    place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    assert_eq!(task_of(&ctx, &task).state, TaskState::Closed);
}

/// t9 finding 1: the host's `unpair` and an authenticated `prepare` never
/// interleave: either the unpair waits for the request and then sees what it
/// recorded, or it wins and the request finds its key gone. Never is the key
/// removed and the task's records written after it.
#[test]
fn an_unpair_waits_for_an_authenticated_mutation() {
    use fs2::FileExt;
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    let dir = CoordPaths::new(env.b.path()).dir;
    // The start's `prepare` waits for this inside `serve`, after authentication.
    let task_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("remote").join(ORIGIN).join(format!("{}.lock", task.as_str())))
        .unwrap();
    FileExt::lock_exclusive(&task_lock).unwrap();
    let args = env.args(&ws, "coord-default");
    let (started, unpaired) = std::thread::scope(|scope| {
        let starter = scope.spawn(|| place::task_start(&env.origin(), &person(), &args));
        wait_until("the prepare", || env.w().execs.iter().any(|v| v == "prepare"));
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(task_lock);
        });
        let unpaired = host::unpair(&env.host(), ORIGIN);
        (starter.join().unwrap(), unpaired)
    });
    let slot = remote::host_key_path(&env.host().paths, ORIGIN);
    match unpaired {
        Err(err) => {
            assert_eq!(code(&err), "remote_tasks_remain", "{err:#}");
            assert!(slot.exists());
            started.unwrap();
            assert_eq!(task_of(&ctx, &task).state, TaskState::Running);
        }
        Ok(_) => {
            assert!(!slot.exists());
            assert!(started.is_err());
            assert!(!env.host_dir(&task).join("prepared.json").exists());
        }
    }
}

/// t11 finding 1: a signed `unpair` acts only on the pairing it was
/// authenticated with. A key the person removed and installed anew while the
/// request waited stays, and the origin keeps the machine. A key file an
/// interrupted write left damaged stays removable by the person.
#[test]
fn a_signed_unpair_never_removes_a_newer_pairing() {
    let env = Env::new();
    let (ctx, hctx) = (env.origin(), env.host());
    let slot = remote::host_key_path(&hctx.paths, ORIGIN);
    let nonces = hctx.paths.dir.join("remote").join(ORIGIN).join("nonces.json");
    let seen = || {
        std::fs::read(&nonces).map_or(0, |bytes| {
            serde_json::from_slice::<BTreeMap<String, u64>>(&bytes).unwrap().len()
        })
    };
    let before = seen();
    let newer = Key::generate().unwrap();
    let unenrolled = std::thread::scope(|scope| {
        // The person's concurrent action on host B holds its pairing.
        let action = hctx.paths.pairing_lock(ORIGIN, true).unwrap();
        let unenroll =
            scope.spawn(|| remote::unenroll(&env.origin(), &person().actor(), MACHINE, false));
        wait_until("the authenticated unpair", || seen() > before);
        remote::remove_key(&slot).unwrap();
        remote::store_new_key(&slot, &newer).unwrap();
        drop(action);
        unenroll.join().unwrap()
    });
    let err = unenrolled.unwrap_err();
    assert_eq!(code(&err), "remote_unauthenticated", "{err:#}");
    assert_eq!(remote::load_key(&slot).unwrap().unwrap().fingerprint(), newer.fingerprint());
    assert!(remote::Machines::load(&ctx.paths).unwrap().machines.contains_key(MACHINE));
    assert!(remote::origin_key_path(&ctx.paths, MACHINE).exists());
    // A key file truncated by an interrupted write is still removed.
    std::fs::OpenOptions::new().write(true).open(&slot).unwrap().set_len(5).unwrap();
    host::unpair(&hctx, ORIGIN).unwrap();
    assert!(!slot.exists());
    assert_eq!(code(&host::unpair(&hctx, ORIGIN).unwrap_err()), "remote_not_enrolled");
}

/// t11 finding 2: enrolments and unenrolments of different machines never
/// undo each other's change to the origin's machine map.
#[test]
fn enrolment_and_unenrolment_of_two_machines_keep_each_other() {
    let env = Env::new();
    let ctx = env.origin();
    env.w().aliases.push("host-c".into());
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "unpair",
        served: false,
        gate: gate.clone(),
    });
    let file = env.a.path().join("pair.key");
    let unenrolled = std::thread::scope(|scope| {
        let unenroll =
            scope.spawn(|| remote::unenroll(&env.origin(), &person().actor(), MACHINE, false));
        wait_until("the unpair", || env.w().execs.iter().any(|v| v == "unpair"));
        let host_cli = Path::new("/path/to/kit-coord");
        remote::enroll(&ctx, "host-c", host_cli, env.b.path(), &file).unwrap();
        release(&gate);
        unenroll.join().unwrap()
    });
    unenrolled.unwrap();
    let machines = remote::Machines::load(&ctx.paths).unwrap().machines;
    assert_eq!(machines.keys().collect::<Vec<_>>(), ["host-c"]);
    assert_eq!(machines["host-c"].core_id, CORE_B);
    assert!(remote::origin_key_path(&ctx.paths, "host-c").exists());
    assert!(!remote::origin_key_path(&ctx.paths, MACHINE).exists());
}

/// t11 finding 5: whatever durable prefix of a connected unenrolment a crash
/// left, the retry it names finishes the job, and the machine pairs again.
#[test]
fn an_interrupted_unenrolment_is_completed_by_a_retry_from_every_durable_prefix() {
    use std::os::unix::fs::OpenOptionsExt;
    let actor = person().actor();
    for prefix in [
        "host unpaired",
        "journal appended",
        "origin key removed",
        "alias missing",
        "alias missing, key damaged",
    ] {
        let env = Env::new();
        let (ctx, hctx) = (env.origin(), env.host());
        let (_, task) = env.started(&ctx);
        place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
        env.finish("t1");
        let mut core = Core::new("development".into(), 0);
        env.watch(&ctx, &mut core);
        assert!(env.tombstone_only(&task));
        let map = remote::Machines::path(&ctx.paths);
        let key = remote::origin_key_path(&ctx.paths, MACHINE);
        let (map_before, key_before) = (std::fs::read(&map).unwrap(), std::fs::read(&key).unwrap());
        let journal_before = journal_files(&ctx);
        remote::unenroll(&ctx, &actor, MACHINE, false).unwrap();
        let restore_key = |bytes: &[u8]| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&key)
                .unwrap();
            std::io::Write::write_all(&mut file, bytes).unwrap();
        };
        let restore_map = || std::fs::write(&map, &map_before).unwrap();
        match prefix {
            "host unpaired" => {
                for path in journal_files(&ctx).into_keys() {
                    std::fs::remove_file(path).unwrap();
                }
                for (path, bytes) in &journal_before {
                    std::fs::write(path, bytes).unwrap();
                }
                let _ = std::fs::remove_file(&ctx.paths.state);
                restore_key(&key_before);
                restore_map();
            }
            "journal appended" => {
                restore_key(&key_before);
                restore_map();
            }
            "origin key removed" => restore_map(),
            "alias missing" => restore_key(&key_before),
            _ => restore_key(&key_before[..5]),
        }
        if let Err(err) = remote::unenroll(&ctx, &actor, MACHINE, false) {
            let message = format!("{err:#}");
            let local = format!("machines unenroll {MACHINE} --local-only");
            assert!(message.contains(&local), "{prefix}: {message}");
            remote::unenroll(&ctx, &actor, MACHINE, true)
                .unwrap_or_else(|e| panic!("{prefix}: {e:#}"));
        }
        let machines = remote::Machines::load(&ctx.paths).unwrap().machines;
        assert!(!machines.contains_key(MACHINE), "{prefix}");
        assert!(!key.exists(), "{prefix}");
        let fresh = env.keygen("fresh.key");
        if remote::host_key_path(&hctx.paths, ORIGIN).exists() {
            host::unpair(&hctx, ORIGIN).unwrap();
        }
        host::pair(&hctx, ORIGIN, &fresh).unwrap();
        env.enroll(&ctx, &fresh).unwrap_or_else(|e| panic!("{prefix}: {e:#}"));
    }
}

/// After a close that could not seal, nothing launches the task again, and
/// after a local-only unenrolment nothing recovers it.
fn nothing_launches_after(env: &Env, ctx: &Ctx, task: &TaskId, closed_at: usize) {
    assert_eq!(env.runs(), closed_at, "a launch after the close returned");
    let mut core = Core::new("development".into(), 0);
    for _ in 0..3 {
        env.later(130_000);
        env.watch(ctx, &mut core);
    }
    assert_eq!(env.runs(), closed_at, "a launch after the close returned");
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert!(state.intents.is_empty(), "{:?}", state.intents);
    assert_eq!(state.tasks[task].state, TaskState::Closed);
    let w = env.w();
    assert!(w.host_calls.iter().all(|c| !c.starts_with("kill") && !c.starts_with("rm")));
}

/// t11 finding 4: a close that cannot seal the host revokes the launch
/// authority of the task's machine: it waits for a start that was admitted
/// and is still in flight, and once it returned nothing launches the task,
/// also after a local-only unenrolment and the link coming back.
#[test]
fn an_unsealed_close_waits_for_an_admitted_start_and_nothing_launches_afterwards() {
    let actor = person().actor();
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "prepare",
        served: false,
        gate: gate.clone(),
    });
    let args = env.args(&ws, "coord-default");
    let (closed_at, started) = std::thread::scope(|scope| {
        let starter = scope.spawn(|| place::task_start(&env.origin(), &person(), &args));
        wait_until("the prepare", || env.w().execs.iter().any(|v| v == "prepare"));
        env.w().machine_state = "disconnected".into();
        let world = env.world.clone();
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            world.lock().unwrap().machine_state = "connected".into();
            release(&gate);
        });
        place::task_close(&ctx, &person(), &task, "not needed", None, true).unwrap();
        let closed_at = env.runs();
        remote::unenroll(&ctx, &actor, MACHINE, true).unwrap();
        (closed_at, starter.join().unwrap())
    });
    if closed_at > 0 {
        // The start launched while the close waited: it owns its agent.
        started.unwrap();
        let started = kinds_of(&ctx, "task.started").pop().unwrap();
        let closed = kinds_of(&ctx, "task.closed").pop().unwrap();
        assert!(started.seq < closed.seq);
        let state = ctx.journal().unwrap().read_state().unwrap();
        assert!(state.resources.iter().any(|r| {
            r.task.as_ref() == Some(&task) && r.r.r#type == ResType::Tab && r.owned
        }));
    }
    nothing_launches_after(&env, &ctx, &task, closed_at);

    // The start's process is gone with its intent left: the close does not wait.
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    env.w().fail_once.push("prepare".into());
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable", "{err:#}");
    env.w().machine_state = "disconnected".into();
    place::task_close(&ctx, &person(), &task, "not needed", None, true).unwrap();
    let closed_at = env.runs();
    remote::unenroll(&ctx, &actor, MACHINE, true).unwrap();
    env.w().machine_state = "connected".into();
    nothing_launches_after(&env, &ctx, &task, closed_at);
}

/// Finding 1: a close while the link is down cannot seal the host, so it is
/// refused while a start on the machine is in flight (`pairing_busy`) and
/// changes nothing; once that start ended, the close and the cleanup on
/// reconnect keep the seal as a tombstone: a stale launch is refused before
/// anything runs.
#[test]
fn a_stale_starter_after_close_and_cleanup_is_refused_before_dispatch() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "prepare",
        served: false,
        gate: gate.clone(),
    });
    let args = env.args(&ws, "coord-default");
    std::thread::scope(|scope| {
        let starter = scope.spawn(|| place::task_start(&env.origin(), &person(), &args));
        wait_until("the prepare", || env.w().execs.iter().any(|v| v == "prepare"));
        env.w().machine_state = "unreachable".into();
        let before = env.journal(&ctx);
        let err = place::task_close(&ctx, &person(), &task, "not needed", None, true).unwrap_err();
        assert_eq!(code(&err), "pairing_busy", "{err:#}");
        let message = format!("{err:#}");
        assert!(message.contains(&format!("a start on {MACHINE} is in flight")), "{message}");
        assert_eq!(env.journal(&ctx), before);
        // The prepare is served; the launch finds the link down.
        release(&gate);
        let err = starter.join().unwrap().unwrap_err();
        assert_eq!(code(&err), "remote_unreachable", "{err:#}");
    });
    place::task_close(&ctx, &person(), &task, "not needed", None, true).unwrap();
    env.w().machine_state = "connected".into();
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert!(env.tombstone_only(&task));
    let err = env
        .pinned(&ctx)
        .call("launch", &remote::task_arg(task.as_str()), None)
        .unwrap_err();
    assert_eq!(remote::refusal(&err), Some("task_sealed"));
    assert_eq!(env.runs(), 0);
    assert!(env.tombstone_only(&task));
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert!(state.intents.is_empty());
    assert_eq!(state.tasks[&task].state, TaskState::Closed);
}

/// A start whose `launch` request was lost on its way: the starter returns
/// after it handed the launch over, as one that was killed then. Its task
/// keeps the issued launch unresolved.
fn start_losing_launch(env: &Env, ctx: &Ctx) -> TaskId {
    let ws = env.ws(ctx);
    env.w().fail_once.push("launch".into());
    let err = place::task_start(ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable", "{err:#}");
    let task = TaskId::new(&ws, 1);
    assert!(task_of(ctx, &task).launch_unresolved);
    task
}
/// The killed starter's orphaned `hc exec` child, still delivering a signed
/// `launch` of the task.
fn orphan_launch(env: &Env, task: &TaskId) -> Result<Value> {
    env.pinned(&env.origin())
        .call("launch", &remote::task_arg(task.as_str()), None)
}
/// Host B's lock on the task, held by the test as a busy host: a request
/// authenticated meanwhile waits for it before it acts.
fn host_task_lock(env: &Env, task: &TaskId) -> std::fs::File {
    use fs2::FileExt;
    let dir = CoordPaths::new(env.b.path()).dir.join("remote").join(ORIGIN);
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{}.lock", task.as_str())))
        .unwrap();
    FileExt::lock_exclusive(&lock).unwrap();
    lock
}
/// How many request nonces host B remembers for this origin.
fn nonces_seen(env: &Env) -> usize {
    let nonces = CoordPaths::new(env.b.path()).dir.join("remote").join(ORIGIN).join("nonces.json");
    std::fs::read(&nonces).map_or(0, |bytes| {
        serde_json::from_slice::<BTreeMap<String, u64>>(&bytes).unwrap().len()
    })
}
/// The orphaned launch is accepted by host B (authenticated, waiting on the
/// task's lock, not dispatched), the link drops, the person closes the task
/// discarding what the host holds, `meanwhile` runs, and only then does the
/// host get to the launch: it runs the agent once. Returns its answer.
fn close_over_an_accepted_launch(
    env: &Env,
    ctx: &Ctx,
    task: &TaskId,
    meanwhile: impl FnOnce(),
) -> Result<Value> {
    let busy = host_task_lock(env, task);
    std::thread::scope(|scope| {
        let before = nonces_seen(env);
        let orphan = scope.spawn(|| orphan_launch(env, task));
        wait_until("the accepted launch", || nonces_seen(env) > before);
        env.w().machine_state = "disconnected".into();
        let out = place::task_close(ctx, &person(), task, "not needed", None, true).unwrap();
        assert_eq!(out["launch_unresolved"], true, "{out}");
        meanwhile();
        assert_eq!(env.runs(), 0);
        drop(busy);
        let answer = orphan.join().unwrap();
        assert_eq!(env.runs(), 1);
        answer
    })
}
/// The task's tabs: name, owned, released.
fn task_tabs(ctx: &Ctx, task: &TaskId) -> Vec<(String, bool, bool)> {
    let state = ctx.journal().unwrap().read_state().unwrap();
    state
        .resources
        .iter()
        .filter(|r| r.r.r#type == ResType::Tab && r.task.as_ref() == Some(task))
        .map(|r| (r.r.name.clone(), r.owned, r.released))
        .collect()
}
fn no_kill_or_rm(env: &Env) {
    let w = env.w();
    let calls = &w.host_calls;
    assert!(calls.iter().all(|c| !c.starts_with("kill") && !c.starts_with("rm")), "{calls:?}");
}

/// t13 blocker: a launch the interrupted starter had already handed over
/// keeps an owner. An offline discarding close cannot settle it, so it
/// reports the launch unresolved and local-only unenrolment is refused; once
/// the host is reachable its seal records the late agent as the task's tab,
/// retained until the person ends the pane, and only then does cleanup and
/// the unenrolment finish.
#[test]
fn an_accepted_launch_keeps_its_owner_through_offline_close_and_unenrolment() {
    let actor = person().actor();
    let env = Env::new();
    let ctx = env.origin();
    let task = start_losing_launch(&env, &ctx);
    let map = remote::Machines::path(&ctx.paths);
    let listed = std::fs::read(&map).unwrap();
    close_over_an_accepted_launch(&env, &ctx, &task, || {
        let err = remote::unenroll(&ctx, &actor, MACHINE, true).unwrap_err();
        assert_eq!(code(&err), "launch_unresolved", "{err:#}");
        assert_eq!(std::fs::read(&map).unwrap(), listed);
        assert!(remote::origin_key_path(&ctx.paths, MACHINE).exists());
        assert!(remote::host_key_path(&env.host().paths, ORIGIN).exists());
    })
    .unwrap();
    env.w().machine_state = "connected".into();
    env.later(130_000);
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    let tab = address("t1");
    let created = kinds_of(&ctx, "res.created");
    let created: Vec<_> = created.iter().filter(|e| e.data["name"] == json!(tab)).collect();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].task.as_ref(), Some(&task));
    let settled = kinds_of(&ctx, "task.launch_settled");
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].data["terminal"], json!(tab));
    let t = task_of(&ctx, &task);
    assert!(!t.launch_unresolved);
    assert!(t.remote_cleanup.is_some());
    assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, false)]);
    no_kill_or_rm(&env);
    assert_eq!(env.runs(), 1);
    // The person ends the pane.
    env.finish("t1");
    env.watch(&ctx, &mut core);
    assert!(env.tombstone_only(&task));
    assert_eq!(task_tabs(&ctx, &task), [(tab, true, true)]);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    remote::unenroll(&ctx, &actor, MACHINE, true).unwrap();
}

/// t13 blocker: a launch still with the transport when the link dropped
/// meets the host's seal: the reconnect seal settles that nothing ran, and
/// the late launch is refused.
#[test]
fn a_seal_on_reconnect_refuses_a_launch_still_in_transit() {
    let actor = person().actor();
    let env = Env::new();
    let ctx = env.origin();
    let task = start_losing_launch(&env, &ctx);
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "launch",
        served: false,
        gate: gate.clone(),
    });
    std::thread::scope(|scope| {
        let orphan = scope.spawn(|| orphan_launch(&env, &task));
        wait_until("the launch in transit", || env.w().execs.iter().any(|v| v == "launch"));
        env.w().machine_state = "disconnected".into();
        let out = place::task_close(&ctx, &person(), &task, "not needed", None, true).unwrap();
        assert_eq!(out["launch_unresolved"], true, "{out}");
        let err = remote::unenroll(&ctx, &actor, MACHINE, true).unwrap_err();
        assert_eq!(code(&err), "launch_unresolved", "{err:#}");
        env.w().machine_state = "connected".into();
        env.later(130_000);
        let mut core = Core::new("development".into(), 0);
        env.watch(&ctx, &mut core);
        let settled = kinds_of(&ctx, "task.launch_settled");
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].data["terminal"], Value::Null);
        let t = task_of(&ctx, &task);
        assert!(!t.launch_unresolved);
        assert!(t.remote_cleanup.is_none());
        assert!(env.tombstone_only(&task));
        release(&gate);
        let err = orphan.join().unwrap().unwrap_err();
        assert_eq!(remote::refusal(&err), Some("task_sealed"), "{err:#}");
    });
    assert_eq!(env.runs(), 0);
    remote::unenroll(&ctx, &actor, MACHINE, true).unwrap();
}

/// t13 blocker: whatever durable prefix of the settlement and of the
/// cleanup after it a crash left, the retry completes them. The two are
/// replayed one after the other: the host forgets only after the settlement
/// is durable, and a replay keeps the host as the whole pass left it.
#[test]
fn every_durable_prefix_of_a_launch_settlement_completes_it() {
    let env = Env::new();
    let ctx = env.origin();
    let task = start_losing_launch(&env, &ctx);
    close_over_an_accepted_launch(&env, &ctx, &task, || {}).unwrap();
    env.w().machine_state = "connected".into();
    let tab = address("t1");
    let journal_count = |kind: &str| {
        kinds_of(&ctx, kind)
            .iter()
            .filter(|e| kind != "res.created" || e.data["name"] == json!(tab))
            .count()
    };
    let common = |at: &str| {
        let state = ctx.journal().unwrap().read_state().unwrap();
        assert!(state.anomalies.is_empty(), "{at}: {:?}", state.anomalies);
        assert!(!state.tasks[&task].launch_unresolved, "{at}");
        assert_eq!(journal_count("res.created"), 1, "{at}");
        let settled = kinds_of(&ctx, "task.launch_settled");
        assert_eq!(settled.len(), 1, "{at}");
        assert_eq!(settled[0].data["terminal"], json!(tab), "{at}");
        no_kill_or_rm(&env);
        assert_eq!(env.runs(), 1, "{at}");
    };
    // The seal and the settlement; the agent still runs.
    let before = journal_files(&ctx);
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    let kinds = every_durable_prefix(&env, &ctx, &before, |at| {
        common(at);
        assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, false)], "{at}");
        assert!(task_of(&ctx, &task).remote_cleanup.is_some(), "{at}");
    });
    assert_eq!(kinds, ["res.created", "task.launch_settled"]);
    // The person ends the pane; the cleanup follows.
    env.finish("t1");
    let before = journal_files(&ctx);
    env.watch(&ctx, &mut core);
    let kinds = every_durable_prefix(&env, &ctx, &before, |at| {
        common(at);
        assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, true)], "{at}");
        assert!(task_of(&ctx, &task).remote_cleanup.is_none(), "{at}");
        assert!(env.tombstone_only(&task), "{at}");
    });
    assert!(kinds.iter().any(|k| k == "task.remote_cleanup"), "{kinds:?}");
}

/// The unaffected path: without a close, recovery and the still delivered
/// launch of the interrupted start meet on the host's task lock, and the
/// agent starts once, as the task's.
#[test]
fn recovery_and_an_orphaned_launch_start_the_agent_once() {
    let env = Env::new();
    let ctx = env.origin();
    let task = start_losing_launch(&env, &ctx);
    let busy = host_task_lock(&env, &task);
    std::thread::scope(|scope| {
        let before = nonces_seen(&env);
        let orphan = scope.spawn(|| orphan_launch(&env, &task));
        wait_until("the accepted launch", || nonces_seen(&env) > before);
        env.later(130_000);
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(busy);
        });
        let mut core = Core::new("development".into(), 0);
        env.watch(&ctx, &mut core);
        orphan.join().unwrap().unwrap();
    });
    assert_eq!(env.runs(), 1);
    assert_eq!(kinds_of(&ctx, "task.started").len(), 1);
    let t = task_of(&ctx, &task);
    assert_eq!(t.state, TaskState::Running);
    assert_eq!(t.remote_binding.unwrap().incarnation.terminal, "t1");
    assert!(!t.launch_unresolved);
    assert!(t.remote_ambiguous.is_none());
}

/// Finding 2: recovery reads what the host recorded before anything it
/// would admit now. A status request that never arrived proves nothing; a
/// recorded launch is the task's even after its role was disallowed, and
/// what the original agent filed arrives.
#[test]
fn recovery_records_a_proven_launch_whatever_the_host_admits_now() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    env.w().lose_reply.push("launch".into());
    place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    env.report(question("red or blue?"));
    env.allow_roles(&["claude-role"]);
    env.w().fail_once.push("status".into());
    env.later(130_000);
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    assert_eq!(task_of(&ctx, &task).state, TaskState::Placed);
    assert!(kinds_of(&ctx, "task.closed").is_empty());
    assert_eq!(ctx.journal().unwrap().read_state().unwrap().intents.len(), 1);
    for _ in 0..2 {
        env.later(60_000);
        env.watch(&ctx, &mut core);
    }
    let t = task_of(&ctx, &task);
    assert_ne!(t.state, TaskState::Closed);
    assert_eq!(t.remote_binding.unwrap().incarnation.pid, std::process::id());
    assert!(kinds_of(&ctx, "task.closed").is_empty());
    assert_eq!(kinds_of(&ctx, "task.reported").len(), 1);
    assert_eq!(t.blocked.unwrap().text, "red or blue?");
    assert_eq!(env.runs(), 1);
}

/// Finding 2: a refused start is closed only from a seal reply without a
/// launch. While the seal cannot be made the intent stays; recovery seals
/// and then closes the task as never launched.
#[test]
fn a_refused_start_closes_only_after_a_seal_without_a_launch() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    // A folder hello accepts and prepare refuses: it is not canonical.
    let link = env.repo.with_file_name("link");
    std::os::unix::fs::symlink(&env.repo, &link).unwrap();
    env.w().spaces[0].folder = link.to_string_lossy().into_owned();
    env.w().fail_once.push("seal".into());
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable", "{err:#}");
    assert_eq!(task_of(&ctx, &task).state, TaskState::Placed);
    assert_eq!(ctx.journal().unwrap().read_state().unwrap().intents.len(), 1);
    env.later(130_000);
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    let t = task_of(&ctx, &task);
    assert_eq!(t.state, TaskState::Closed);
    assert_eq!(t.outcome, Some(super::kinds::TaskOutcome::Abandoned));
    assert!(ctx.journal().unwrap().read_state().unwrap().intents.is_empty());
    assert!(env.host_dir(&task).join("sealed.json").is_file());
    // A starter refused with a reachable host closes once the seal answered.
    env.w().execs.clear();
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_cwd_not_allowed", "{err:#}");
    assert_eq!(env.w().execs, ["hello", "prepare", "seal"]);
    assert_eq!(task_of(&ctx, &TaskId::new(&ws, 2)).state, TaskState::Closed);
    assert_eq!(env.runs(), 0);
}

/// Finding 4: closing a remote task schedules its host cleanup by itself.
/// A task closed before anything was prepared, with no starter left, keeps
/// only its tombstone; a bound close whose release never ran is cleaned up.
#[test]
fn a_close_alone_schedules_host_cleanup() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    env.w().fail_once.push("prepare".into());
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable", "{err:#}");
    place::task_close(&ctx, &person(), &task, "not needed", None, false).unwrap();
    assert!(task_of(&ctx, &task).remote_cleanup.is_some());
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert!(env.tombstone_only(&task));
    // The close is durable, the release that followed it never ran.
    let (ws, task) = env.started(&ctx);
    let close = Kind::TaskClosed {
        reason: "done".into(),
        outcome: None,
        remote: Some(super::kinds::RemoteClose {
            final_seq: Some(0),
            discard_unread: false,
        }),
    };
    ctx.journal()
        .unwrap()
        .lock()
        .unwrap()
        .append(&person().actor(), NOW, vec![(Some(ws), Some(task.clone()), close)])
        .unwrap();
    assert!(task_of(&ctx, &task).remote_cleanup.is_some());
    env.finish("t1");
    env.watch(&ctx, &mut core);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert!(env.tombstone_only(&task));
}

/// The origin's journal files with their bytes.
fn journal_files(ctx: &Ctx) -> BTreeMap<PathBuf, Vec<u8>> {
    std::fs::read_dir(&ctx.paths.journal)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .map(|p| {
            let bytes = std::fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

/// The origin's journal as it was at `before`.
fn rewind_journal(ctx: &Ctx, before: &BTreeMap<PathBuf, Vec<u8>>) {
    for path in journal_files(ctx).into_keys() {
        std::fs::remove_file(path).unwrap();
    }
    for (path, bytes) in before {
        std::fs::write(path, bytes).unwrap();
    }
}

/// Replays every durable prefix of what was appended to the origin's journal
/// since `before`: each prefix alone and followed by a torn, newline-less
/// fragment of the next line, folded afresh, then fresh watcher passes, then
/// `converged`. Host state stays as the action left it: the crash came after
/// the host acted. Returns the kinds appended.
fn every_durable_prefix(
    env: &Env,
    ctx: &Ctx,
    before: &BTreeMap<PathBuf, Vec<u8>>,
    converged: impl Fn(&str),
) -> Vec<String> {
    use std::io::Write;
    let mut appended = Vec::new();
    for (path, bytes) in journal_files(ctx) {
        let old = before.get(&path).map_or(&[][..], Vec::as_slice);
        assert!(bytes.starts_with(old), "{} was rewritten", path.display());
        for line in bytes[old.len()..].split_inclusive(|b| *b == b'\n') {
            let entry: Value = serde_json::from_slice(line).unwrap();
            appended.push((entry["seq"].as_u64().unwrap(), path.clone(), line.to_vec()));
        }
    }
    appended.sort();
    let append = |path: &Path, bytes: &[u8]| {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        file.write_all(bytes).unwrap();
    };
    for k in 0..=appended.len() {
        for torn in [false, true] {
            if torn && k == appended.len() {
                continue;
            }
            rewind_journal(ctx, before);
            for (_, path, line) in &appended[..k] {
                append(path, line);
            }
            if torn {
                let (_, path, line) = &appended[k];
                append(path, &line[..line.len() / 2]);
            }
            let _ = std::fs::remove_file(&ctx.paths.state);
            let mut core = Core::new("development".into(), 0);
            for _ in 0..3 {
                env.later(130_000);
                env.watch(ctx, &mut core);
            }
            converged(&format!("prefix {k}{}", if torn { " and a torn line" } else { "" }));
        }
    }
    appended
        .iter()
        .map(|(_, _, line)| serde_json::from_slice::<Value>(line).unwrap()["kind"].as_str().unwrap().to_owned())
        .collect()
}

/// t9 finding 3: whatever prefix of a cleanup's append survives a crash, the
/// cleanup stays pending until its tab is released, and its retry appends
/// only what is missing.
#[test]
fn every_durable_prefix_of_a_cleanup_completes_it() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    env.report(done("finished"));
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    let out = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    let closed = out["seq"].as_u64().unwrap();
    env.finish("t1");
    let tab = address("t1");
    let before = journal_files(&ctx);
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    let kinds = every_durable_prefix(&env, &ctx, &before, |at| {
        let j = ctx.journal().unwrap();
        let state = j.read_state().unwrap();
        assert!(env.tombstone_only(&task), "{at}");
        assert!(state.tasks[&task].remote_cleanup.is_none(), "{at}");
        let tabs: Vec<_> = state.resources.iter().filter(|r| r.r.name == tab).collect();
        assert!(tabs.len() == 1 && tabs[0].released, "{at}: {tabs:?}");
        let after = j.read_after(closed).unwrap();
        let count = |kind: &str, field: &str, value: Value| {
            after.iter().filter(|e| e.kind == kind && e.data[field] == value).count()
        };
        assert_eq!(count("res.released", "name", json!(tab)), 1, "{at}");
        assert_eq!(count("task.remote_cleanup", "pending", json!(false)), 1, "{at}");
        assert!(state.anomalies.is_empty(), "{at}: {:?}", state.anomalies);
        let w = env.w();
        let calls = &w.host_calls;
        assert!(calls.iter().all(|c| !c.starts_with("kill") && !c.starts_with("rm")), "{at}");
    });
    assert!(kinds.iter().any(|k| k == "res.released"), "{kinds:?}");
    assert!(kinds.iter().any(|k| k == "task.remote_cleanup"), "{kinds:?}");
}

/// t9 finding 4: a close retires the task's remote launch intent, also when
/// the starter exited before `prepare`, and a seal that abandons a start
/// leaves none behind at any durable prefix.
#[test]
fn a_close_retires_the_remote_intent_on_every_durable_prefix() {
    // The starter exited before prepare; the person closes the task.
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    env.w().fail_once.push("prepare".into());
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable", "{err:#}");
    assert_eq!(ctx.journal().unwrap().read_state().unwrap().intents.len(), 1);
    place::task_close(&ctx, &person(), &task, "not needed", None, false).unwrap();
    assert!(ctx.journal().unwrap().read_state().unwrap().intents.is_empty());
    env.w().execs.clear();
    let mut core = Core::new("development".into(), 0);
    for _ in 0..2 {
        env.later(130_000);
        env.watch(&ctx, &mut core);
    }
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert!(state.intents.is_empty());
    assert!(state.anomalies.is_empty(), "{:?}", state.anomalies);
    assert!(state.tasks[&task].remote_cleanup.is_none());
    let execs = env.w().execs.clone();
    assert!(
        execs.iter().all(|v| !["status", "prepare", "launch"].contains(&v.as_str())),
        "{execs:?}"
    );
    assert!(env.tombstone_only(&task));

    // A start refused before dispatch is abandoned by its seal.
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "prepare",
        served: false,
        gate: gate.clone(),
    });
    let args = env.args(&ws, "coord-default");
    let before = std::thread::scope(|scope| {
        let starter = scope.spawn(|| place::task_start(&env.origin(), &person(), &args));
        wait_until("the prepare", || env.w().execs.iter().any(|v| v == "prepare"));
        env.allow_roles(&["claude-role"]);
        let before = journal_files(&ctx);
        release(&gate);
        let err = starter.join().unwrap().unwrap_err();
        assert_eq!(code(&err), "remote_role_not_allowed", "{err:#}");
        before
    });
    let kinds = every_durable_prefix(&env, &ctx, &before, |at| {
        let state = ctx.journal().unwrap().read_state().unwrap();
        let t = &state.tasks[&task];
        assert_eq!(t.state, TaskState::Closed, "{at}");
        assert_eq!(t.outcome, Some(super::kinds::TaskOutcome::Abandoned), "{at}");
        assert!(state.intents.is_empty(), "{at}");
        let never = kinds_of(&ctx, "res.released");
        assert!(never.iter().all(|e| e.data["note"] != "never created"), "{at}");
        assert!(t.remote_cleanup.is_none(), "{at}");
        assert!(env.tombstone_only(&task), "{at}");
        assert!(state.anomalies.is_empty(), "{at}: {:?}", state.anomalies);
    });
    assert!(kinds.iter().any(|k| k == "task.closed"), "{kinds:?}");
}

/// t9 finding 5: a launch dispatched after recovery's `status` found none,
/// which failed without a record, shows in the seal: the start stays
/// ambiguous and is never closed as never created.
#[test]
fn a_dispatch_after_status_keeps_the_launch_ambiguous_through_the_seal() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    env.w().lose_reply.push("prepare".into());
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable", "{err:#}");
    assert!(env.host_dir(&task).join("prepared.json").is_file());
    let state = ctx.journal().unwrap().read_state().unwrap();
    let intent = state.intents.values().next().unwrap().clone();
    // Recovery then seals instead of preparing again.
    std::fs::write(&state.tasks[&task].brief, "Do other work").unwrap();
    let gate: Stall = Arc::new((Mutex::new(false), Condvar::new()));
    env.w().hold = Some(Hold {
        verb: "status",
        served: true,
        gate: gate.clone(),
    });
    let host = env.pinned(&ctx);
    std::thread::scope(|scope| {
        let recovery =
            scope.spawn(|| super::remote_place::recover_intent(&ctx.paths, &host, &intent, &|| NOW));
        // Served, its reply held: the exec took its own handle on the gate.
        wait_until("the status", || {
            env.w().execs.iter().any(|v| v == "status") && Arc::strong_count(&gate) > 2
        });
        env.w().fg_foreign = true;
        let err = env
            .pinned(&ctx)
            .call("launch", &remote::task_arg(task.as_str()), None)
            .unwrap_err();
        assert_eq!(remote::refusal(&err), Some("launch_ambiguous"), "{err:#}");
        assert!(!env.host_dir(&task).join("launch.json").exists());
        release(&gate);
        recovery.join().unwrap().unwrap();
    });
    let state = ctx.journal().unwrap().read_state().unwrap();
    let t = &state.tasks[&task];
    assert_eq!(t.state, TaskState::Placed);
    let reason = t.remote_ambiguous.as_deref().unwrap();
    assert!(reason.contains("launch_ambiguous"), "{reason}");
    assert!(state.intents.is_empty());
    assert!(state.anomalies.is_empty(), "{:?}", state.anomalies);
    assert!(kinds_of(&ctx, "task.closed").is_empty());
    assert!(kinds_of(&ctx, "res.released").iter().all(|e| e.data["note"] != "never created"));
    assert_eq!(env.w().terms["t1"].state, "live");
    let err = place::task_send(&ctx, &person(), &task, "go on").unwrap_err();
    assert_eq!(code(&err), "launch_ambiguous", "{err:#}");
    place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    assert!(task_of(&ctx, &task).remote_cleanup.is_some());
    assert!(!env.tombstone_only(&task));
    env.finish("t1");
    env.watch(&ctx, &mut core);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert!(env.tombstone_only(&task));
    let w = env.w();
    assert!(w.host_calls.iter().all(|c| !c.starts_with("kill") && !c.starts_with("rm")));
}

/// t9 finding 5: a close whose seal shows a dispatched launch without a
/// record makes the ambiguity durable right before the close.
#[test]
fn a_close_after_an_unrecorded_dispatch_records_the_ambiguity() {
    let env = Env::new();
    let ctx = env.origin();
    let ws = env.ws(&ctx);
    let task = TaskId::new(&ws, 1);
    env.w().fg_foreign = true;
    env.w().lose_reply.push("launch".into());
    let err = place::task_start(&ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "remote_unreachable", "{err:#}");
    assert_eq!(ctx.journal().unwrap().read_state().unwrap().intents.len(), 1);
    assert!(kinds_of(&ctx, "task.remote_ambiguous").is_empty());
    place::task_close(&ctx, &person(), &task, "not needed", None, false).unwrap();
    let kinds = env.journal(&ctx);
    let closed = kinds.iter().position(|k| k == "task.closed").unwrap();
    assert_eq!(kinds[closed - 1], "task.remote_ambiguous", "{kinds:?}");
    assert_eq!(kinds_of(&ctx, "task.remote_ambiguous").len(), 1);
    let t = task_of(&ctx, &task);
    assert_eq!(t.state, TaskState::Closed);
    assert!(t.remote_ambiguous.as_deref().unwrap().contains("launch_ambiguous"));
    assert_eq!(env.w().terms["t1"].state, "live");
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    assert!(task_of(&ctx, &task).remote_cleanup.is_some());
    assert!(!env.tombstone_only(&task));
    env.finish("t1");
    env.watch(&ctx, &mut core);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert!(env.tombstone_only(&task));
    let state = ctx.journal().unwrap().read_state().unwrap();
    assert!(state.intents.is_empty());
    assert!(state.anomalies.is_empty(), "{:?}", state.anomalies);
    let w = env.w();
    assert!(w.host_calls.iter().all(|c| !c.starts_with("kill") && !c.starts_with("rm")));
}

/// Finding 5: an unenroll whose reply was lost is never retried on trust:
/// the retry names the explicit recoveries, and each side can forget the
/// pairing alone. Seal tombstones never block unpairing.
#[test]
fn a_lost_unenroll_reply_is_recovered_explicitly() {
    let env = Env::new();
    let (ctx, hctx) = (env.origin(), env.host());
    let actor = person().actor();
    let (_, task) = env.started(&ctx);
    place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    env.finish("t1");
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    assert!(env.tombstone_only(&task));
    env.w().lose_reply.push("unpair".into());
    remote::unenroll(&ctx, &actor, MACHINE, false).unwrap_err();
    assert!(!remote::host_key_path(&hctx.paths, ORIGIN).exists());
    let enrolled = || remote::Machines::load(&ctx.paths).unwrap().machines.contains_key(MACHINE);
    assert!(enrolled());
    let err = remote::unenroll(&ctx, &actor, MACHINE, false).unwrap_err();
    assert_eq!(code(&err), "remote_unauthenticated");
    let message = format!("{err:#}");
    assert!(message.contains(&format!("machines unenroll {MACHINE} --local-only")), "{message}");
    assert!(message.contains(&format!("remote unpair --origin {ORIGIN}")), "{message}");
    assert!(enrolled());
    remote::unenroll(&ctx, &actor, MACHINE, true).unwrap();
    assert!(!enrolled());
    assert!(!remote::origin_key_path(&ctx.paths, MACHINE).exists());

    // The local recovery waits for every task on the machine to close, never
    // calls the host, and gives up the host cleanup still pending.
    let env = Env::new();
    let (ctx, hctx) = (env.origin(), env.host());
    let (_, task) = env.started(&ctx);
    let err = remote::unenroll(&ctx, &actor, MACHINE, true).unwrap_err();
    assert_eq!(code(&err), "remote_tasks_remain", "{err:#}");
    place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    assert!(task_of(&ctx, &task).remote_cleanup.is_some());
    env.w().execs.clear();
    remote::unenroll(&ctx, &actor, MACHINE, true).unwrap();
    assert!(env.w().execs.is_empty());
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    let given_up = kinds_of(&ctx, "task.remote_cleanup").pop().unwrap();
    assert_eq!(
        given_up.data["summary"],
        format!("{MACHINE} was unenrolled; any records it holds stay there")
    );
    // The retained tab is released first: nothing can verify it any more.
    let released = kinds_of(&ctx, "res.released").pop().unwrap();
    assert_eq!(released.data["name"], address("t1"));
    assert!(released.seq < given_up.seq);
    // On the host the person removes the key once nothing but tombstones remains.
    assert_eq!(code(&host::unpair(&hctx, ORIGIN).unwrap_err()), "remote_tasks_remain");
    std::fs::remove_dir_all(env.host_dir(&task)).unwrap();
    host::unpair(&hctx, ORIGIN).unwrap();
    assert!(!remote::host_key_path(&hctx.paths, ORIGIN).exists());
    assert_eq!(code(&host::unpair(&hctx, ORIGIN).unwrap_err()), "remote_not_enrolled");
}

/// Finding 6: a blob replaced by a symlink is never read through and is
/// unavailable like a missing one: the report is kept, later reports
/// arrive and close completes.
#[test]
fn a_blob_replaced_by_a_symlink_is_unavailable() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    let result = env.repo.join("result.md");
    std::fs::write(&result, "Long result").unwrap();
    env.report(Filing::Report {
        outcome: cli::ReportKind::Question,
        summary: "which API?",
        result: Some(&result),
        attach: &[],
        attach_ref: &[],
    });
    env.report(question("red or blue?"));
    let blob = env.host_dir(&task).join("outbox/1/result");
    std::fs::remove_file(&blob).unwrap();
    std::os::unix::fs::symlink(&result, &blob).unwrap();
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    let reports = kinds_of(&ctx, "task.reported");
    let summaries: Vec<_> = reports.iter().map(|r| r.data["summary"].clone()).collect();
    assert_eq!(summaries, ["which API?", "red or blue?"]);
    assert!(reports[0].data["result"].is_null());
    let findings = kinds_of(&ctx, "reconcile.finding");
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].data["code"], "remote_result_rejected");
    let summary = findings[0].data["summary"].as_str().unwrap();
    assert!(summary.contains("is not a safe regular file"), "{summary}");
    assert_eq!(env.outbox_len(&task), 0);
    let out = place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    assert_eq!(out["remote_final_seq"], 2);
}

/// Finding 7: a send whose command ended without an outcome becomes
/// unconfirmed once its terminal lock is free; it is never resent, and the
/// question stays open. While the lock is held the sender may still run.
#[test]
fn an_interrupted_send_becomes_unconfirmed_and_is_never_resent() {
    let env = Env::new();
    let ctx = env.origin();
    let (ws, task) = env.started(&ctx);
    env.report(question("red or blue?"));
    ingest::drain(&env.pinned(&ctx), &ctx.paths, &task, &|| NOW).unwrap();
    let j = ctx.journal().unwrap();
    let upto = j.read_state().unwrap().last_seq;
    let pending = Kind::TaskSendPending {
        message: env.a.path().join("follow-up"),
        terminal: address("t1"),
        answers_upto: Some(upto),
    };
    j.lock()
        .unwrap()
        .append(&person().actor(), NOW, vec![(Some(ws), Some(task.clone()), pending)])
        .unwrap();
    let mut core = Core::new("development".into(), 0);
    let sender = ctx.terminal_lock(&address("t1")).unwrap();
    core.reconcile(&ctx, &j).unwrap();
    core.settle_remote(&ctx, &j);
    assert!(kinds_of(&ctx, "task.send_unconfirmed").is_empty());
    assert!(task_of(&ctx, &task).send_pending.is_some());
    drop(sender);
    for _ in 0..2 {
        core.reconcile(&ctx, &j).unwrap();
        core.settle_remote(&ctx, &j);
    }
    let unconfirmed = kinds_of(&ctx, "task.send_unconfirmed");
    assert_eq!(unconfirmed.len(), 1);
    assert_eq!(
        unconfirmed[0].data["reason"],
        "the sending command ended without recording whether the follow-up arrived"
    );
    let attention = kinds_of(&ctx, "task.attention").pop().unwrap();
    assert_eq!(attention.data["state"], "error");
    let t = task_of(&ctx, &task);
    assert!(t.send_pending.is_none());
    assert_eq!(t.blocked.unwrap().text, "red or blue?");
    assert!(kinds_of(&ctx, "task.sent").is_empty());
    assert!(env.w().sends.is_empty());
}

/// A start whose native `hc run` host B handed to its core, its child killed
/// before it answered: `launch_ambiguous` with a dispatch mark but neither a
/// launch record nor a pane yet. The person then closes the task, connected.
fn start_with_deferred_run(env: &Env, ctx: &Ctx) -> (WsId, TaskId) {
    let ws = env.ws(ctx);
    let task = TaskId::new(&ws, 1);
    env.w().deferred_run = true;
    let err = place::task_start(ctx, &person(), &env.args(&ws, "coord-default")).unwrap_err();
    assert_eq!(code(&err), "launch_ambiguous", "{err:#}");
    assert!(env.host_dir(&task).join("dispatched.json").is_file());
    assert!(!env.host_dir(&task).join("launch.json").exists());
    place::task_close(ctx, &person(), &task, "not needed", None, false).unwrap();
    (ws, task)
}
/// Watcher passes while the dispatch's outcome is unproven: the launch stays
/// unresolved, ambiguous and owned by the pending cleanup, and nothing is
/// recorded as its tab.
fn retained_unsettled(env: &Env, ctx: &Ctx, core: &mut Core, task: &TaskId) {
    for _ in 0..2 {
        env.later(130_000);
        env.watch(ctx, core);
    }
    let t = task_of(ctx, task);
    assert!(t.launch_unresolved);
    assert!(t.remote_ambiguous.is_some());
    assert!(t.remote_cleanup.is_some());
    assert!(env.host_dir(task).join("dispatched.json").is_file());
    assert!(task_tabs(ctx, task).is_empty());
}

/// t15 blocker 1: a dispatch whose native run has not created its pane yet
/// keeps its owner: the host does not forget it or unpair, the origin does
/// not unenrol, nothing dispatches again, and the Board says why. Once the
/// pane appears it is the task's owned tab, retained until the person ends it.
#[test]
fn a_native_dispatch_without_a_pane_keeps_its_owner_until_the_pane_appears() {
    let actor = person().actor();
    let env = Env::new();
    let ctx = env.origin();
    let (ws, task) = start_with_deferred_run(&env, &ctx);
    let mut core = Core::new("development".into(), 0);
    retained_unsettled(&env, &ctx, &mut core, &task);
    let pinned = env.pinned(&ctx);
    let err = pinned.call("forget", &remote::task_arg(task.as_str()), None).unwrap_err();
    assert_eq!(remote::refusal(&err), Some("dispatch_unsettled"), "{err:#}");
    assert!(env.host_dir(&task).join("dispatched.json").is_file());
    assert_eq!(code(&host::unpair(&env.host(), ORIGIN).unwrap_err()), "remote_tasks_remain");
    for local_only in [false, true] {
        let err = remote::unenroll(&ctx, &actor, MACHINE, local_only).unwrap_err();
        assert_eq!(code(&err), "launch_unresolved", "{err:#}");
        let message = format!("{err:#}");
        assert!(message.contains("dispatched without proof of its outcome"), "{message}");
    }
    let state = ctx.journal().unwrap().read_state().unwrap();
    let board = super::views::board(&state, None, NOW, false);
    let shown = board["workstreams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == json!(ws))
        .unwrap()["tasks"][0]
        .clone();
    assert_eq!(shown["launch_unresolved"], true, "{shown}");
    assert!(shown["remote_ambiguous"].is_string(), "{shown}");
    let text = super::views::board_text(&state, NOW, false);
    assert!(
        text.contains(" [launch dispatched without proof: kept until its pane appears or the host restarts]"),
        "{text}"
    );
    assert!(!text.contains("[launch unresolved"), "{text}");
    let err = pinned.call("launch", &remote::task_arg(task.as_str()), None).unwrap_err();
    assert_eq!(remote::refusal(&err), Some("launch_ambiguous"), "{err:#}");
    assert_eq!(env.runs(), 1);
    // Host B's core creates the pane late.
    env.appear();
    env.later(130_000);
    env.watch(&ctx, &mut core);
    let tab = address("t1");
    assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, false)]);
    let settled = kinds_of(&ctx, "task.launch_settled");
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].data["terminal"], json!(tab));
    let t = task_of(&ctx, &task);
    assert!(!t.launch_unresolved);
    assert!(t.remote_cleanup.is_some());
    // The person ends the pane.
    env.finish("t1");
    env.watch(&ctx, &mut core);
    assert!(env.tombstone_only(&task));
    assert_eq!(task_tabs(&ctx, &task), [(tab, true, true)]);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    remote::unenroll(&ctx, &actor, MACHINE, true).unwrap();
    assert_eq!(env.runs(), 1);
    no_kill_or_rm(&env);
}

/// t15 blocker 1: host B restarted since the dispatch and no pane of the
/// task exists: the native run and the core that would have created it are
/// gone, so nothing ran.
#[test]
fn a_dispatch_before_a_host_restart_without_a_pane_settles_as_none() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = start_with_deferred_run(&env, &ctx);
    let mut core = Core::new("development".into(), 0);
    retained_unsettled(&env, &ctx, &mut core, &task);
    // The dispatch was made in an earlier boot of host B.
    let path = env.host_dir(&task).join("dispatched.json");
    let mut dispatched: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    dispatched["boot_id"] = json!("an earlier boot");
    std::fs::write(&path, dispatched.to_string()).unwrap();
    env.w().pending_run = None;
    env.later(130_000);
    env.watch(&ctx, &mut core);
    let settled = kinds_of(&ctx, "task.launch_settled");
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].data["terminal"], Value::Null);
    let t = task_of(&ctx, &task);
    assert!(!t.launch_unresolved);
    assert!(t.remote_cleanup.is_none());
    assert!(env.tombstone_only(&task));
    assert!(task_tabs(&ctx, &task).is_empty());
    remote::unenroll(&ctx, &person().actor(), MACHINE, false).unwrap();
    assert!(!env.w().terms.contains_key("t1"));
    assert_eq!(env.runs(), 1);
    no_kill_or_rm(&env);
}

/// t15 blocker 1: the host records the pane it saw, so a pane the person
/// ended and removed before the next pass still settles the dispatch.
#[test]
fn a_removed_finished_pane_still_settles_its_dispatch() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = start_with_deferred_run(&env, &ctx);
    let mut core = Core::new("development".into(), 0);
    retained_unsettled(&env, &ctx, &mut core, &task);
    env.appear();
    env.later(130_000);
    env.watch(&ctx, &mut core);
    let tab = address("t1");
    assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, false)]);
    assert!(task_of(&ctx, &task).remote_cleanup.is_some());
    // The person ends the pane and removes it from Herdr.
    env.finish("t1");
    env.w().terms.remove("t1");
    env.later(130_000);
    env.watch(&ctx, &mut core);
    assert!(env.tombstone_only(&task));
    assert_eq!(task_tabs(&ctx, &task), [(tab, true, true)]);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert_eq!(env.runs(), 1);
    no_kill_or_rm(&env);
}

/// t15 blocker 1: whatever durable prefix of the pass that records the late
/// pane, and of the cleanup after the person ended it, a crash left, the
/// retry completes them.
#[test]
fn every_durable_prefix_of_a_late_pane_settlement_completes_it() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = start_with_deferred_run(&env, &ctx);
    let mut core = Core::new("development".into(), 0);
    retained_unsettled(&env, &ctx, &mut core, &task);
    env.appear();
    let tab = address("t1");
    let common = |at: &str| {
        let state = ctx.journal().unwrap().read_state().unwrap();
        assert!(state.anomalies.is_empty(), "{at}: {:?}", state.anomalies);
        assert!(!state.tasks[&task].launch_unresolved, "{at}");
        let created = kinds_of(&ctx, "res.created");
        assert_eq!(created.iter().filter(|e| e.data["name"] == json!(tab)).count(), 1, "{at}");
        let settled = kinds_of(&ctx, "task.launch_settled");
        assert_eq!(settled.len(), 1, "{at}");
        assert_eq!(settled[0].data["terminal"], json!(tab), "{at}");
        no_kill_or_rm(&env);
        assert_eq!(env.runs(), 1, "{at}");
    };
    // The pass that sees the pane; the agent still runs.
    let before = journal_files(&ctx);
    env.watch(&ctx, &mut core);
    let kinds = every_durable_prefix(&env, &ctx, &before, |at| {
        common(at);
        assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, false)], "{at}");
        assert!(task_of(&ctx, &task).remote_cleanup.is_some(), "{at}");
    });
    assert_eq!(kinds, ["res.created", "task.launch_settled"]);
    // The person ends the pane; the cleanup follows.
    env.finish("t1");
    let before = journal_files(&ctx);
    env.watch(&ctx, &mut core);
    let kinds = every_durable_prefix(&env, &ctx, &before, |at| {
        common(at);
        assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, true)], "{at}");
        assert!(task_of(&ctx, &task).remote_cleanup.is_none(), "{at}");
        assert!(env.tombstone_only(&task), "{at}");
    });
    assert!(kinds.iter().any(|k| k == "task.remote_cleanup"), "{kinds:?}");
}

/// t15 blocker 2: a workstream released while a launch of its task is
/// unresolved, after a connected close or an offline discarding one, is
/// retained and shown; the late pane becomes its owned tab, and only once
/// that is released does the watcher's recheck clean the workstream.
#[test]
fn a_workstream_released_before_late_launch_proof_is_retained_until_it_settles() {
    for offline in [false, true] {
        let env = Env::new();
        let ctx = env.origin();
        let (ws, task) = if offline {
            let task = start_losing_launch(&env, &ctx);
            env.w().deferred_run = true;
            let answer = close_over_an_accepted_launch(&env, &ctx, &task, || {});
            assert_eq!(remote::refusal(&answer.unwrap_err()), Some("launch_ambiguous"));
            (task_of(&ctx, &task).ws, task)
        } else {
            start_with_deferred_run(&env, &ctx)
        };
        place::ws_close(&ctx, &person(), &ws, "done", super::kinds::WsOutcome::Abandoned).unwrap();
        let j = ctx.journal().unwrap();
        let release = || {
            release::release_ws(&ctx, &j, &person().actor(), &ws, release::Mode::Command).unwrap()
        };
        let outcome = release();
        assert!(!outcome.cleaned, "offline={offline}");
        assert_eq!(outcome.retained.unwrap().reason_code, "launch_unresolved", "offline={offline}");
        let state = j.read_state().unwrap();
        let board = super::views::board(&state, None, NOW, false);
        let shown = board["workstreams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["id"] == json!(ws))
            .cloned()
            .unwrap();
        assert_eq!(shown["retained"]["reason_code"], "launch_unresolved", "{shown}");
        assert_eq!(shown["tasks"][0]["launch_unresolved"], true, "{shown}");
        assert!(shown["tasks"][0]["remote_cleanup"].is_string(), "{shown}");
        env.w().machine_state = "connected".into();
        let mut core = Core::new("development".into(), 0);
        retained_unsettled(&env, &ctx, &mut core, &task);
        let retained = |at: &str| {
            let w = j.read_state().unwrap().workstreams[&ws].clone();
            assert_eq!(w.state, WsState::Closed, "offline={offline} {at}");
            assert!(w.retained.is_some(), "offline={offline} {at}");
        };
        retained("unsettled");
        // The pane appears: it is the workstream's owned tab now.
        env.appear();
        for _ in 0..2 {
            env.later(130_000);
            env.watch(&ctx, &mut core);
        }
        let tab = address("t1");
        assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, false)], "offline={offline}");
        retained("pane running");
        // The person ends it; the watcher's recheck cleans the workstream.
        env.finish("t1");
        for _ in 0..2 {
            env.later(130_000);
            env.watch(&ctx, &mut core);
        }
        assert_eq!(task_tabs(&ctx, &task), [(tab, true, true)], "offline={offline}");
        assert_eq!(j.read_state().unwrap().workstreams[&ws].state, WsState::Cleaned);
        assert!(release().cleaned, "offline={offline}");
        assert_eq!(env.runs(), 1, "offline={offline}");
        no_kill_or_rm(&env);
    }
}

/// A host task directory: every path under it, relative, with its bytes, or
/// `None` for a directory.
type Snapshot = BTreeMap<PathBuf, Option<Vec<u8>>>;
fn snapshot(dir: &Path) -> Snapshot {
    fn walk_into(dir: &Path, at: &Path, out: &mut Snapshot) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let rel = at.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                out.insert(rel.clone(), None);
                walk_into(&e.path(), &rel, out);
            } else {
                out.insert(rel, Some(std::fs::read(e.path()).unwrap()));
            }
        }
    }
    let mut out = Snapshot::new();
    walk_into(dir, Path::new(""), &mut out);
    out
}
/// `dir` holding exactly `snap`.
fn restore(dir: &Path, snap: &Snapshot) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            std::fs::remove_dir_all(e.path()).unwrap();
        } else {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
    // A directory sorts before what it holds.
    for (rel, bytes) in snap {
        match bytes {
            Some(bytes) => std::fs::write(dir.join(rel), bytes).unwrap(),
            None => std::fs::create_dir(dir.join(rel)).unwrap(),
        }
    }
}
/// `b` with `a`'s seal and the top-level records `gone` removed, with what
/// they hold.
fn committed(b: &Snapshot, a: &Snapshot, gone: &[&Path]) -> Snapshot {
    let seal = Path::new("sealed.json");
    let mut prefix: Snapshot = b
        .iter()
        .filter(|(p, _)| !gone.iter().any(|g| p.starts_with(g)))
        .map(|(p, x)| (p.clone(), x.clone()))
        .collect();
    prefix.insert(seal.into(), a[seal].clone());
    prefix
}
/// Every durable prefix of a host `forget` from `b`, the task's records just
/// before it, to `a`, its seal alone after it: `b` itself, or `a`'s seal with
/// any subset of `b`'s other records gone, whatever order and durability the
/// removal had.
fn forget_prefixes(b: &Snapshot, a: &Snapshot) -> Vec<(String, Snapshot)> {
    let records: Vec<&Path> = b
        .keys()
        .filter(|p| p.components().count() == 1 && *p != Path::new("sealed.json"))
        .map(PathBuf::as_path)
        .collect();
    let mut out = vec![("before forget".to_owned(), b.clone())];
    for mask in 0..1u32 << records.len() {
        let gone: Vec<&Path> = records
            .iter()
            .enumerate()
            .filter(|(i, _)| mask >> i & 1 == 1)
            .map(|(_, p)| *p)
            .collect();
        out.push((format!("committed, {gone:?} removed"), committed(b, a, &gone)));
    }
    out
}
/// On every durable prefix of host B's `forget` of `task`, the origin's
/// cleanup retries it on the same boot as the watcher does: it finishes,
/// leaving `a`, and no launch runs before or after: a launch is refused, or
/// only its record returned while one is left.
fn every_forget_prefix_finishes(env: &Env, ctx: &Ctx, task: &TaskId, b: &Snapshot, a: &Snapshot) {
    let dir = env.host_dir(task);
    let runs = env.runs();
    let launch = |at: &str, recorded: bool| match orphan_launch(env, task) {
        Ok(out) => assert!(recorded && out["launch"].is_object(), "{at}: {out}"),
        Err(err) => {
            let why = remote::refusal(&err);
            assert!(matches!(why, Some("task_sealed" | "launch_ambiguous")), "{at}: {err:#}");
        }
    };
    for (at, prefix) in forget_prefixes(b, a) {
        restore(&dir, &prefix);
        launch(&at, prefix.contains_key(Path::new("launch.json")));
        env.pinned(ctx)
            .call("forget", &remote::task_arg(task.as_str()), None)
            .unwrap_or_else(|e| panic!("{at}: {e:#}"));
        assert!(snapshot(&dir) == *a, "{at}");
        launch(&at, false);
        assert_eq!(env.runs(), runs, "{at}");
        no_kill_or_rm(env);
    }
}
/// A dispatch without a launch record whose late pane the watcher recorded,
/// then the person ended and removed: the task, host B's records of it just
/// before the watcher's cleanup `forget` and after it, the origin's journal
/// before that pass, and the pane as it ran.
fn forget_after_a_removed_late_pane(
    env: &Env,
    ctx: &Ctx,
) -> (TaskId, Snapshot, Snapshot, BTreeMap<PathBuf, Vec<u8>>, Term) {
    let (_, task) = start_with_deferred_run(env, ctx);
    let mut core = Core::new("development".into(), 0);
    retained_unsettled(env, ctx, &mut core, &task);
    env.appear();
    env.later(130_000);
    env.watch(ctx, &mut core);
    assert_eq!(task_tabs(ctx, &task), [(address("t1"), true, false)]);
    let pane = env.w().terms["t1"].clone();
    env.finish("t1");
    env.w().terms.remove("t1");
    let dir = env.host_dir(&task);
    let before = snapshot(&dir);
    assert!(before.contains_key(Path::new("dispatched.json")), "{:?}", before.keys());
    assert!(before.contains_key(Path::new("outcome.json")), "{:?}", before.keys());
    assert!(!before.contains_key(Path::new("launch.json")), "{:?}", before.keys());
    let journal = journal_files(ctx);
    env.later(130_000);
    env.watch(ctx, &mut core);
    assert!(env.tombstone_only(&task));
    assert!(task_of(ctx, &task).remote_cleanup.is_none());
    (task, before, snapshot(&dir), journal, pane)
}

/// t17 blocker: whatever an interrupted host `forget` left of a task whose
/// late pane the person ended and removed, the seal it committed first
/// decides: the next cleanup on the same boot finishes the removal, and
/// nothing launches.
#[test]
fn every_durable_prefix_of_forget_after_a_removed_late_pane_finishes_on_retry() {
    let env = Env::new();
    let ctx = env.origin();
    let (task, before, after, journal, _) = forget_after_a_removed_late_pane(&env, &ctx);
    every_forget_prefix_finishes(&env, &ctx, &task, &before, &after);
    // The proof gone, the dispatch mark kept, and the origin's journal from
    // before its cleanup: the watcher's next passes finish it.
    let dir = env.host_dir(&task);
    restore(&dir, &committed(&before, &after, &[Path::new("outcome.json")]));
    rewind_journal(&ctx, &journal);
    let _ = std::fs::remove_file(&ctx.paths.state);
    let mut core = Core::new("development".into(), 0);
    for _ in 0..3 {
        env.later(130_000);
        env.watch(&ctx, &mut core);
    }
    assert!(snapshot(&dir) == after);
    let tab = address("t1");
    assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, true)]);
    let released = kinds_of(&ctx, "res.released");
    assert_eq!(released.iter().filter(|e| e.data["name"] == json!(tab)).count(), 1);
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert_eq!(env.runs(), 1);
    no_kill_or_rm(&env);
}

/// t17 blocker: the same for a task whose recorded launch's pane the person
/// ended and removed.
#[test]
fn every_durable_prefix_of_forget_after_a_recorded_launch_finishes_on_retry() {
    let env = Env::new();
    let ctx = env.origin();
    let (_, task) = env.started(&ctx);
    place::task_close(&ctx, &person(), &task, "done", None, false).unwrap();
    env.finish("t1");
    env.w().terms.remove("t1");
    let dir = env.host_dir(&task);
    let before = snapshot(&dir);
    assert!(before.contains_key(Path::new("launch.json")), "{:?}", before.keys());
    assert!(before.contains_key(Path::new("dispatched.json")), "{:?}", before.keys());
    assert!(!before.contains_key(Path::new("outcome.json")), "{:?}", before.keys());
    let mut core = Core::new("development".into(), 0);
    env.watch(&ctx, &mut core);
    assert!(env.tombstone_only(&task));
    assert!(task_of(&ctx, &task).remote_cleanup.is_none());
    assert_eq!(task_tabs(&ctx, &task), [(address("t1"), true, true)]);
    every_forget_prefix_finishes(&env, &ctx, &task, &before, &snapshot(&dir));
}

/// Guard: `forget` commits nothing while it refuses: not before a dispatch's
/// outcome is proven, not while a labelled pane runs, and a committed forget
/// still waits for a pane of the task that runs again.
#[test]
fn forget_refuses_an_unproven_or_live_dispatch_and_commits_nothing() {
    {
        let env = Env::new();
        let ctx = env.origin();
        let (_, task) = start_with_deferred_run(&env, &ctx);
        let dir = env.host_dir(&task);
        let forget = || env.pinned(&ctx).call("forget", &remote::task_arg(task.as_str()), None);
        // Dispatched on this boot, no pane yet.
        let held = snapshot(&dir);
        let err = forget().unwrap_err();
        assert_eq!(remote::refusal(&err), Some("dispatch_unsettled"), "{err:#}");
        assert!(snapshot(&dir) == held);
        // The pane appears and is recorded; it still runs.
        env.appear();
        let mut core = Core::new("development".into(), 0);
        env.later(130_000);
        env.watch(&ctx, &mut core);
        let tab = address("t1");
        assert_eq!(task_tabs(&ctx, &task), [(tab.clone(), true, false)]);
        let held = snapshot(&dir);
        assert!(held.contains_key(Path::new("outcome.json")), "{:?}", held.keys());
        let err = forget().unwrap_err();
        assert_eq!(remote::refusal(&err), Some("terminal_live"), "{err:#}");
        assert!(snapshot(&dir) == held);
        // The person ends it: the forget and the watcher's cleanup finish.
        env.finish("t1");
        forget().unwrap();
        assert!(env.tombstone_only(&task));
        env.watch(&ctx, &mut core);
        assert_eq!(task_tabs(&ctx, &task), [(tab, true, true)]);
        assert!(task_of(&ctx, &task).remote_cleanup.is_none());
        assert_eq!(env.runs(), 1);
        no_kill_or_rm(&env);
    }
    // A committed forget lost the proof, and a pane of the task runs again.
    let env = Env::new();
    let ctx = env.origin();
    let (task, before, after, _, pane) = forget_after_a_removed_late_pane(&env, &ctx);
    let dir = env.host_dir(&task);
    let prefix = committed(&before, &after, &[Path::new("outcome.json")]);
    restore(&dir, &prefix);
    assert!(pane.live());
    env.w().terms.insert("t1".into(), pane);
    let forget = || env.pinned(&ctx).call("forget", &remote::task_arg(task.as_str()), None);
    let err = forget().unwrap_err();
    assert_eq!(remote::refusal(&err), Some("terminal_live"), "{err:#}");
    assert!(snapshot(&dir) == prefix);
    env.finish("t1");
    forget().unwrap();
    assert!(snapshot(&dir) == after);
    assert_eq!(env.runs(), 1);
    no_kill_or_rm(&env);
}

/// t19 blocker: a retry that finds the removal already recorded, in a seal
/// a crash left visible without its directory sync, first makes that seal
/// durable and removes nothing while it cannot: the fault is a task directory
/// whose mode forbids opening it for its sync. The old code also stops on
/// that fault (at its `read_dir`), so this guards that a failed barrier
/// removes nothing and a clean retry finishes; that the barrier comes before
/// the first unlink is shown by syscall tracing outside the suite.
#[test]
fn a_visible_forget_commitment_is_made_durable_before_any_record_is_removed() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let ctx = env.origin();
    let (task, before, after, _, pane) = forget_after_a_removed_late_pane(&env, &ctx);
    let dir = env.host_dir(&task);
    let seal = dir.join("sealed.json");
    let forget = || env.pinned(&ctx).call("forget", &remote::task_arg(task.as_str()), None);
    let launch_refused = |at: &str| {
        let err = orphan_launch(&env, &task).unwrap_err();
        let why = remote::refusal(&err);
        assert!(matches!(why, Some("task_sealed" | "launch_ambiguous")), "{at}: {err:#}");
    };
    let runs = env.runs();
    // `before` with its seal rewritten in place to record the removal, as a
    // rename the crash interrupted before its directory sync leaves it.
    let visible = || {
        restore(&dir, &before);
        let mut sealed: Value =
            serde_json::from_slice(before[Path::new("sealed.json")].as_ref().unwrap()).unwrap();
        sealed["forgotten"] = json!(true);
        std::fs::write(&seal, serde_json::to_vec(&sealed).unwrap()).unwrap();
        let prefix = snapshot(&dir);
        assert!(prefix.contains_key(Path::new("outcome.json")), "{:?}", prefix.keys());
        assert!(prefix.contains_key(Path::new("dispatched.json")), "{:?}", prefix.keys());
        prefix
    };
    let prefix = visible();
    // The barrier fails: nothing is removed and the seal is unchanged.
    let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o300);
    let failed = forget();
    mode(0o700);
    assert!(failed.is_err(), "{failed:?}");
    assert!(snapshot(&dir) == prefix);
    launch_refused("barrier failed");
    assert_eq!(env.runs(), runs);
    // The retry on the same boot finishes.
    forget().unwrap();
    assert!(snapshot(&dir) == after);
    launch_refused("forgotten");
    assert_eq!(env.runs(), runs);
    no_kill_or_rm(&env);
    // A pane of the task runs again: the retry still waits for it.
    let prefix = visible();
    assert!(pane.live());
    env.w().terms.insert("t1".into(), pane);
    let err = forget().unwrap_err();
    assert_eq!(remote::refusal(&err), Some("terminal_live"), "{err:#}");
    assert!(snapshot(&dir) == prefix);
    env.finish("t1");
    forget().unwrap();
    assert!(snapshot(&dir) == after);
    assert_eq!(env.runs(), runs);
    no_kill_or_rm(&env);
}
