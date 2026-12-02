//! The delegate host: `kit-coord remote <verb>` served to an enrolled origin
//! through `hc exec`, and the outbox its remote delegates report into. The
//! host is inert unless an enrolled origin calls it; it never listens, never
//! calls the origin back, and never writes the origin's journal.
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fs2::FileExt;
use kit_core::paths::{SymlinkMessage, no_links, write_atomic};
use serde::{Deserialize, Serialize};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::adapter::{CoreInfo, Term};
use super::artifacts::{self, ensure_dir_private};
use super::caller::Caller;
use super::cli::{RemoteArgs, RemoteVerb, ReportKind};
use super::ids::{TaskId, WsId};
use super::kinds::{SessionMode, SessionRef};
use super::remote::{Delegation, HostIncarnation, MAX_CHUNK, MAX_REPLY, Origin, PROTOCOL};
use super::role::{self, Role};
use super::{Ctx, brief, error, git, ids, launch};

/// The largest brief or result a host accepts.
const MAX_TEXT: u64 = 1024 * 1024;
/// A report summary or note travels inline in the outbox entry.
const MAX_SUMMARY: usize = 64 * 1024;
/// The bytes one task's outbox may hold.
const MAX_OUTBOX_BYTES: u64 = 50 * 1024 * 1024;

fn refuse(code: &'static str, message: impl Into<String>) -> anyhow::Error {
    error::refused(code, message)
}

/// `prepared.json`: what the origin asked this host to run for a task.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Prepared {
    task: TaskId,
    ws: WsId,
    role: String,
    cwd: PathBuf,
    #[serde(default)]
    title: Option<String>,
    brief_sha256: String,
    created_ms: u64,
    #[serde(default)]
    handover: bool,
    #[serde(default)]
    session: Option<SessionRef>,
}

/// The state of a task's bound agent as this host observes it now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bound {
    Bound,
    Replaced,
    Finished,
    Missing,
}
impl Bound {
    fn name(self) -> &'static str {
        match self {
            Self::Bound => "bound",
            Self::Replaced => "replaced",
            Self::Finished => "finished",
            Self::Missing => "missing",
        }
    }
}

