//! The delegate host: `kit-coord remote serve` answering one signed request
//! of an enrolled origin through `hc exec`, and the outbox its remote
//! delegates report into. The host is inert unless an enrolled origin calls
//! it with its pairing key; it never listens, never calls the origin back,
//! and never writes the origin's journal.
//!
//! The authentication gate is the per-pairing key. The `HC_TERMINAL_ID`
//! refusal is defence in depth only: same-UID processes on this machine and
//! trusted Herdr administration are the operator's trust boundary.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fs2::FileExt;
use kit_core::paths::{SymlinkMessage, no_links, write_atomic};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::adapter::{CoreInfo, RunSpec, RunStartedError, Term};
use super::artifacts::{self, ensure_dir_private};
use super::caller::Caller;
use super::cli::ReportKind;
use super::ids::{TaskId, WsId};
use super::kinds::{Checkout, SessionMode, SessionRef};
use super::paths::CoordPaths;
use super::remote::{
    self, Delegation, Header, HostIncarnation, MAX_BODY, MAX_CHUNK, MAX_HEADER, MAX_REPLY,
    MAX_SKEW_MS, Origin, PROTOCOL, sha256_hex,
};
use super::role::{self, Role};
use super::{Ctx, brief, error, git, ids, launch};

/// The largest brief or result a host accepts.
const MAX_TEXT: u64 = 1024 * 1024;
/// Encoded caps of what travels inline in an outbox entry.
pub const MAX_SUMMARY: usize = 8 * 1024;
pub const MAX_NOTE: usize = 16 * 1024;
pub const MAX_FIELD: usize = 1024;
pub const MAX_ENTRY: usize = 32 * 1024;
/// The bytes one task's outbox may hold: results, attachments and metadata.
const MAX_OUTBOX_BYTES: u64 = 50 * 1024 * 1024;
/// How long a seen nonce is remembered; older requests fail the clock check.
const NONCE_TTL_MS: u64 = 2 * MAX_SKEW_MS;
/// The verbs `serve` knows.
const VERBS: &[&str] = &[
    "hello", "prepare", "launch", "status", "verify", "session", "drain", "blob", "ack", "seal",
    "forget", "unpair",
];

fn refuse(code: &'static str, message: impl Into<String>) -> anyhow::Error {
    error::refused(code, message)
}
/// The encoded length of a string, measured with the serializer that stores it.
pub fn encoded_len(s: &str) -> usize {
    serde_json::to_string(s).map_or(usize::MAX, |e| e.len())
}

/// `prepared.json`: what the origin asked this host to run for a task. Its
/// identity is the whole tuple; another tuple for the same task is refused.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Prepared {
    task: TaskId,
    ws: WsId,
    role: String,
    cwd: PathBuf,
    checkout: Checkout,
    space: String,
    #[serde(default)]
    title: Option<String>,
    brief_sha256: String,
    created_ms: u64,
    #[serde(default)]
    session: Option<SessionRef>,
    exe: PathBuf,
    argv: Vec<String>,
}
/// `launch.json`: the agent this host launched for a task and its binding,
/// written before the launch reply; once present a task is never launched again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launched {
    pub incarnation: HostIncarnation,
    pub exe: PathBuf,
}
/// `sealed.json`: the last entry this task's outbox accepts.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Sealed {
    final_seq: u64,
    /// `forget` accepted the task's removal: its outbox was empty or
    /// discarded and its launch's outcome proven; a retry removes what is
    /// left.
    forgotten: bool,
}
/// `dispatched.json`: when, and in which boot of this host, a launch of the
/// task was handed to hc.
#[derive(Debug, Serialize, Deserialize)]
struct Dispatched {
    ms: u64,
    boot_id: String,
}
/// `outcome.json`: the terminal a dispatched launch without a record
/// created, as this host first saw it.
#[derive(Debug, Serialize, Deserialize)]
struct Outcome {
    pane: String,
}
/// What this host can prove of a task's launch, under the task lock.
#[derive(Debug)]
enum Dispatch {
    /// Nothing was dispatched.
    None,
    /// The launch is recorded in `launch.json`.
    Recorded,
    /// Dispatched without a record, and this local terminal of the task appeared.
    Pane(String),
    /// Dispatched in an earlier boot, and no terminal of the task exists.
    Ended,
    /// Dispatched without a record or a terminal yet: a native run may still create one.
    Unsettled,
}
impl Dispatch {
    fn name(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Recorded => "recorded",
            Self::Pane(_) => "pane",
            Self::Ended => "ended",
            Self::Unsettled => "unsettled",
        }
    }
    fn pane(&self) -> Option<&str> {
        match self {
            Self::Pane(pane) => Some(pane),
            _ => None,
        }
    }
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
fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
/// An exclusive lock on `path`, waiting up to ten seconds.
fn lock_file(path: &Path, what: &str) -> Result<File> {
    no_links(path, SymlinkMessage::WithPath)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => {
                return Err(error::not_ready("task_busy", format!("{what} is busy: {e}")));
            }
        }
    }
}