/// `/proc/<pid>/stat` field 22: the process start time in clock ticks since boot.
pub fn starttime(pid: u32) -> Result<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let rest = stat
        .rsplit_once(')')
        .context("malformed process stat")?
        .1;
    rest.split_whitespace()
        .nth(19)
        .context("process stat has no start time")?
        .parse()
        .context("invalid process start time")
}
/// This host's boot id.
pub fn boot_id() -> Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}
fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    no_links(path, SymlinkMessage::WithPath)?;
    match fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).with_context(|| format!("invalid {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_atomic(path, &serde_json::to_vec(value)?, SymlinkMessage::WithPath)
}
fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One enrolled origin as this host serves it.
struct Served<'a> {
    ctx: &'a Ctx,
    id: String,
    origin: Origin,
}
impl<'a> Served<'a> {
    fn new(ctx: &'a Ctx, id: &str) -> Result<Self> {
        let origin = Delegation::load(&ctx.paths)?
            .origins
            .get(id)
            .cloned()
            .ok_or_else(|| {
                refuse(
                    "remote_not_enrolled",
                    format!("origin {id} is not enrolled in delegate.json"),
                )
            })?;
        Ok(Self {
            ctx,
            id: id.to_owned(),
            origin,
        })
    }
    fn root(&self) -> PathBuf {
        self.ctx.paths.dir.join("remote").join(&self.id)
    }
    fn dir(&self, task: &TaskId) -> PathBuf {
        self.root().join(task.as_str())
    }
    fn outbox(&self, task: &TaskId) -> PathBuf {
        self.dir(task).join("outbox")
    }
    /// The task's exclusive lock, kept outside its directory so `forget` can remove that.
    fn lock(&self, task: &TaskId) -> Result<File> {
        self.ctx.paths.ensure()?;
        let root = self.root();
        ensure_dir_private(&root)?;
        let path = root.join(format!("{}.lock", task.as_str()));
        no_links(&path, SymlinkMessage::WithPath)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(file),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => {
                    return Err(error::not_ready(
                        "task_busy",
                        format!("task {} is busy: {e}", task.as_str()),
                    ));
                }
            }
        }
    }
    fn prepared(&self, task: &TaskId) -> Result<Prepared> {
        read_json(&self.dir(task).join("prepared.json"))?.ok_or_else(|| {
            refuse(
                "not_prepared",
                format!("task {} is not prepared", task.as_str()),
            )
        })
    }
    fn binding(&self, task: &TaskId) -> Result<Option<HostIncarnation>> {
        read_json(&self.dir(task).join("binding.json"))
    }
    /// The labels the origin launched the task's terminal with.
    fn labelled(&self, term: &Term, p: &Prepared) -> bool {
        term.managed()
            && term.label("coord.role") == Some("delegate")
            && term.label("coord.origin") == Some(self.id.as_str())
            && term.label("coord.task") == Some(p.task.as_str())
            && term.label("coord.ws") == Some(p.ws.as_str())
    }
    /// The live process of `term` as an incarnation.
    fn incarnation(term: &Term) -> Result<HostIncarnation> {
        let pid = term.pid.context("terminal has no process")?;
        Ok(HostIncarnation {
            terminal: term.address.clone(),
            pid,
            created_ms: term.created_ms,
            starttime: starttime(pid)?,
            boot_id: boot_id()?,
        })
    }
    /// Compare the bound agent with what local hc and /proc report now.
    fn observe(&self, p: &Prepared, b: &HostIncarnation) -> Result<(Bound, Option<HostIncarnation>)> {
        let Some(term) = self.ctx.hc.get(&b.terminal)? else {
            return Ok((Bound::Missing, None));
        };
        let labelled = self.labelled(&term, p);
        if term.live() {
            let now = Self::incarnation(&term)?;
            let state = if labelled && now == *b {
                Bound::Bound
            } else {
                Bound::Replaced
            };
            return Ok((state, Some(now)));
        }
        let state = if labelled && term.created_ms == b.created_ms {
            Bound::Finished
        } else {
            Bound::Replaced
        };
        Ok((state, None))
    }
    fn outbox_entries(&self, task: &TaskId) -> Result<Vec<u64>> {
        let outbox = self.outbox(task);
        let mut seqs = Vec::new();
        match fs::read_dir(&outbox) {
            Ok(entries) => {
                for entry in entries {
                    if let Some(seq) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) {
                        seqs.push(seq);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        seqs.sort_unstable();
        Ok(seqs)
    }
}

fn task_id(task: &str) -> Result<TaskId> {
    TaskId::parse(task).map_err(|e| refuse("invalid_request", e.to_string()))
}

/// The usage of `role` from this host's own cache and OMP configuration.
fn host_usage(ctx: &Ctx, role: &Role) -> (Option<String>, Value) {
    let cache = ctx.root.join("usage");
    let snapshot = kit_core::usage::read_cached(&cache, ctx.now());
    let config = kit_core::usage::resolve::default_omp_config_path();
    let (resolved, usage) = kit_core::usage::resolve::evaluate_role(
        &snapshot,
        &role.harness,
        role.effective_model().as_deref(),
        config.as_deref(),
        ctx.now(),
    );
    let cached = usage.provider.is_some_and(|provider| {
        snapshot.providers.iter().any(|p| {
            p.provider == provider && p.state != kit_core::usage::QuotaProviderState::Pending
        })
    });
    let source = if usage.provider.is_none() {
        "unknown_provider"
    } else if !cached {
        "no_host_cache"
    } else {
        "host"
    };
    let value = json!({
        "status": usage.status,
        "provider": usage.provider,
        "tier": usage.tier,
        "resolved_model": resolved,
        "stale": usage.stale,
        "max_used_fraction": usage.max_used_fraction,
        "blocking_window": usage.blocking_window,
        "resets_at_ms": usage.resets_at_ms,
        "resets_in_s": usage.resets_in_s,
        "source": source,
    });
    (resolved, value)
}

/// Serve one `remote` verb to an enrolled origin. `terminal` is the caller's
/// `HC_TERMINAL_ID`; `input` reads standard input when a verb needs it.
pub fn serve(
    ctx: &Ctx,
    terminal: Option<&str>,
    args: &RemoteArgs,
    input: &mut dyn FnMut() -> Result<Vec<u8>>,
) -> Result<Value> {
    if terminal.is_some() {
        return Err(refuse(
            "remote_from_terminal",
            "remote verbs are served only to hc exec, never inside a terminal",
        ));
    }
    if !cfg!(target_os = "linux") {
        return Err(refuse(
            "remote_os_unsupported",
            "a delegate host must run Linux",
        ));
    }
    let served = Served::new(ctx, &args.origin)?;
    let core = ctx.hc.core().map_err(|e| {
        error::not_ready("hc_unavailable", format!("cannot read this core's id: {e:#}"))
    })?;
    let mut reply = match &args.verb {
        RemoteVerb::Hello => hello(&served, &core)?,
        RemoteVerb::Prepare {
            task,
            ws,
            role,
            cwd,
            title,
            handover,
        } => prepare(
            &served,
            &task_id(task)?,
            ws,
            role,
            cwd,
            title.as_deref(),
            *handover,
            &input()?,
        )?,
        RemoteVerb::Bind { task, terminal } => bind(&served, &task_id(task)?, terminal)?,
        RemoteVerb::Verify { task } => verify(&served, &task_id(task)?)?,
        RemoteVerb::Kill { task } => kill(&served, &task_id(task)?)?,
        RemoteVerb::Session { task, wait_ms } => session(&served, &task_id(task)?, *wait_ms)?,
        RemoteVerb::Drain { task, after } => drain(&served, &task_id(task)?, *after)?,
        RemoteVerb::Blob {
            task,
            seq,
            item,
            offset,
            len,
        } => blob(&served, &task_id(task)?, *seq, item, *offset, *len)?,
        RemoteVerb::Ack { task, upto } => ack(&served, &task_id(task)?, *upto)?,
        RemoteVerb::Forget { task } => forget(&served, &task_id(task)?)?,
    };
    reply["core"] = json!(core);
    Ok(reply)
}

fn hello(s: &Served<'_>, core: &CoreInfo) -> Result<Value> {
    let ctx = s.ctx;
    let mut roles = Vec::new();
    for name in &s.origin.roles {
        let Ok(role) = role::load(&ctx.paths, name) else {
            continue;
        };
        let (resolved, usage) = host_usage(ctx, &role);
        roles.push(json!({
            "name": role.name,
            "harness": role.harness,
            "model": role.effective_model(),
            "effort": role.effective_effort(),
            "resolved_model": resolved,
            "program_ok": role::program_available(&role.start[0], &ctx.path).is_ok(),
            "usage": usage,
        }));
    }
    Ok(json!({
        "protocol": PROTOCOL,
        "revision": crate::deployment::BUILD_REVISION,
        "os": std::env::consts::OS,
        "hostname": hostname(),
        "boot_id": boot_id()?,
        "core": core,
        "hc_version": ctx.hc.version().ok(),
        "enrolled": true,
        "origin": s.origin.name,
        "roles": roles,
        "cwd_roots": s.origin.cwd_roots,
    }))
}

/// The allowlisted OMP role `name`, startable here.
fn allowed_role(s: &Served<'_>, name: &str) -> Result<Role> {
    if !s.origin.roles.iter().any(|r| r == name) {
        return Err(refuse(
            "remote_role_not_allowed",
            format!("role {name} is not allowed for this origin"),
        ));
    }
    let role = role::load(&s.ctx.paths, name)
        .map_err(|e| refuse("remote_role_not_allowed", format!("role {name}: {e:#}")))?;
    if role.harness != "omp" {
        return Err(refuse(
            "remote_harness_unsupported",
            format!("role {name} uses harness {}; remote delegates run omp only", role.harness),
        ));
    }
    role::program_available(&role.start[0], &s.ctx.path).map_err(|reason| {
        refuse(
            "harness_unavailable",
            format!("role '{name}' cannot start here: {reason}"),
        )
    })?;
    Ok(role)
}

/// A canonical git checkout directory under one of the origin's roots.
fn allowed_cwd(s: &Served<'_>, cwd: &Path) -> Result<PathBuf> {
    let refused = |why: String| refuse("remote_cwd_not_allowed", why);
    let canonical = fs::canonicalize(cwd)
        .map_err(|e| refused(format!("{}: {e}", cwd.display())))?;
    if canonical != cwd || !canonical.is_dir() {
        return Err(refused(format!(
            "{} is not a canonical directory",
            cwd.display()
        )));
    }
    let under_root = s.origin.cwd_roots.iter().any(|root| {
        fs::canonicalize(root).is_ok_and(|root| canonical.starts_with(root))
    });
    if !under_root {
        return Err(refused(format!(
            "{} is outside the allowed roots",
            cwd.display()
        )));
    }
    git::toplevel(&canonical)
        .map_err(|e| refused(format!("{} is not a git checkout: {e:#}", cwd.display())))
}

#[allow(clippy::too_many_arguments)]
fn prepare(
    s: &Served<'_>,
    task: &TaskId,
    ws: &str,
    role_name: &str,
    cwd: &Path,
    title: Option<&str>,
    handover: bool,
    input: &[u8],
) -> Result<Value> {
    let ctx = s.ctx;
    let ws = WsId::parse(ws).map_err(|e| refuse("invalid_request", e.to_string()))?;
    if task.ws() != ws {
        return Err(refuse("invalid_request", "task does not belong to workstream"));
    }
    if input.len() as u64 > MAX_TEXT {
        return Err(refuse("invalid_request", "brief exceeds 1 MiB"));
    }
    let text = std::str::from_utf8(input)
        .map_err(|_| refuse("invalid_request", "brief is not UTF-8"))?;
    let role = allowed_role(s, role_name)?;
    allowed_cwd(s, cwd)?;
    let sha = sha256_hex(input);
    let _lock = s.lock(task)?;
    let dir = s.dir(task);
    if let Some(p) = read_json::<Prepared>(&dir.join("prepared.json"))? {
        if p.brief_sha256 != sha || p.handover != handover || p.role != role.name {
            return Err(refuse(
                "task_exists",
                format!("task {} was prepared with another brief", task.as_str()),
            ));
        }
        return prepare_reply(s, &p, &role);
    }
    ensure_dir_private(&dir)?;
    let session = if handover {
        None
    } else {
        Some(match role.session {
            SessionMode::Dir => {
                let session_dir = dir.join("session");
                ensure_dir_private(&session_dir)?;
                SessionRef {
                    mode: SessionMode::Dir,
                    id: None,
                    dir: Some(session_dir),
                }
            }
            SessionMode::Preset => SessionRef {
                mode: SessionMode::Preset,
                id: Some(ids::uuid_v4()?),
                dir: None,
            },
            mode => SessionRef {
                mode,
                id: None,
                dir: None,
            },
        })
    };
    let result = dir.join("result.md");
    let message = if handover {
        brief::follow_up(text, &ctx.cli(), &result)
    } else {
        brief::delegate_first(&role, text, &ctx.cli(), &result)
    };
    write_atomic(
        &dir.join("brief.md"),
        message.as_bytes(),
        SymlinkMessage::WithPath,
    )?;
    let p = Prepared {
        task: task.clone(),
        ws,
        role: role.name.clone(),
        cwd: cwd.to_owned(),
        title: title.map(str::to_owned),
        brief_sha256: sha,
        created_ms: ctx.now(),
        handover,
        session,
    };
    write_json(&dir.join("prepared.json"), &p)?;
    prepare_reply(s, &p, &role)
}

fn prepare_reply(s: &Served<'_>, p: &Prepared, role: &Role) -> Result<Value> {
    let ctx = s.ctx;
    let dir = s.dir(&p.task);
    let brief_path = dir.join("brief.md");
    let message = fs::read_to_string(&brief_path)?;
    let argv_message = brief::for_argv(message, &brief_path);
    let (resolved, usage) = host_usage(ctx, role);
    let mut reply = json!({
        "name": p.task,
        "cwd": p.cwd,
        "result": dir.join("result.md"),
        "brief": brief_path,
        "cli": ctx.cli(),
        "resolved_model": resolved,
        "usage": usage,
    });
    if p.handover {
        reply["argv"] = json!([]);
        reply["session"] = Value::Null;
        reply["send_text"] = json!(argv_message);
        reply["model"] = json!(role.effective_model());
        reply["effort"] = json!(role.effective_effort());
        return Ok(reply);
    }
    let toplevel = git::toplevel(&p.cwd)?;
    let computer_config = if role.needs_computer_config() {
        Some(ctx.paths.ensure_computer_config()?)
    } else {
        None
    };
    let session = p.session.as_ref();
    let vars = role::Vars {
        brief: &argv_message,
        session_dir: session.and_then(|s| s.dir.as_deref()),
        session_id: session.and_then(|s| s.id.as_deref()),
        repo_root: Some(&toplevel),
        cwd: &p.cwd,
        model: None,
        effort: None,
        computer_config,
    };
    // The origin may launch here only in a directory under an allowed root.
    let argv = role.expand_start(&vars, true)?;
    reply["model"] = json!(role.effective_model().or_else(|| role::model_of(&argv)));
    reply["effort"] = json!(role.effective_effort().or_else(|| role::effort_of(&argv)));
    reply["argv"] = json!(argv);
    reply["session"] = json!(p.session);
    Ok(reply)
}

/// How long `bind` waits for a just-started terminal's program to become its
/// foreground, and how often it looks.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(10);
const SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// Local `hc get` of `terminal` once its foreground has settled: right after
/// `hc run` a live terminal may report no foreground yet, or one that is not
/// its own process. Gives up at the deadline and returns what it saw last.
fn settled(s: &Served<'_>, terminal: &str) -> Result<Option<Term>> {
    let deadline = std::time::Instant::now() + SETTLE;
    loop {
        let term = s.ctx.hc.get(terminal)?;
        let unsettled = term.as_ref().is_some_and(|t| {
            t.live()
                && t.foreground
                    .as_ref()
                    .is_none_or(|f| u32::try_from(f.pid).ok() != t.pid)
        });
        if !unsettled || std::time::Instant::now() >= deadline {
            return Ok(term);
        }
        std::thread::sleep(SETTLE_POLL);
    }
}

fn bind(s: &Served<'_>, task: &TaskId, terminal: &str) -> Result<Value> {
    if terminal.contains('/') || terminal.is_empty() {
        return Err(refuse("invalid_request", "terminal must be a local address"));
    }
    let _lock = s.lock(task)?;
    let p = s.prepared(task)?;
    let mismatch = |why: &str| refuse("terminal_mismatch", format!("terminal {terminal}: {why}"));
    let term = settled(s, terminal)?.ok_or_else(|| mismatch("not found"))?;
    if !term.live() {
        return Err(mismatch("not live"));
    }
    if !s.labelled(&term, &p) {
        return Err(mismatch("labels do not match the prepared task"));
    }
    let pid = term.pid.ok_or_else(|| mismatch("no process"))?;
    let uid = fs::metadata(format!("/proc/{pid}"))
        .map_err(|e| mismatch(&format!("process {pid}: {e}")))?
        .uid();
    if uid != rustix::process::geteuid().as_raw() {
        return Err(mismatch("process belongs to another user"));
    }
    let role = role::load(&s.ctx.paths, &p.role)?;
    let program = Path::new(&role.start[0]).file_name();
    let foreground = term
        .foreground
        .as_ref()
        .map(|f| Path::new(&f.name).file_name().map(ToOwned::to_owned));
    if foreground.flatten().as_deref() != program {
        return Err(mismatch("foreground program is not the role program"));
    }
    let now = Served::incarnation(&term)?;
    let path = s.dir(task).join("binding.json");
    if let Some(existing) = s.binding(task)? {
        if existing != now {
            return Err(refuse(
                "binding_conflict",
                format!("task {} is bound to another process", task.as_str()),
            ));
        }
    } else {
        write_json(&path, &now)?;
    }
    Ok(json!({ "incarnation": now }))
}

fn bound(s: &Served<'_>, task: &TaskId) -> Result<(Prepared, HostIncarnation)> {
    let p = s.prepared(task)?;
    let b = s.binding(task)?.ok_or_else(|| {
        refuse(
            "not_bound",
            format!("task {} has no bound terminal", task.as_str()),
        )
    })?;
    Ok((p, b))
}

fn verify(s: &Served<'_>, task: &TaskId) -> Result<Value> {
    let (p, b) = bound(s, task)?;
    let (state, now) = s.observe(&p, &b)?;
    Ok(json!({ "state": state.name(), "incarnation_now": now }))
}

fn kill(s: &Served<'_>, task: &TaskId) -> Result<Value> {
    let _lock = s.lock(task)?;
    let (p, b) = bound(s, task)?;
    let hc = &s.ctx.hc;
    match s.observe(&p, &b)?.0 {
        Bound::Missing => return Ok(json!({ "gone": true })),
        Bound::Replaced => {
            return Err(refuse(
                "incarnation_mismatch",
                format!("terminal {} is no longer the bound agent", b.terminal),
            ));
        }
        Bound::Bound => {
            hc.kill(&b.terminal)?;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match hc.get(&b.terminal)? {
                    None => return Ok(json!({ "gone": true, "killed": true })),
                    Some(t) if !t.live() => break,
                    Some(_) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(200))
                    }
                    Some(_) => anyhow::bail!("terminal {} did not finish", b.terminal),
                }
            }
        }
        Bound::Finished => {}
    }
    hc.rm(&b.terminal)?;
    Ok(json!({ "gone": true, "removed": true }))
}

fn session(s: &Served<'_>, task: &TaskId, wait_ms: u64) -> Result<Value> {
    let p = s.prepared(task)?;
    let id = match &p.session {
        Some(session) if session.id.is_some() => session.id.clone(),
        Some(session) if session.mode == SessionMode::Dir => launch::discover_session(
            s.ctx,
            session,
            &p.cwd,
            0,
            &launch::SessionMatcher::None,
            &Default::default(),
            wait_ms.min(10_000),
        )
        .and_then(|found| found.id),
        _ => None,
    };
    Ok(json!({ "session_id": id }))
}

fn drain(s: &Served<'_>, task: &TaskId, after: u64) -> Result<Value> {
    s.prepared(task)?;
    let outbox = s.outbox(task);
    let mut entries = Vec::new();
    let mut size = 0usize;
    let mut more = false;
    for seq in s.outbox_entries(task)?.into_iter().filter(|seq| *seq > after) {
        let mut entry: Value = read_json(&outbox.join(seq.to_string()).join("entry.json"))?
            .context("outbox entry without metadata")?;
        let mut bytes = serde_json::to_vec(&entry)?.len() + 1;
        if entries.is_empty() && bytes > MAX_REPLY - 4096 {
            // An entry no reply can carry is listed as a stub the origin rejects
            // and acknowledges, so it never stalls the outbox.
            entry = json!({ "seq": seq, "kind": "oversized", "size": bytes - 1 });
            bytes = serde_json::to_vec(&entry)?.len() + 1;
        }
        if size + bytes > MAX_REPLY - 4096 {
            more = true;
            break;
        }
        size += bytes;
        entries.push(entry);
    }
    Ok(json!({ "entries": entries, "more": more }))
}