/// One enrolled origin as this host serves it.
struct Served<'a> {
    ctx: &'a Ctx,
    id: String,
    origin: Origin,
}
impl<'a> Served<'a> {
    fn new(ctx: &'a Ctx, id: &str) -> Result<Self> {
        if !remote::valid_component(id) {
            return Err(refuse("remote_not_enrolled", "invalid origin id"));
        }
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
    fn ensure_root(&self) -> Result<PathBuf> {
        self.ctx.paths.ensure()?;
        ensure_dir_private(&self.ctx.paths.dir.join("remote"))?;
        let root = self.root();
        ensure_dir_private(&root)?;
        Ok(root)
    }
    /// The task's exclusive lock, kept outside its directory so `forget` can remove that.
    fn lock(&self, task: &TaskId) -> Result<File> {
        let root = self.ensure_root()?;
        lock_file(
            &root.join(format!("{}.lock", task.as_str())),
            &format!("task {}", task.as_str()),
        )
    }
    /// Record `nonce` as seen; `false` when it was seen before (a replay).
    fn remember_nonce(&self, nonce: &str, now: u64) -> Result<bool> {
        let root = self.ensure_root()?;
        let _lock = lock_file(&root.join("nonces.lock"), "the nonce log")?;
        let path = root.join("nonces.json");
        let mut seen: BTreeMap<String, u64> = read_json(&path)?.unwrap_or_default();
        seen.retain(|_, at| now.saturating_sub(*at) < NONCE_TTL_MS);
        if seen.contains_key(nonce) {
            return Ok(false);
        }
        seen.insert(nonce.to_owned(), now);
        write_json(&path, &seen)?;
        Ok(true)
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
        Ok(self.launched(task)?.map(|l| l.incarnation))
    }
    fn launched(&self, task: &TaskId) -> Result<Option<Launched>> {
        read_json(&self.dir(task).join("launch.json"))
    }
    /// When a launch of the task was handed to hc: from then on a terminal
    /// may exist whatever the launch answered.
    fn dispatched(&self, task: &TaskId) -> Result<Option<Dispatched>> {
        read_json(&self.dir(task).join("dispatched.json"))
    }
    fn sealed(&self, task: &TaskId) -> Result<Option<Sealed>> {
        read_json(&self.dir(task).join("sealed.json"))
    }
    /// The labels the task's terminal was launched with.
    fn labelled(&self, term: &Term, p: &Prepared) -> bool {
        term.managed()
            && term.label("coord.role") == Some("delegate")
            && term.label("coord.origin") == Some(self.id.as_str())
            && term.label("coord.task") == Some(p.task.as_str())
            && term.label("coord.ws") == Some(p.ws.as_str())
    }
    /// The terminals on this host labelled for this origin's `task`: the
    /// bound incarnation, a replacement or one never bound; live ones only
    /// unless `all`.
    fn task_terms(&self, task: &TaskId, all: bool) -> Result<Vec<Term>> {
        let hc = &self.ctx.hc;
        let mut terms = Vec::new();
        for address in hc.list(all, Some(("coord.task", task.as_str())))? {
            if let Some(term) = hc.get(&address)? {
                if term.label("coord.origin") == Some(self.id.as_str()) {
                    terms.push(term);
                }
            }
        }
        Ok(terms)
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
    fn observe(
        &self,
        p: &Prepared,
        b: &HostIncarnation,
    ) -> Result<(Bound, Option<HostIncarnation>, Option<Term>)> {
        let Some(term) = self.ctx.hc.get(&b.terminal)? else {
            return Ok((Bound::Missing, None, None));
        };
        let labelled = self.labelled(&term, p);
        if term.live() {
            let now = Self::incarnation(&term)?;
            let state = if labelled && now == *b {
                Bound::Bound
            } else {
                Bound::Replaced
            };
            return Ok((state, Some(now), Some(term)));
        }
        let state = if labelled && term.created_ms == b.created_ms {
            Bound::Finished
        } else {
            Bound::Replaced
        };
        Ok((state, None, Some(term)))
    }
    /// The published outbox entries; dot names (detached or staging) are not entries.
    fn outbox_entries(&self, task: &TaskId) -> Result<Vec<u64>> {
        let mut seqs = Vec::new();
        match fs::read_dir(self.outbox(task)) {
            Ok(entries) => {
                for entry in entries {
                    let name = entry?.file_name();
                    let name = name.to_string_lossy();
                    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(seq) = name.parse() {
                            seqs.push(seq);
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        seqs.sort_unstable();
        Ok(seqs)
    }
    /// Remove acknowledged entries detached by `ack` and staging left by an
    /// interrupted filing. Holds the task lock, so nothing is mid-flight.
    fn sweep(&self, task: &TaskId) -> Result<()> {
        let outbox = self.outbox(task);
        let entries = match fs::read_dir(&outbox) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".acked-") || name.starts_with(".tmp-") {
                let path = entry.path();
                no_links(&path, SymlinkMessage::WithPath)?;
                fs::remove_dir_all(&path)?;
            }
        }
        Ok(())
    }
    /// The highest entry the origin acknowledged; `ack` records it before
    /// unpublishing those entries.
    fn acked(&self, task: &TaskId) -> Result<u64> {
        Ok(read_json::<u64>(&self.dir(task).join("acked.json"))?.unwrap_or(0))
    }
    /// The last entry this outbox published: one still listed or one
    /// acknowledged. A number a filing reserved but never published is not one.
    fn published_through(&self, task: &TaskId) -> Result<u64> {
        Ok(self
            .acked(task)?
            .max(self.outbox_entries(task)?.last().copied().unwrap_or(0)))
    }
    /// The last sequence this task's outbox has handed out.
    fn last_seq(&self, task: &TaskId) -> Result<u64> {
        Ok(read_json::<u64>(&self.dir(task).join("outbox.seq"))?
            .unwrap_or(0)
            .max(self.published_through(task)?))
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

/// What `serve` prints, and the exit code it ends with.
pub struct Answer {
    pub reply: Value,
    pub exit: i32,
}

/// Serve one signed request read from `input`: a header line, then its body.
/// `terminal` is the caller's `HC_TERMINAL_ID`. Before any action the request
/// must parse, come from an enrolled origin holding its key, carry a valid
/// MAC, name this core as destination, be recent, be new, and match its body;
/// otherwise a generic unsigned refusal is the only effect.
pub fn serve(ctx: &Ctx, terminal: Option<&str>, input: &[u8]) -> Answer {
    let plain = |code: &str, message: &str| Answer {
        reply: json!({"error": {"code": code, "message": message}}),
        exit: 3,
    };
    if terminal.is_some() {
        return plain(
            "remote_from_terminal",
            "remote requests are served only to hc exec, never inside a terminal",
        );
    }
    if !cfg!(target_os = "linux") {
        return plain("remote_os_unsupported", "a delegate host must run Linux");
    }
    let unauthenticated = || plain("remote_unauthenticated", "the request is not authenticated");
    let Some(newline) = input.iter().take(MAX_HEADER + 1).position(|b| *b == b'\n') else {
        return unauthenticated();
    };
    let (line, body) = (&input[..newline], &input[newline + 1..]);
    let Some((header, mac)) = Header::parse(line) else {
        return unauthenticated();
    };
    if !VERBS.contains(&header.verb.as_str()) {
        return unauthenticated();
    }
    let Ok(served) = Served::new(ctx, &header.origin) else {
        return unauthenticated();
    };
    let key = match remote::load_key(&remote::host_key_path(&ctx.paths, &header.origin)) {
        Ok(Some(key)) => key,
        _ => return unauthenticated(),
    };
    if !header.authentic(&key, &mac) {
        return unauthenticated();
    }
    let core = match ctx.hc.core() {
        Ok(core) => core,
        Err(_) => return plain("hc_unavailable", "this host cannot read its core id"),
    };
    if header.dest != core.id {
        return plain(
            "remote_wrong_destination",
            "the request is addressed to another core",
        );
    }
    let now = wall_ms();
    if now.abs_diff(header.ts_ms) > MAX_SKEW_MS {
        return unauthenticated();
    }
    let well_formed =
        header.nonce.len() == 32 && header.nonce.bytes().all(|b| b.is_ascii_hexdigit());
    if !well_formed || !matches!(served.remember_nonce(&header.nonce, now), Ok(true)) {
        return unauthenticated();
    }
    if body.len() > MAX_BODY
        || body.len() as u64 != header.body_len
        || sha256_hex(body) != header.body_sha256
    {
        return unauthenticated();
    }
    let result = if header.v == PROTOCOL || header.verb == "hello" {
        // Every verb acts under the origin's pairing, exclusively for
        // `unpair`, and only while the key it was authenticated with is
        // still the installed one.
        paired(ctx, &header.origin, &key, header.verb == "unpair")
            .and_then(|_pairing| dispatch(&served, &core, &header, body))
    } else {
        Err(refuse(
            "remote_version_unsupported",
            format!("this host speaks protocol {PROTOCOL}"),
        ))
    };
    let mut payload = json!({"dest": core.id, "nonce": header.nonce, "verb": header.verb});
    match result {
        Ok(value) => payload["ok"] = value,
        Err(e) => {
            let (code, _) = error::exit_of(&e);
            payload["error"] = json!({"code": code, "message": format!("{e:#}")});
        }
    }
    Answer {
        reply: remote::sign_reply(&key, &payload),
        exit: 0,
    }
}

/// Hold an origin's pairing while one of its requests acts, exclusively for
/// `unpair`, so its key cannot be removed or replaced meanwhile; a key
/// removed or replaced since the request was authenticated refuses it.
fn paired(ctx: &Ctx, origin: &str, key: &remote::Key, exclusive: bool) -> Result<File> {
    let pairing = ctx.paths.pairing_lock(origin, exclusive)?;
    match remote::load_key(&remote::host_key_path(&ctx.paths, origin)) {
        Ok(Some(now)) if now.bytes() == key.bytes() => Ok(pairing),
        _ => Err(refuse(
            "remote_unauthenticated",
            "the origin's pairing key was removed or replaced",
        )),
    }
}

fn dispatch(s: &Served<'_>, core: &CoreInfo, h: &Header, body: &[u8]) -> Result<Value> {
    let arg = |k: &str| {
        h.args
            .get(k)
            .map(String::as_str)
            .ok_or_else(|| refuse("invalid_request", format!("missing {k}")))
    };
    let num = |k: &str| {
        arg(k)?
            .parse::<u64>()
            .map_err(|_| refuse("invalid_request", format!("{k} is not a number")))
    };
    let task = || task_id(arg("task")?);
    match h.verb.as_str() {
        "hello" => hello(s, core),
        "prepare" => prepare(
            s,
            &task()?,
            arg("ws")?,
            arg("role")?,
            Path::new(arg("cwd")?),
            arg("space")?,
            h.args.get("title").map(String::as_str),
            body,
        ),
        "launch" => launch_task(s, &task()?),
        "verify" => verify(s, &task()?),
        "session" => session(s, &task()?, num("wait_ms").unwrap_or(0)),
        "drain" => drain(s, &task()?, num("after")?),
        "blob" => blob(
            s,
            &task()?,
            num("seq")?,
            arg("item")?,
            num("offset")?,
            num("len")?,
        ),
        "ack" => ack(s, &task()?, num("upto")?),
        "status" => status(s, &task()?),
        "seal" => seal(s, &task()?),
        "forget" => forget(s, &task()?, h.args.get("discard").is_some_and(|d| d == "1")),
        "unpair" => forget_key_locked(s.ctx, &s.id),
        _ => Err(refuse("invalid_request", "unknown verb")),
    }
}

/// `remote pair`: the person, on this host, installs the pairing key of an
/// origin listed in delegate.json from a file they brought here. An existing
/// key is never replaced, and only the fingerprint is shown. No `serve` verb
/// creates or replaces a key. The pairing is held exclusively throughout.
pub fn pair(ctx: &Ctx, origin: &str, key_file: &Path) -> Result<Value> {
    if !remote::valid_component(origin) {
        return Err(refuse("remote_not_enrolled", "invalid origin id"));
    }
    let _pairing = ctx.paths.pairing_lock(origin, true)?;
    Served::new(ctx, origin)?;
    let key = remote::read_pairing_file(key_file)?;
    ctx.paths.ensure()?;
    remote::store_new_key(&remote::host_key_path(&ctx.paths, origin), &key)?;
    Ok(json!({ "origin": origin, "fingerprint": key.fingerprint() }))
}

/// `remote unpair`: the person, on this host, removes an origin's pairing
/// key without the origin, for example when the origin's `machines
/// unenroll` cannot reach it. Refused like the signed `unpair` while a task
/// of the origin holds more than its seal tombstone. A key file whose
/// content is damaged (an interrupted write) is removed like any other.
pub fn unpair(ctx: &Ctx, origin: &str) -> Result<Value> {
    if !remote::valid_component(origin) {
        return Err(refuse("invalid_request", "invalid origin id"));
    }
    let _pairing = ctx.paths.pairing_lock(origin, true)?;
    if !remote::key_file_present(&remote::host_key_path(&ctx.paths, origin))? {
        return Err(refuse(
            "remote_not_enrolled",
            format!("no pairing key of origin {origin} is installed"),
        ));
    }
    forget_key_locked(ctx, origin)
}

/// Forget an origin's key once no task directory of it holds more than its
/// seal tombstone. Tombstones stay: task ids are never reused per origin, so
/// a later pairing of the same origin still honours them. The caller holds
/// the pairing exclusively, so no authenticated request acts meanwhile.
fn forget_key_locked(ctx: &Ctx, origin: &str) -> Result<Value> {
    if holds_records(&ctx.paths.dir.join("remote").join(origin))? {
        return Err(refuse(
            "remote_tasks_remain",
            "this host still holds records of the origin's tasks",
        ));
    }
    remote::remove_key(&remote::host_key_path(&ctx.paths, origin))?;
    Ok(json!({ "origin": origin, "unpaired": true }))
}
/// Whether some task directory under an origin's `root` holds more than its seal.
fn holds_records(root: &Path) -> Result<bool> {
    let tasks = match fs::read_dir(root) {
        Ok(tasks) => tasks,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    for task in tasks {
        let task = task?;
        if task.file_type()?.is_dir() {
            for record in fs::read_dir(task.path())? {
                if record?.file_name() != "sealed.json" {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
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
            "program_ok": pinned_program(&role, &ctx.path).is_ok(),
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

/// The role's program as an absolute, canonical native executable. A
/// templated, relative or missing program, or a script, cannot be pinned.
pub fn pinned_program(role: &Role, path: &[PathBuf]) -> Result<PathBuf> {
    let unpinned = |why: String| refuse("remote_program_unpinned", why);
    let program = role.start.first().context("role has no program")?;
    if program.contains('{') {
        return Err(unpinned(format!("{program} is templated")));
    }
    let raw = Path::new(program);
    let found = if raw.is_absolute() {
        raw.to_path_buf()
    } else if program.contains('/') {
        return Err(unpinned(format!("{program} is relative")));
    } else {
        kit_core::paths::find_executable(program, path)
            .ok_or_else(|| unpinned(format!("{program} is not installed")))?
    };
    let exe = fs::canonicalize(&found).map_err(|e| unpinned(format!("{program}: {e}")))?;
    let mut magic = [0; 4];
    let native = File::open(&exe)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && magic == *b"\x7fELF";
    if !native {
        return Err(unpinned(format!(
            "{} is not a native executable",
            exe.display()
        )));
    }
    Ok(exe)
}

/// The allowlisted OMP role `name`.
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
            format!(
                "role {name} uses harness {}; remote delegates run omp only",
                role.harness
            ),
        ));
    }
    Ok(role)
}

/// A canonical git checkout directory under one of the origin's roots, with
/// its checkout identity.
fn allowed_cwd(s: &Served<'_>, cwd: &Path) -> Result<(PathBuf, Checkout)> {
    let refused = |why: String| refuse("remote_cwd_not_allowed", why);
    let canonical =
        fs::canonicalize(cwd).map_err(|e| refused(format!("{}: {e}", cwd.display())))?;
    if canonical != cwd || !canonical.is_dir() {
        return Err(refused(format!(
            "{} is not a canonical directory",
            cwd.display()
        )));
    }
    let under_root = s
        .origin
        .cwd_roots
        .iter()
        .any(|root| fs::canonicalize(root).is_ok_and(|root| canonical.starts_with(root)));
    if !under_root {
        return Err(refused(format!(
            "{} is outside the allowed roots",
            cwd.display()
        )));
    }
    let (common_dir, toplevel) = git::checkout_identity(&canonical)
        .map_err(|e| refused(format!("{} is not a git checkout: {e:#}", cwd.display())))?;
    Ok((
        canonical,
        Checkout {
            toplevel,
            common_dir,
        },
    ))
}

#[allow(clippy::too_many_arguments)]
fn prepare(
    s: &Served<'_>,
    task: &TaskId,
    ws: &str,
    role_name: &str,
    cwd: &Path,
    space: &str,
    title: Option<&str>,
    input: &[u8],
) -> Result<Value> {
    let ctx = s.ctx;
    let ws = WsId::parse(ws).map_err(|e| refuse("invalid_request", e.to_string()))?;
    if task.ws() != ws {
        return Err(refuse(
            "invalid_request",
            "task does not belong to workstream",
        ));
    }
    if !remote::valid_component(space) {
        return Err(refuse("invalid_request", "invalid space id"));
    }
    if input.len() as u64 > MAX_TEXT {
        return Err(refuse("invalid_request", "brief exceeds 1 MiB"));
    }
    let text =
        std::str::from_utf8(input).map_err(|_| refuse("invalid_request", "brief is not UTF-8"))?;
    let role = allowed_role(s, role_name)?;
    let exe = pinned_program(&role, &ctx.path)?;
    let (cwd, checkout) = allowed_cwd(s, cwd)?;
    let sha = sha256_hex(input);
    let _lock = s.lock(task)?;
    // A closed task stays closed, prepared or not: its seal is permanent.
    if s.sealed(task)?.is_some() {
        return Err(refuse("task_sealed", "the task was closed"));
    }
    let dir = s.dir(task);
    if let Some(p) = read_json::<Prepared>(&dir.join("prepared.json"))? {
        if p.ws != ws
            || p.role != role.name
            || p.cwd != cwd
            || p.checkout != checkout
            || p.brief_sha256 != sha
            || p.space != space
        {
            return Err(refuse(
                "task_exists",
                format!("task {} was prepared differently", task.as_str()),
            ));
        }
        return prepare_reply(s, &p, &role);
    }
    ensure_dir_private(&dir)?;
    let session = match role.session {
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
    };
    let result = dir.join("result.md");
    let message = brief::delegate_first(&role, text, &ctx.cli(), &result);
    let brief_path = dir.join("brief.md");
    write_atomic(&brief_path, message.as_bytes(), SymlinkMessage::WithPath)?;
    let argv_message = brief::for_argv(message, &brief_path);
    let computer_config = if role.needs_computer_config() {
        Some(ctx.paths.ensure_computer_config()?)
    } else {
        None
    };
    let vars = role::Vars {
        brief: &argv_message,
        session_dir: session.dir.as_deref(),
        session_id: session.id.as_deref(),
        repo_root: Some(&checkout.toplevel),
        cwd: &cwd,
        model: None,
        effort: None,
        computer_config,
    };
    // The origin may launch here only in a directory under an allowed root.
    let mut argv = role.expand_start(&vars, true)?;
    argv[0] = exe.to_string_lossy().into_owned();
    let p = Prepared {
        task: task.clone(),
        ws,
        role: role.name.clone(),
        cwd,
        checkout,
        space: space.to_owned(),
        title: title.map(str::to_owned),
        brief_sha256: sha,
        created_ms: ctx.now(),
        session: Some(session),
        exe,
        argv,
    };
    write_json(&dir.join("prepared.json"), &p)?;
    prepare_reply(s, &p, &role)
}

/// What the origin records of a prepared task once its agent started.
fn start_reply(s: &Served<'_>, p: &Prepared) -> Value {
    json!({
        "cwd": p.cwd,
        "checkout": p.checkout,
        "exe": p.exe,
        "result": s.dir(&p.task).join("result.md"),
        "cli": s.ctx.cli(),
        "session": p.session,
    })
}

fn prepare_reply(s: &Served<'_>, p: &Prepared, role: &Role) -> Result<Value> {
    let (resolved, usage) = host_usage(s.ctx, role);
    let mut reply = start_reply(s, p);
    reply["model"] = json!(role.effective_model().or_else(|| role::model_of(&p.argv)));
    reply["effort"] = json!(role.effective_effort().or_else(|| role::effort_of(&p.argv)));
    reply["resolved_model"] = json!(resolved);
    reply["usage"] = usage;
    Ok(reply)
}

/// How long launch waits for a just-started terminal's program to become its
/// foreground, and how often it looks.
#[cfg(not(test))]
const SETTLE: Duration = Duration::from_secs(10);
#[cfg(test)]
const SETTLE: Duration = Duration::from_secs(1);
const SETTLE_POLL: Duration = Duration::from_millis(200);

/// Local `hc get` of `terminal` once its foreground has settled: right after
/// `hc run` a live terminal may report no foreground yet, or one that is not
/// its own process. Gives up at the deadline and returns what it saw last.
fn settled(s: &Served<'_>, terminal: &str) -> Result<Option<Term>> {
    let deadline = Instant::now() + SETTLE;
    loop {
        let term = s.ctx.hc.get(terminal)?;
        let unsettled = term.as_ref().is_some_and(|t| {
            t.live()
                && t.foreground
                    .as_ref()
                    .is_none_or(|f| u32::try_from(f.pid).ok() != t.pid)
        });
        if !unsettled || Instant::now() >= deadline {
            return Ok(term);
        }
        std::thread::sleep(SETTLE_POLL);
    }
}

/// The incarnation of the agent this host just launched in `terminal`: live,
/// labelled for the task, ours, its own foreground, running the pinned program.
fn bind_launched(s: &Served<'_>, p: &Prepared, terminal: &str) -> Result<HostIncarnation> {
    let mismatch = |why: &str| refuse("terminal_mismatch", format!("terminal {terminal}: {why}"));
    let term = settled(s, terminal)?.ok_or_else(|| mismatch("not found"))?;
    if !term.live() {
        return Err(mismatch("not live"));
    }
    if !s.labelled(&term, p) {
        return Err(mismatch("labels do not match the prepared task"));
    }
    let pid = term.pid.ok_or_else(|| mismatch("no process"))?;
    if term
        .foreground
        .as_ref()
        .and_then(|f| u32::try_from(f.pid).ok())
        != Some(pid)
    {
        return Err(mismatch("its foreground is not the terminal's own process"));
    }
    let uid = fs::metadata(format!("/proc/{pid}"))
        .map_err(|e| mismatch(&format!("process {pid}: {e}")))?
        .uid();
    if uid != rustix::process::geteuid().as_raw() {
        return Err(mismatch("process belongs to another user"));
    }
    let exe = fs::read_link(format!("/proc/{pid}/exe"))
        .map_err(|e| mismatch(&format!("process {pid}: {e}")))?;
    if exe != p.exe {
        return Err(mismatch(
            "it runs another executable than the pinned program",
        ));
    }
    Served::incarnation(&term)
}

/// Launch the prepared agent with local hc, bind it and record the launch
/// before replying. A recorded launch is only returned again; a terminal
/// named for the task without a record cannot be proven ours. Only a refusal
/// before hc is asked to run anything is definite: from then on every
/// failure, and every later launch without a record, is `launch_ambiguous`.
fn launch_task(s: &Served<'_>, task: &TaskId) -> Result<Value> {
    let _lock = s.lock(task)?;
    if let Some(launched) = s.launched(task)? {
        return Ok(json!({ "launch": launched }));
    }
    if s.dispatched(task)?.is_some() {
        return Err(refuse(
            "launch_ambiguous",
            format!(
                "a launch of {} was dispatched without a recorded outcome; it is never bound",
                task.as_str()
            ),
        ));
    }
    if s.sealed(task)?.is_some() {
        return Err(refuse("task_sealed", "the task was closed"));
    }
    let p = s.prepared(task)?;
    if s.task_terms(task, false)?.iter().any(|t| s.labelled(t, &p)) {
        return Err(refuse(
            "launch_ambiguous",
            format!(
                "a terminal for {} exists without a recorded launch; it is never bound",
                task.as_str()
            ),
        ));
    }
    let spec = RunSpec {
        on: None,
        name: task.as_str().into(),
        cwd: p.cwd.clone(),
        labels: vec![
            ("herdr.space".into(), p.space.clone()),
            ("coord.managed".into(), "1".into()),
            ("coord.role".into(), "delegate".into()),
            ("coord.ws".into(), p.ws.as_str().into()),
            ("coord.task".into(), task.as_str().into()),
            ("coord.origin".into(), s.id.clone()),
        ],
        argv: p.argv.clone(),
    };
    let dir = s.dir(task);
    let dispatched = Dispatched {
        ms: wall_ms(),
        boot_id: boot_id()?,
    };
    write_json(&dir.join("dispatched.json"), &dispatched)?;
    // A terminal may exist from here on: nothing is ended, nothing is refused.
    let after = |e: anyhow::Error| {
        refuse(
            "launch_ambiguous",
            format!(
                "the launch of {} may have started an agent: {e:#}; it is never bound",
                task.as_str()
            ),
        )
    };
    let terminal = match s.ctx.hc.run(&spec) {
        Ok(term) => term.address,
        Err(e) => match e.downcast_ref::<RunStartedError>() {
            Some(started) => started.address.clone(),
            None => return Err(after(e)),
        },
    };
    let launched = Launched {
        incarnation: bind_launched(s, &p, &terminal).map_err(after)?,
        exe: p.exe.clone(),
    };
    write_json(&dir.join("launch.json"), &launched).map_err(after)?;
    Ok(json!({ "launch": launched }))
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
    let (state, now, term) = s.observe(&p, &b)?;
    Ok(json!({ "state": state.name(), "incarnation_now": now, "term": term }))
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

/// Published entries after `after`, metadata only. An entry no reply can
/// carry, or one without readable metadata, is listed as a stub the origin
/// rejects and acknowledges, so nothing stalls the outbox.
fn drain(s: &Served<'_>, task: &TaskId, after: u64) -> Result<Value> {
    let _lock = s.lock(task)?;
    s.prepared(task)?;
    s.sweep(task)?;
    let outbox = s.outbox(task);
    let mut entries = Vec::new();
    let mut size = 0usize;
    let mut more = false;
    for seq in s
        .outbox_entries(task)?
        .into_iter()
        .filter(|seq| *seq > after)
    {
        let mut entry = match read_json::<Value>(&outbox.join(seq.to_string()).join("entry.json"))
        {
            Ok(Some(entry)) if entry["seq"].as_u64() == Some(seq) => entry,
            _ => json!({ "seq": seq, "kind": "corrupt" }),
        };
        let mut bytes = serde_json::to_vec(&entry)?.len() + 1;
        if entries.is_empty() && bytes > MAX_REPLY - 4096 {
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
    let sealed = s.sealed(task)?.map(|x| x.final_seq);
    Ok(json!({ "entries": entries, "more": more, "sealed": sealed }))
}

fn blob(
    s: &Served<'_>,
    task: &TaskId,
    seq: u64,
    item: &str,
    offset: u64,
    len: u64,
) -> Result<Value> {
    s.prepared(task)?;
    let valid_item = item == "result"
        || item
            .strip_prefix('a')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if !valid_item || len > MAX_CHUNK {
        return Err(refuse("invalid_request", "invalid blob item or length"));
    }
    let path = s.outbox(task).join(seq.to_string()).join(item);
    // Gone for good, unlike a transport failure: the origin keeps the report
    // without it. A link is never read through, so it is unavailable too.
    let unavailable =
        |why: &str| refuse("blob_unavailable", format!("blob {item} of entry {seq} {why}"));
    if no_links(&path, SymlinkMessage::WithPath).is_err() {
        return Err(unavailable("is not a safe regular file"));
    }
    let (mut file, meta) =
        artifacts::open_regular(&path, "blob").map_err(|e| match error::exit_of(&e).0 {
            "attachment_not_found" => unavailable("is missing"),
            "unsafe_attachment_path" => unavailable("is not a safe regular file"),
            _ => e,
        })?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let sha256 = remote::hex(&hasher.finalize());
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

/// Unpublish entries through `upto` atomically, one rename each under the
/// task lock, then delete what was detached. An interrupted ack leaves only
/// dot names, which no drain lists and the next sweep removes.
fn ack(s: &Served<'_>, task: &TaskId, upto: u64) -> Result<Value> {
    let _lock = s.lock(task)?;
    let outbox = s.outbox(task);
    let seqs: Vec<u64> = s
        .outbox_entries(task)?
        .into_iter()
        .filter(|seq| *seq <= upto)
        .collect();
    // Recorded first, so a seal never names less than the origin holds.
    let acked = s.acked(task)?;
    if let Some(&last) = seqs.last().filter(|last| **last > acked) {
        write_json(&s.dir(task).join("acked.json"), &last)?;
    }
    let mut removed = 0;
    for seq in seqs {
        let path = outbox.join(seq.to_string());
        no_links(&path, SymlinkMessage::WithPath)?;
        let suffix = remote::hex(&ids::random::<6>()?);
        fs::rename(&path, outbox.join(format!(".acked-{seq}-{suffix}")))?;
        removed += 1;
    }
    if removed > 0 {
        File::open(&outbox)?.sync_all()?;
    }
    s.sweep(task)?;
    Ok(json!({ "acked": upto, "removed": removed }))
}

/// Accept no more filings, preparations or launches for a task; the reply
/// names the last entry the outbox published or the origin acknowledged,
/// never a number a filing reserved without publishing, the launch record if
/// the agent was launched, whether a launch was dispatched and what this
/// host can prove of its outcome. Under the task lock, which a launch holds
/// from its dispatch mark to its record, so once sealed the record is final;
/// a dispatch without one may still create its terminal until its outcome
/// is proven. The seal is permanent: `forget` keeps it as the task's
/// tombstone. Idempotent.
fn seal(s: &Served<'_>, task: &TaskId) -> Result<Value> {
    let _lock = s.lock(task)?;
    let sealed = sealed_locked(s, task)?;
    let dispatch = dispatch_outcome(s, task)?;
    Ok(json!({
        "final_seq": sealed.final_seq,
        "started": started(s, task)?,
        "dispatched": s.dispatched(task)?.is_some(),
        "dispatch": dispatch.name(),
        "pane": dispatch.pane(),
    }))
}
/// The task's seal, written now if it has none. The caller holds the task lock.
fn sealed_locked(s: &Served<'_>, task: &TaskId) -> Result<Sealed> {
    if let Some(sealed) = s.sealed(task)? {
        return Ok(sealed);
    }
    let dir = s.dir(task);
    ensure_dir_private(&dir)?;
    let sealed = Sealed {
        final_seq: s.published_through(task)?,
        forgotten: false,
    };
    write_json(&dir.join("sealed.json"), &sealed)?;
    Ok(sealed)
}
/// What this host can prove of the task's launch. The launch record proves
/// it; so does a terminal labelled for this origin and task, live or
/// finished, which the native run named after the task created: it is
/// recorded the first time it is seen, so the person removing it later
/// changes nothing. With neither, a dispatch from an earlier boot ended:
/// its native run and the core that would have created the pane are gone.
/// Anything else is unsettled. The caller holds the task lock.
fn dispatch_outcome(s: &Served<'_>, task: &TaskId) -> Result<Dispatch> {
    let Some(dispatched) = s.dispatched(task)? else {
        return Ok(Dispatch::None);
    };
    if s.launched(task)?.is_some() {
        return Ok(Dispatch::Recorded);
    }
    let path = s.dir(task).join("outcome.json");
    if let Some(outcome) = read_json::<Outcome>(&path)? {
        return Ok(Dispatch::Pane(outcome.pane));
    }
    if let Some(term) = s.task_terms(task, true)?.into_iter().next() {
        let pane = term.address;
        write_json(&path, &Outcome { pane: pane.clone() })?;
        return Ok(Dispatch::Pane(pane));
    }
    Ok(if dispatched.boot_id == boot_id()? {
        Dispatch::Unsettled
    } else {
        Dispatch::Ended
    })
}
/// The recorded launch with what was prepared for it, or null.
fn started(s: &Served<'_>, task: &TaskId) -> Result<Value> {
    Ok(match s.launched(task)? {
        Some(launch) => json!({ "prepared": start_reply(s, &s.prepared(task)?), "launch": launch }),
        None => Value::Null,
    })
}

/// What the host durably recorded of a task's start, read under its lock and
/// never changed but for recording a dispatch's pane: the launch record (as
/// `seal` returns it), whether a launch was dispatched and what is proven of
/// it, and the seal. It checks neither role nor cwd.
fn status(s: &Served<'_>, task: &TaskId) -> Result<Value> {
    let _lock = s.lock(task)?;
    let dispatch = dispatch_outcome(s, task)?;
    Ok(json!({
        "started": started(s, task)?,
        "dispatched": s.dispatched(task)?.is_some(),
        "dispatch": dispatch.name(),
        "pane": dispatch.pane(),
        "sealed": s.sealed(task)?.map(|sealed| sealed.final_seq),
    }))
}

/// Remove a closed task's records once its outbox is empty (or, closed
/// without reading, discarded), the outcome of a dispatched launch is
/// proven, and no terminal of the task runs here any more, bound or not: a
/// revived or replaced agent still works in the person's pane. The task is
/// sealed first if it is not yet, and the seal stays as its tombstone, so
/// nothing is ever prepared or launched for it again. The seal records the
/// accepted removal before anything is removed, so a retry of an
/// interrupted forget needs only that no terminal of the task runs.
fn forget(s: &Served<'_>, task: &TaskId, discard: bool) -> Result<Value> {
    let _lock = s.lock(task)?;
    let seal = sealed_locked(s, task)?;
    if !seal.forgotten {
        if !discard && !s.outbox_entries(task)?.is_empty() {
            return Err(refuse(
                "outbox_not_empty",
                "the task still has unacknowledged reports",
            ));
        }
        if let Dispatch::Unsettled = dispatch_outcome(s, task)? {
            return Err(refuse(
                "dispatch_unsettled",
                format!(
                    "a launch of {} was dispatched and its outcome is not proven; its records stay until its pane appears or this host has restarted since the dispatch",
                    task.as_str()
                ),
            ));
        }
    }
    if s.task_terms(task, false)?.iter().any(Term::live) {
        return Err(refuse("terminal_live", "a terminal of the task is still running"));
    }
    let dir = s.dir(task);
    if seal.forgotten {
        // A crash after the rename, or a failed directory sync, can leave
        // the commitment visible but not yet durable: make it so first.
        File::open(dir.join("sealed.json"))?.sync_all()?;
        File::open(&dir)?.sync_all()?;
    } else {
        write_json(
            &dir.join("sealed.json"),
            &Sealed {
                final_seq: seal.final_seq,
                forgotten: true,
            },
        )?;
    }
    // The commitment is durable on every route, and alone decides from here,
    // so the removals need no order and no sync between them:
    // whichever records a crash or failed unlink leaves, the retry consults
    // none of them, and every launch stays refused by the record, the
    // dispatch mark or the seal that is left.
    no_links(&dir, SymlinkMessage::WithPath)?;
    for record in fs::read_dir(&dir)? {
        let record = record?;
        if record.file_name() == "sealed.json" {
            continue;
        }
        if record.file_type()?.is_dir() {
            fs::remove_dir_all(record.path())?;
        } else {
            fs::remove_file(record.path())?;
        }
    }
    File::open(&dir)?.sync_all()?;
    Ok(json!({ "forgotten": true }))
}

/// A remote delegate is a managed delegate terminal of an enrolled origin
/// whose task was launched here and whose process is the bound incarnation.
/// Anything else is refused; it never falls back to this host's own journal.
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

/// A field that travels inline, refused when its encoding exceeds `cap`.
fn capped(what: &str, value: &str, cap: usize) -> Result<()> {
    if encoded_len(value) > cap {
        return Err(refuse(
            if what == "summary" || what == "note" {
                "summary_too_large"
            } else {
                "entry_too_large"
            },
            format!("the {what} exceeds {cap} encoded bytes"),
        ));
    }
    Ok(())
}

/// The task's own result file, exactly as `prepare` named it in the first
/// message (`result.md` in `task_dir`): the one file inside the host's state
/// a delegate may file. `None` when `raw` names any other path, which then
/// goes through the attachment barrier like every attachment.
///
/// The file is opened once through [`artifacts::open_regular`] (final
/// component never followed, bounded open) and returned open, with its
/// size; every check is made on or bound to that descriptor: a regular file
/// owned by this user with a single link (the name cannot alias another
/// file, such as a key), and, after the open, reached without a symlink from
/// the coord directory down as that same `(dev, ino)`. Symlinks above the
/// coord directory stay inside the operator's trust boundary. A file
/// replaced during the checks is refused or its checked original is copied.
pub(super) fn designated_result(
    paths: &CoordPaths,
    task_dir: &Path,
    raw: &Path,
) -> Result<Option<(File, u64)>> {
    let designated = task_dir.join("result.md");
    let canonical = fs::canonicalize(&paths.dir)?.join(designated.strip_prefix(&paths.dir)?);
    let normalized = artifacts::lexically_normalize(raw)?;
    if normalized != designated && normalized != canonical {
        return Ok(None);
    }
    let (file, meta) = artifacts::open_regular(&designated, "result file")?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.nlink() != 1 {
        return Err(refuse(
            "unsafe_attachment_path",
            format!("refusing result path: {}", raw.display()),
        ));
    }
    let unchanged = fs::canonicalize(&designated).is_ok_and(|now| now == canonical)
        && fs::symlink_metadata(&designated).is_ok_and(|now| artifacts::same_object(&now, &meta));
    if !unchanged {
        return Err(refuse(
            "unsafe_attachment_path",
            format!(
                "refusing result file that changed while it was checked: {}",
                raw.display()
            ),
        ));
    }
    Ok(Some((file, meta.len())))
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
    if s.sealed(task)?.is_some() {
        return Err(refuse(
            "task_sealed",
            format!("task {} was closed; nothing more is accepted", task.as_str()),
        ));
    }
    let (_, binding) = bound(&s, task)?;
    match &filing {
        Filing::Note(text) => capped("note", text, MAX_NOTE)?,
        Filing::Report { summary, .. } => capped("summary", summary, MAX_SUMMARY)?,
    }
    let outbox = s.outbox(task);
    ensure_dir_private(&outbox)?;
    s.sweep(task)?;
    let used = artifacts::dir_bytes(&outbox);
    let full = |what: &str| {
        refuse(
            "outbox_full",
            format!(
                "the task's 50 MiB outbox has no room for the {what}; wait for the coordinator to read it"
            ),
        )
    };
    let mut budget = MAX_OUTBOX_BYTES
        .saturating_sub(used)
        .checked_sub(MAX_ENTRY as u64)
        .ok_or_else(|| full("entry"))?;
    let counter = s.dir(task).join("outbox.seq");
    let seq = s.last_seq(task)? + 1;
    let tmp = tempfile::Builder::new()
        .prefix(".tmp-")
        .tempdir_in(&outbox)?;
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
            if attach.len() + attach_ref.len() > artifacts::MAX_ATTACHMENTS_PER_REPORT {
                return Err(refuse(
                    "too_many_attachments",
                    format!(
                        "at most {} attachments are allowed per report",
                        artifacts::MAX_ATTACHMENTS_PER_REPORT
                    ),
                ));
            }
            if let Some(result) = result {
                // The task's own designated file, or else the same
                // protected-path barrier as attachments.
                let (mut file, bytes) = match designated_result(&ctx.paths, &s.dir(task), result)? {
                    Some(found) => found,
                    None => {
                        let valid = artifacts::validate_local_regular_file(result, &ctx.paths)?;
                        (valid.file, valid.bytes)
                    }
                };
                if bytes > MAX_TEXT {
                    return Err(refuse("result_too_large", "result exceeds 1 MiB"));
                }
                if bytes > budget {
                    return Err(full("result"));
                }
                match artifacts::copy_capped(
                    &mut file,
                    &tmp.path().join("result"),
                    MAX_TEXT.min(budget),
                )? {
                    Ok((size, sha256)) => {
                        budget -= size;
                        entry["result"] = json!({ "size": size, "sha256": sha256 });
                    }
                    Err(_) => return Err(refuse("result_too_large", "result exceeds 1 MiB")),
                }
            }
            let mut items = Vec::new();
            for (i, raw) in attach.iter().enumerate() {
                let index = i + 1;
                let mut valid = artifacts::validate_local_regular_file(raw, &ctx.paths)?;
                let source = valid.canonical_file.to_string_lossy().into_owned();
                capped("attachment label", &valid.label, MAX_FIELD)?;
                capped("attachment source", &source, MAX_FIELD)?;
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
                match artifacts::copy_capped(&mut valid.file, &target, limit)? {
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
                capped("attachment label", &label, MAX_FIELD)?;
                capped("attachment source", &source, MAX_FIELD)?;
                items.push(json!({"index": attach.len() + i + 1,
                    "kind": artifacts::classify_kind(&label), "label": label,
                    "mode": "ref", "source": source, "reason": "explicit_ref"}));
            }
            entry["attachments"] = json!(items);
        }
    }
    let encoded = serde_json::to_vec(&entry)?;
    if encoded.len() > MAX_ENTRY {
        return Err(refuse(
            "entry_too_large",
            format!("the report's metadata exceeds {MAX_ENTRY} encoded bytes"),
        ));
    }
    write_atomic(
        &tmp.path().join("entry.json"),
        &encoded,
        SymlinkMessage::WithPath,
    )?;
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