fn blob(s: &Served<'_>, task: &TaskId, seq: u64, item: &str, offset: u64, len: u64) -> Result<Value> {
    s.prepared(task)?;
    let valid_item = item == "result"
        || item
            .strip_prefix('a')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if !valid_item || len > MAX_CHUNK {
        return Err(refuse("invalid_request", "invalid blob item or length"));
    }
    let path = s.outbox(task).join(seq.to_string()).join(item);
    no_links(&path, SymlinkMessage::WithPath)?;
    let meta = fs::symlink_metadata(&path)
        .map_err(|_| refuse("invalid_request", format!("no blob {item} in entry {seq}")))?;
    if !meta.is_file() {
        return Err(refuse("invalid_request", "blob is not a regular file"));
    }
    let mut file = File::open(&path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let sha256: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let size = meta.len();
    let offset = offset.min(size);
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    file.take(len).read_to_end(&mut data)?;
    Ok(json!({
        "size": size,
        "sha256": sha256,
        "offset": offset,
        "data_b64": artifacts::encode_base64(&data),
        "eof": offset + data.len() as u64 >= size,
    }))
}

fn ack(s: &Served<'_>, task: &TaskId, upto: u64) -> Result<Value> {
    let _lock = s.lock(task)?;
    let outbox = s.outbox(task);
    let mut removed = 0;
    for seq in s.outbox_entries(task)?.into_iter().filter(|seq| *seq <= upto) {
        let path = outbox.join(seq.to_string());
        no_links(&path, SymlinkMessage::WithPath)?;
        fs::remove_dir_all(&path)?;
        removed += 1;
    }
    if removed > 0 {
        File::open(&outbox)?.sync_all()?;
    }
    Ok(json!({ "acked": upto, "removed": removed }))
}

fn forget(s: &Served<'_>, task: &TaskId) -> Result<Value> {
    let _lock = s.lock(task)?;
    let dir = s.dir(task);
    if !dir.exists() {
        return Ok(json!({ "forgotten": true }));
    }
    if !s.outbox_entries(task)?.is_empty() {
        return Err(refuse(
            "outbox_not_empty",
            "the task still has unacknowledged reports",
        ));
    }
    if let Some(b) = s.binding(task)? {
        let p = s.prepared(task)?;
        if s.observe(&p, &b)?.0 == Bound::Bound {
            return Err(refuse("terminal_live", "the bound agent is still running"));
        }
    }
    no_links(&dir, SymlinkMessage::WithPath)?;
    fs::remove_dir_all(&dir)?;
    Ok(json!({ "forgotten": true }))
}

/// A remote delegate is a managed delegate terminal of an enrolled origin
/// whose task is prepared and whose process is the bound incarnation. Anything
/// else is refused; it never falls back to this host's own journal.
pub fn recognize(ctx: &Ctx, terminal: &str, term: &Term) -> Result<Caller> {
    let fail = |why: String| refuse("not_a_delegate", why);
    let origin = term
        .label("coord.origin")
        .ok_or_else(|| fail("terminal has no origin".into()))?;
    let served = Served::new(ctx, origin).map_err(|e| fail(format!("{e:#}")))?;
    let task = term
        .label("coord.task")
        .ok_or_else(|| fail("terminal has no task".into()))
        .and_then(|t| TaskId::parse(t).map_err(|e| fail(e.to_string())))?;
    let (p, b) = bound(&served, &task).map_err(|e| fail(format!("{e:#}")))?;
    if b.terminal != terminal || served.observe(&p, &b)?.0 != Bound::Bound {
        return Err(fail(format!(
            "terminal {terminal} is not the bound agent of {}",
            task.as_str()
        )));
    }
    Ok(Caller::RemoteDelegate {
        terminal: terminal.to_owned(),
        task,
        origin: origin.to_owned(),
    })
}

/// What a remote delegate files: a report outcome or a note.
pub enum Filing<'a> {
    Report {
        outcome: ReportKind,
        summary: &'a str,
        result: Option<&'a Path>,
        attach: &'a [PathBuf],
        attach_ref: &'a [PathBuf],
    },
    Note(&'a str),
}

/// Durably stage a remote delegate's report or note as the next outbox
/// entry, then hint the origin through the terminal's `coord.outbox` label.
pub fn file(ctx: &Ctx, caller: &Caller, filing: Filing<'_>) -> Result<Value> {
    let Caller::RemoteDelegate {
        terminal,
        task,
        origin,
        ..
    } = caller
    else {
        return Err(refuse("not_a_delegate", "only delegates can report"));
    };
    let s = Served::new(ctx, origin)?;
    let _lock = s.lock(task)?;
    let (_, binding) = bound(&s, task)?;
    let text = match &filing {
        Filing::Note(text) => text,
        Filing::Report { summary, .. } => summary,
    };
    if text.len() > MAX_SUMMARY {
        return Err(refuse(
            "summary_too_large",
            format!("the summary or note exceeds {MAX_SUMMARY} bytes"),
        ));
    }
    let outbox = s.outbox(task);
    ensure_dir_private(&outbox)?;
    let used = artifacts::dir_bytes(&outbox);
    let counter = s.dir(task).join("outbox.seq");
    let last = read_json::<u64>(&counter)?
        .unwrap_or(0)
        .max(s.outbox_entries(task)?.last().copied().unwrap_or(0));
    let seq = last + 1;
    let tmp = tempfile::Builder::new().prefix(".tmp-").tempdir_in(&outbox)?;
    let mut entry = json!({
        "seq": seq,
        "at_ms": ctx.now(),
        "incarnation": binding,
    });
    let mut warnings = Vec::new();
    match filing {
        Filing::Note(text) => {
            entry["kind"] = json!("note");
            entry["text"] = json!(text);
        }
        Filing::Report {
            outcome,
            summary,
            result,
            attach,
            attach_ref,
        } => {
            entry["kind"] = json!(match outcome {
                ReportKind::Done => "done",
                ReportKind::Blocked => "blocked",
                ReportKind::Question => "question",
                ReportKind::Progress => "progress",
            });
            entry["summary"] = json!(summary);
            if let Some(result) = result {
                let meta = fs::symlink_metadata(result)?;
                if !meta.is_file() {
                    return Err(refuse(
                        "invalid_request",
                        "result must be a regular file, not a link",
                    ));
                }
                if meta.len() > MAX_TEXT {
                    return Err(refuse("result_too_large", "result exceeds 1 MiB"));
                }
                match artifacts::copy_capped(result, &tmp.path().join("result"), MAX_TEXT)? {
                    Ok((size, sha256)) => {
                        entry["result"] = json!({ "size": size, "sha256": sha256 })
                    }
                    Err(_) => return Err(refuse("result_too_large", "result exceeds 1 MiB")),
                }
            }
            if attach.len() + attach_ref.len() > artifacts::MAX_ATTACHMENTS_PER_REPORT {
                return Err(refuse(
                    "too_many_attachments",
                    format!(
                        "at most {} attachments are allowed per report",
                        artifacts::MAX_ATTACHMENTS_PER_REPORT
                    ),
                ));
            }
            let mut budget = MAX_OUTBOX_BYTES.saturating_sub(used);
            let mut items = Vec::new();
            for (i, raw) in attach.iter().enumerate() {
                let index = i + 1;
                let valid = artifacts::validate_local_regular_file(raw, &ctx.paths)?;
                let source = valid.canonical_file.to_string_lossy().into_owned();
                let kind = artifacts::classify_kind(&valid.label);
                let reference = |size: u64, reason: &str| {
                    json!({"index": index, "label": valid.label, "kind": kind, "mode": "ref",
                        "size": size, "source": source, "reason": reason})
                };
                if valid.bytes > artifacts::MAX_STAGE_FILE_BYTES {
                    warnings.push(format!(
                        "{} exceeds 10 MiB stage limit; recorded as reference only",
                        valid.label
                    ));
                    items.push(reference(valid.bytes, "exceeds_stage_limit"));
                    continue;
                }
                if valid.bytes > budget {
                    warnings.push(format!(
                        "{} exceeds the outbox budget; recorded as reference only",
                        valid.label
                    ));
                    items.push(reference(valid.bytes, "budget_exceeded"));
                    continue;
                }
                let target = tmp.path().join(format!("a{index}"));
                let limit = artifacts::MAX_STAGE_FILE_BYTES.min(budget);
                match artifacts::copy_capped(&valid.normalized, &target, limit)? {
                    Ok((size, sha256)) => {
                        budget -= size;
                        items.push(json!({"index": index, "label": valid.label, "kind": kind,
                            "mode": "staged", "size": size, "sha256": sha256, "source": source}));
                    }
                    Err(read) => {
                        warnings.push(format!(
                            "{} grew past staging limit while copying; recorded as reference only",
                            valid.label
                        ));
                        items.push(reference(read, "exceeds_stage_limit"));
                    }
                }
            }
            for (i, raw) in attach_ref.iter().enumerate() {
                let source = raw.to_string_lossy().into_owned();
                if source.is_empty() || source.contains('\0') {
                    return Err(refuse("invalid_request", "invalid attachment path"));
                }
                let label = raw
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "attachment".into());
                items.push(json!({"index": attach.len() + i + 1,
                    "kind": artifacts::classify_kind(&label), "label": label,
                    "mode": "ref", "source": source, "reason": "explicit_ref"}));
            }
            entry["attachments"] = json!(items);
        }
    }
    write_json(&tmp.path().join("entry.json"), &entry)?;
    File::open(tmp.path())?.sync_all()?;
    // The counter moves first: a crash before the rename only skips a number.
    write_json(&counter, &seq)?;
    let staged = tmp.keep();
    let target = outbox.join(seq.to_string());
    no_links(&target, SymlinkMessage::WithPath)?;
    if let Err(e) = fs::rename(&staged, &target) {
        let _ = fs::remove_dir_all(&staged);
        return Err(e.into());
    }
    File::open(&outbox)?.sync_all()?;
    let seq_text = seq.to_string();
    if let Err(e) = ctx.hc.label(terminal, &[("coord.outbox", &seq_text)]) {
        warnings.push(format!("could not wake the origin: {e:#}"));
    }
    Ok(json!({ "seq": seq, "warnings": warnings }))
}
