//! Remote delegates: enrolment files, per-pairing keys, the signed envelope
//! of the host protocol, and the origin's client.
//!
//! The origin reaches an enrolled machine only through `hc exec --on
//! <core id>`. Herdr checks the remote core id on every connect, so an
//! operation addressed by the pinned core id reaches that core or fails.
//! Every request carries an HMAC over its header with the key shared by
//! exactly this origin and this host, a destination, a timestamp and a
//! nonce; every reply is signed with the same key and names the request it
//! answers. Same-UID processes on either machine and trusted Herdr
//! administration remain the operator's trust boundary.
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use hmac::{Hmac, Mac};
use kit_core::paths::{SymlinkMessage, no_links, write_atomic};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::Ctx;
use super::adapter::{Exec, MachineInfo, Term, error_kind};
use super::error;
use super::kinds::{Actor, HostRef, Kind, RemoteStart, ResType};
use super::state::{Task, TaskState};
use super::paths::CoordPaths;

pub use super::kinds::Incarnation as HostIncarnation;

/// The host protocol version both sides must speak.
pub const PROTOCOL: u64 = 5;
/// Seconds one host verb may take.
pub const EXEC_SECS: u64 = 30;
/// The largest blob chunk a host returns.
pub const MAX_CHUNK: u64 = 4 * 1024 * 1024;
/// The largest reply of a host verb other than `blob`.
pub const MAX_REPLY: usize = 1024 * 1024;
/// The largest request body, such as a brief.
pub const MAX_BODY: usize = 1024 * 1024;
/// The largest request header line.
pub const MAX_HEADER: usize = 16 * 1024;
/// How far a request's timestamp may be from the host's clock.
pub const MAX_SKEW_MS: u64 = 300_000;
/// The bytes of a pairing key.
pub const KEY_LEN: usize = 32;

type HmacSha256 = Hmac<Sha256>;

/// `<data-dir>/coord/machines.json` on the origin: the machines it may place on.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machines {
    pub machines: BTreeMap<String, Enrolled>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enrolled {
    /// The Herdr core id the machine must report; every operation is addressed by it.
    pub core_id: String,
    /// The delegate host's `kit-coord` argv on that machine.
    pub cli: Vec<String>,
}
/// `<data-dir>/coord/delegate.json` on a delegate host: the origins it serves.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
    pub origins: BTreeMap<String, Origin>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub name: String,
    pub cwd_roots: Vec<PathBuf>,
    pub roles: Vec<String>,
}

fn read_strict<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    no_links(path, SymlinkMessage::WithPath)?;
    match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("invalid {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}
impl Machines {
    pub fn path(paths: &CoordPaths) -> PathBuf {
        paths.dir.join("machines.json")
    }
    /// The enrolled machines; none when the file is absent.
    pub fn load(paths: &CoordPaths) -> Result<Self> {
        let machines: Self = read_strict(&Self::path(paths))?;
        for (name, m) in &machines.machines {
            ensure!(valid_component(name), "invalid machine name: {name}");
            ensure!(
                m.cli.first().is_some_and(|p| Path::new(p).is_absolute()),
                "machine {name}: cli must start with an absolute program path"
            );
            ensure!(valid_component(&m.core_id), "machine {name}: invalid core_id");
        }
        Ok(machines)
    }
    /// Change the map under its lock: reload it, apply `f` to the fresh
    /// map and save it atomically. Nothing else writes `machines.json`.
    pub fn update(paths: &CoordPaths, f: impl FnOnce(&mut BTreeMap<String, Enrolled>)) -> Result<()> {
        let _lock = paths.machines_lock()?;
        let mut machines = Self::load(paths)?;
        f(&mut machines.machines);
        write_atomic(
            &Self::path(paths),
            &serde_json::to_vec_pretty(&machines)?,
            SymlinkMessage::WithPath,
        )
    }
}
impl Delegation {
    pub fn path(paths: &CoordPaths) -> PathBuf {
        paths.dir.join("delegate.json")
    }
    /// The enrolled origins; none when the file is absent.
    pub fn load(paths: &CoordPaths) -> Result<Self> {
        let delegation: Self = read_strict(&Self::path(paths))?;
        for (id, o) in &delegation.origins {
            ensure!(valid_component(id), "invalid origin id: {id}");
            ensure!(
                o.cwd_roots.iter().all(|r| r.is_absolute()),
                "origin {id}: cwd_roots must be absolute"
            );
        }
        Ok(delegation)
    }
}
/// A name safe to use as one path component.
pub fn valid_component(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// A pairing key. It never appears in argv, env, the journal, logs, errors
/// or replies; at most its fingerprint does.
#[derive(Clone)]
pub struct Key([u8; KEY_LEN]);
impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Key({})", self.fingerprint())
    }
}
impl Key {
    pub fn generate() -> Result<Self> {
        let mut bytes = [0; KEY_LEN];
        getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
        Ok(Self(bytes))
    }
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Some(Self(bytes.try_into().ok()?))
    }
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
    /// The first 8 hex digits of SHA-256(key).
    pub fn fingerprint(&self) -> String {
        sha256_hex(&self.0)[..8].to_owned()
    }
    fn mac(&self, domain: &[u8], bytes: &[u8]) -> HmacSha256 {
        let mut mac = HmacSha256::new_from_slice(&self.0).expect("any key length");
        mac.update(domain);
        mac.update(bytes);
        mac
    }
    pub fn sign(&self, domain: &[u8], bytes: &[u8]) -> String {
        hex(&self.mac(domain, bytes).finalize().into_bytes())
    }
    /// Constant-time check of a hex MAC.
    pub fn verify(&self, domain: &[u8], bytes: &[u8], mac: &str) -> bool {
        unhex(mac).is_some_and(|tag| self.mac(domain, bytes).verify_slice(&tag).is_ok())
    }
}

/// The origin's key for `machine`.
pub fn origin_key_path(paths: &CoordPaths, machine: &str) -> PathBuf {
    paths.dir.join("remote-keys").join(format!("{machine}.key"))
}
/// A host's key for the origin `origin`.
pub fn host_key_path(paths: &CoordPaths, origin: &str) -> PathBuf {
    paths.dir.join("origin-keys").join(format!("{origin}.key"))
}
fn insecure(path: &Path, why: &str) -> anyhow::Error {
    error::refused(
        "remote_key_insecure",
        format!("{}: {why}; fix or remove it by hand", path.display()),
    )
}
/// A private key directory: owned by us, mode 0700, never a link. A wrong
/// mode or owner is refused, never tightened.
fn key_dir(dir: &Path, create: bool) -> Result<bool> {
    no_links(dir, SymlinkMessage::WithPath)?;
    match fs::symlink_metadata(dir) {
        Ok(m) => {
            if !m.is_dir() {
                return Err(insecure(dir, "not a directory"));
            }
            if m.mode() & 0o777 != 0o700 || m.uid() != rustix::process::geteuid().as_raw() {
                return Err(insecure(dir, "must be ours with mode 0700"));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            fs::DirBuilder::new().mode(0o700).create(dir)?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
/// The key in the regular file at `path`: ours, mode 0600, one link, never a
/// link itself; `None` when it does not exist.
fn read_key_file(path: &Path) -> Result<Option<Key>> {
    let m = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !m.is_file() || m.nlink() != 1 {
        return Err(insecure(path, "not a regular file"));
    }
    if m.mode() & 0o777 != 0o600 || m.uid() != rustix::process::geteuid().as_raw() {
        return Err(insecure(path, "must be ours with mode 0600"));
    }
    let bytes = fs::read(path)?;
    Key::from_bytes(&bytes)
        .map(Some)
        .ok_or_else(|| insecure(path, "not a key"))
}
/// The key at `path`; `None` when it does not exist.
pub fn load_key(path: &Path) -> Result<Option<Key>> {
    let dir = path.parent().context("key path has no directory")?;
    if !key_dir(dir, false)? {
        return Ok(None);
    }
    read_key_file(path)
}
/// The pairing key in a file the person made with `machines keygen` and
/// moved here, under the same rules as an installed key.
pub fn read_pairing_file(path: &Path) -> Result<Key> {
    read_key_file(path)?.ok_or_else(|| {
        error::refused(
            "invalid_request",
            format!("{}: no such pairing key file", path.display()),
        )
    })
}
/// Write `key` to a new file with mode 0600; an existing path, a link
/// included, is refused, never replaced.
fn create_key_file(path: &Path, key: &Key) -> Result<()> {
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(error::refused(
                "remote_key_exists",
                format!("{} already exists and is never replaced", path.display()),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    file.write_all(key.bytes())?;
    file.sync_all()?;
    Ok(())
}
/// Store a new key; an existing file is refused, never replaced.
pub fn store_new_key(path: &Path, key: &Key) -> Result<()> {
    let dir = path.parent().context("key path has no directory")?;
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    key_dir(dir, true)?;
    create_key_file(path, key)?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}
/// Remove an installed key.
pub fn remove_key(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    fs::File::open(path.parent().context("key path has no directory")?)?.sync_all()?;
    Ok(())
}
/// Whether a key file is at `path`: a regular file, never a link. Its
/// content is not read, so a key an interrupted write damaged stays removable.
pub fn key_file_present(path: &Path) -> Result<bool> {
    no_links(path, SymlinkMessage::WithPath)?;
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(true),
        Ok(_) => Err(insecure(path, "not a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
/// `kit-coord machines keygen`: a new random pairing key in a new file only
/// this user can read. The person moves it to the host and names it in
/// `remote pair` there and `machines enroll` here; only its fingerprint is shown.
pub fn keygen(file: &Path) -> Result<Value> {
    let key = Key::generate()?;
    create_key_file(file, &key)?;
    Ok(json!({ "file": file, "fingerprint": key.fingerprint() }))
}

/// The signed header of one request; its MAC covers exactly these fields
/// serialized in this order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub v: u64,
    pub origin: String,
    pub dest: String,
    pub verb: String,
    pub args: BTreeMap<String, String>,
    pub ts_ms: u64,
    pub nonce: String,
    pub body_len: u64,
    pub body_sha256: String,
}
const REQUEST: &[u8] = b"kit-coord request\0";
const REPLY: &[u8] = b"kit-coord reply\0";
impl Header {
    fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("serializable header")
    }
    /// The request line: the header with its MAC, then a newline.
    pub fn line(&self, key: &Key) -> Vec<u8> {
        let mut value = serde_json::to_value(self).expect("serializable header");
        value["mac"] = json!(key.sign(REQUEST, &self.canonical()));
        let mut line = serde_json::to_vec(&value).expect("serializable header");
        line.push(b'\n');
        line
    }
    /// A request line as sent: the header and its MAC. Anything malformed is `None`.
    pub fn parse(line: &[u8]) -> Option<(Header, String)> {
        let mut value: serde_json::Map<String, Value> = serde_json::from_slice(line).ok()?;
        let mac = value.remove("mac")?.as_str()?.to_owned();
        let header: Header = serde_json::from_value(Value::Object(value)).ok()?;
        Some((header, mac))
    }
    pub fn authentic(&self, key: &Key, mac: &str) -> bool {
        key.verify(REQUEST, &self.canonical(), mac)
    }
}
/// A reply signed with the pairing key: the payload is the exact JSON text the MAC covers.
pub fn sign_reply(key: &Key, payload: &Value) -> Value {
    let text = serde_json::to_string(payload).expect("serializable reply");
    let mac = key.sign(REPLY, text.as_bytes());
    json!({ "v": PROTOCOL, "payload": text, "mac": mac })
}

/// A remote terminal's operation address: the pinned core id and its local address.
pub fn qualified(core_id: &str, local: &str) -> String {
    format!("{core_id}/{local}")
}
/// The machine or core qualifier of a federated address, `None` for a local one.
pub fn qualifier_of(address: &str) -> Option<&str> {
    address.split_once('/').map(|(m, _)| m)
}
/// The machine-local part of a federated address.
pub fn local_of(address: &str) -> &str {
    address.split_once('/').map_or(address, |(_, l)| l)
}

/// A refusal a host returned: `{"error":{"code","message"}}`.
#[derive(Debug)]
pub struct HostRefusal {
    pub code: String,
    pub message: String,
}
impl std::fmt::Display for HostRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "host refused ({}): {}", self.code, self.message)
    }
}
impl std::error::Error for HostRefusal {}
/// The code of a host refusal, when `e` is one.
pub fn refusal(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<HostRefusal>().map(|r| r.code.as_str())
}

/// Codes a host refuses with that the origin passes on unchanged.
const PASSED_ON: &[&str] = &[
    "remote_from_terminal",
    "remote_not_enrolled",
    "remote_unauthenticated",
    "remote_wrong_destination",
    "remote_os_unsupported",
    "remote_role_not_allowed",
    "remote_harness_unsupported",
    "remote_cwd_not_allowed",
    "remote_program_unpinned",
    "harness_unavailable",
    "task_exists",
    "task_sealed",
    "launch_ambiguous",
    "not_prepared",
    "not_bound",
    "terminal_mismatch",
    "outbox_not_empty",
    "terminal_live",
    "dispatch_unsettled",
    "remote_tasks_remain",
    "pairing_busy",
    "invalid_request",
];
/// A host refusal as this coordinator's own refusal.
pub fn passed_on(e: anyhow::Error) -> anyhow::Error {
    let Some(r) = e.downcast_ref::<HostRefusal>() else {
        return e;
    };
    let code = PASSED_ON
        .iter()
        .find(|c| **c == r.code)
        .copied()
        .unwrap_or("remote_refused");
    error::refused(code, format!("host refused ({}): {}", r.code, r.message))
}
/// Refusals a host gives `prepare` or `launch` before it could start
/// anything; one that may have started an agent is `launch_ambiguous`.
const BEFORE_DISPATCH: &[&str] = &[
    "remote_from_terminal",
    "remote_unauthenticated",
    "remote_wrong_destination",
    "remote_os_unsupported",
    "remote_version_unsupported",
    "invalid_request",
    "remote_role_not_allowed",
    "remote_harness_unsupported",
    "remote_cwd_not_allowed",
    "remote_program_unpinned",
    "task_exists",
    "task_sealed",
    "not_prepared",
];
/// Whether `e` is a host refusal of a start request given before anything
/// could launch. It decides nothing alone: a task is closed for a failed
/// start only once a `seal` reply shows no launch.
pub fn before_dispatch(e: &anyhow::Error) -> bool {
    refusal(e).is_some_and(|code| BEFORE_DISPATCH.contains(&code))
}

/// What the origin knows about the machines added to its core.
#[derive(Clone, Debug, Default)]
pub struct Reach {
    pub machines: BTreeMap<String, MachineInfo>,
}
impl Reach {
    pub fn read(ctx: &Ctx) -> Result<Self> {
        Ok(Self {
            machines: ctx
                .hc
                .machines()?
                .into_iter()
                .map(|m| (m.name.clone(), m))
                .collect(),
        })
    }
    /// `connected` when the machine is connected and reports the pinned
    /// core; otherwise why it cannot be trusted now.
    pub fn state(&self, machine: &str, core_id: &str) -> &'static str {
        match self.machines.get(machine) {
            Some(m) if m.state == "connected" && m.id.as_deref() == Some(core_id) => "connected",
            Some(m) if m.state == "connected" => "identity_mismatch",
            _ => "unreachable",
        }
    }
}

/// A pinned, connected delegate host and the origin speaking to it.
#[derive(Clone)]
pub struct Host {
    pub machine: String,
    pub core_id: String,
    pub origin: String,
    cli: Vec<String>,
    key: Arc<Key>,
    exec: Arc<dyn Exec>,
}
impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("machine", &self.machine)
            .field("core_id", &self.core_id)
            .finish()
    }
}
fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
impl Host {
    pub fn host_ref(&self) -> HostRef {
        HostRef {
            machine: self.machine.clone(),
            core_id: self.core_id.clone(),
        }
    }
    /// The operation address of a terminal on this host.
    pub fn address(&self, local: &str) -> String {
        qualified(&self.core_id, local)
    }
    /// The enrolled, connected machine reporting its pinned core id. An
    /// unknown state is refused, never treated as local or as gone.
    pub fn pin(ctx: &Ctx, machine: &str) -> Result<Host> {
        let machines = Machines::load(&ctx.paths)?;
        let enrolled = machines.machines.get(machine).ok_or_else(|| {
            error::refused(
                "remote_not_enrolled",
                format!("machine {machine} is not enrolled in machines.json"),
            )
        })?;
        let reach = Reach::read(ctx).map_err(|e| {
            error::refused(
                "remote_unreachable",
                format!("cannot list Herdr machines: {e:#}"),
            )
        })?;
        Self::pinned(ctx, machine, enrolled, &reach)
    }
    /// The pinned host of a remote task: its machine must still be pinned to
    /// the core the task ran on.
    pub fn of_task(ctx: &Ctx, host: &HostRef) -> Result<Host> {
        let pinned = Self::pin(ctx, &host.machine)?;
        if pinned.core_id != host.core_id {
            return Err(error::refused(
                "remote_identity_mismatch",
                format!("{} is now pinned to another core", host.machine),
            ));
        }
        Ok(pinned)
    }
    /// [`Host::pin`] against machine states already read.
    pub fn pinned(ctx: &Ctx, machine: &str, enrolled: &Enrolled, reach: &Reach) -> Result<Host> {
        match reach.state(machine, &enrolled.core_id) {
            "connected" => {}
            "identity_mismatch" => {
                return Err(error::refused(
                    "remote_identity_mismatch",
                    format!("machine {machine} does not report its pinned core id"),
                ));
            }
            _ => {
                return Err(error::refused(
                    "remote_unreachable",
                    format!("machine {machine} is not connected"),
                ));
            }
        }
        let key = load_key(&origin_key_path(&ctx.paths, machine))?.ok_or_else(|| {
            error::refused(
                "remote_not_enrolled",
                format!("machine {machine} has no pairing key; enroll it"),
            )
        })?;
        let origin = ctx.hc.core().map_err(|e| {
            error::not_ready(
                "hc_unavailable",
                format!("cannot read this core's id: {e:#}"),
            )
        })?;
        Ok(Host {
            machine: machine.to_owned(),
            core_id: enrolled.core_id.clone(),
            origin: origin.id,
            cli: enrolled.cli.clone(),
            key: Arc::new(key),
            exec: ctx.hc.executor(),
        })
    }
    /// The machine's launch authority: its pairing lock held shared while it
    /// is still enrolled under this core id with the key this host signs
    /// with. Only its holder prepares or launches an agent or records what a
    /// launch produced; an unenrolment or a close that cannot seal the host
    /// revokes it by taking the lock exclusively.
    pub fn authority(&self, paths: &CoordPaths) -> Result<fs::File> {
        let pairing = paths.pairing_lock(&self.machine, false)?;
        let enrolled = Machines::load(paths)?
            .machines
            .get(&self.machine)
            .is_some_and(|m| m.core_id == self.core_id);
        let keyed = matches!(
            load_key(&origin_key_path(paths, &self.machine)),
            Ok(Some(key)) if key.bytes() == self.key.bytes()
        );
        if !enrolled || !keyed {
            return Err(error::refused(
                "remote_not_enrolled",
                format!("machine {} was unenrolled or re-paired", self.machine),
            ));
        }
        Ok(pairing)
    }
    /// Run `verb` on the host with `args` and an optional body, and return the
    /// verified reply. The request is addressed by the pinned core id and
    /// signed; anything but a reply signed by the same key for this very
    /// request and destination is an error. A host refusal is a [`HostRefusal`].
    pub fn call(&self, verb: &str, args: &[(&str, String)], body: Option<&[u8]>) -> Result<Value> {
        let body = body.unwrap_or_default();
        ensure!(body.len() <= MAX_BODY, "request body exceeds 1 MiB");
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
        let header = Header {
            v: PROTOCOL,
            origin: self.origin.clone(),
            dest: self.core_id.clone(),
            verb: verb.to_owned(),
            args: args
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
            ts_ms: wall_ms(),
            nonce: hex(&nonce),
            body_len: body.len() as u64,
            body_sha256: sha256_hex(body),
        };
        let mut input = header.line(&self.key);
        input.extend_from_slice(body);
        let mut argv = self.cli.clone();
        argv.extend(["remote".to_owned(), "serve".to_owned()]);
        let reply = self
            .exec
            .exec(&self.core_id, &argv, Some(&input), EXEC_SECS)
            .map_err(|e| match error_kind(&e) {
                Some("unavailable" | "machine_unknown") => error::refused(
                    "remote_unreachable",
                    format!("{} ({}) is unavailable: {e:#}", self.machine, self.core_id),
                ),
                _ => e,
            })?;
        if reply.timed_out {
            anyhow::bail!("remote {verb} timed out on {}", self.machine);
        }
        ensure!(
            !reply.truncated,
            "remote {verb} reply from {} was truncated",
            self.machine
        );
        let outer: Value = serde_json::from_slice(&reply.stdout).with_context(|| {
            format!(
                "invalid remote {verb} reply from {} (exit {:?}): {}",
                self.machine,
                reply.code,
                String::from_utf8_lossy(&reply.stderr).trim()
            )
        })?;
        let (Some(payload), Some(mac)) = (outer["payload"].as_str(), outer["mac"].as_str()) else {
            // Only the authentication gate answers unsigned; it never acted.
            let code = outer.pointer("/error/code").and_then(Value::as_str);
            return match code {
                Some(
                    code @ ("remote_unauthenticated"
                    | "remote_wrong_destination"
                    | "remote_from_terminal"
                    | "remote_os_unsupported"),
                ) => Err(HostRefusal {
                    code: code.to_owned(),
                    message: format!("{} refused the request", self.machine),
                }
                .into()),
                _ => Err(anyhow::anyhow!(
                    "unauthenticated remote {verb} reply from {}",
                    self.machine
                )),
            };
        };
        if !self.key.verify(REPLY, payload.as_bytes(), mac) {
            anyhow::bail!("remote {verb} reply from {} is not signed by its key", self.machine);
        }
        let value: Value = serde_json::from_str(payload)?;
        if value["dest"].as_str() != Some(self.core_id.as_str())
            || value["nonce"].as_str() != Some(header.nonce.as_str())
            || value["verb"].as_str() != Some(verb)
        {
            return Err(error::refused(
                "remote_identity_mismatch",
                format!("{} answered another request or from another core", self.machine),
            ));
        }
        if let Some(err) = value.get("error").filter(|e| !e.is_null()) {
            return Err(HostRefusal {
                code: err["code"].as_str().unwrap_or("operation_failed").to_owned(),
                message: err["message"].as_str().unwrap_or_default().to_owned(),
            }
            .into());
        }
        Ok(value["ok"].clone())
    }
    /// A typed reply.
    pub fn call_as<T: DeserializeOwned>(
        &self,
        verb: &str,
        args: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<T> {
        serde_json::from_value(self.call(verb, args, body)?)
            .with_context(|| format!("unexpected remote {verb} reply from {}", self.machine))
    }
    /// The state of the task's bound agent on the host.
    pub fn verify(&self, task: &str) -> Result<Verified> {
        self.call_as("verify", &task_arg(task), None)
    }
    /// `hello`, refusing a host that speaks another protocol. A host that
    /// cannot authenticate this origin has not enrolled it.
    pub fn hello(&self) -> Result<Hello> {
        let value = self.call("hello", &[], None).map_err(|e| {
            if refusal(&e) == Some("remote_unauthenticated") {
                error::refused(
                    "remote_not_enrolled",
                    format!("{} does not accept this coordinator's key", self.machine),
                )
            } else {
                e
            }
        })?;
        if value["protocol"].as_u64() != Some(PROTOCOL) {
            return Err(error::refused(
                "remote_version_unsupported",
                format!(
                    "{} speaks protocol {} (revision {}); this coordinator speaks {PROTOCOL}",
                    self.machine, value["protocol"], value["revision"]
                ),
            ));
        }
        serde_json::from_value(value)
            .with_context(|| format!("unexpected hello reply from {}", self.machine))
    }
}
pub fn task_arg(task: &str) -> Vec<(&'static str, String)> {
    vec![("task", task.to_owned())]
}

/// The host's `verify` reply.
#[derive(Clone, Debug, Deserialize)]
pub struct Verified {
    pub state: String,
    pub incarnation_now: Option<HostIncarnation>,
    /// The bound terminal as the host's own hc reports it.
    #[serde(default)]
    pub term: Option<Term>,
}
impl Verified {
    /// Whether the agent the origin bound for a task is the live one.
    pub fn bound_to(&self, binding: &RemoteStart) -> bool {
        self.state == "bound" && self.incarnation_now.as_ref() == Some(&binding.incarnation)
    }
}

/// The host's `hello` reply.
#[derive(Clone, Debug, Deserialize)]
pub struct Hello {
    pub roles: Vec<HelloRole>,
    pub cwd_roots: Vec<PathBuf>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct HelloRole {
    pub name: String,
    pub harness: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub program_ok: bool,
    pub usage: Value,
}

/// `kit-coord machines enroll`: pair this coordinator with a machine whose
/// host operator listed this origin in its `delegate.json` and installed the
/// pairing key from `key_file` with `remote pair`. The key is installed here
/// only if absent, and the pairing is proven by a signed `hello` to the
/// pinned core before `machines.json` names the machine; on any failure the
/// key installed here is removed again and nothing is written.
pub fn enroll(
    ctx: &Ctx,
    machine: &str,
    host_cli: &Path,
    host_data_dir: &Path,
    key_file: &Path,
) -> Result<Value> {
    if !valid_component(machine) {
        return Err(error::refused("invalid_request", "invalid machine name"));
    }
    let plain = |p: &Path| p.is_absolute() && !p.components().any(|c| c == Component::ParentDir);
    if !plain(host_cli) || !plain(host_data_dir) {
        return Err(error::refused(
            "invalid_request",
            "--host-cli and --host-data-dir must be absolute paths on the host",
        ));
    }
    // Held for the whole enrolment, its rollback included, so an
    // unenrolment of the same alias never interleaves with it.
    let _pairing = ctx.paths.pairing_lock(machine, true)?;
    if Machines::load(&ctx.paths)?.machines.contains_key(machine) {
        return Err(error::refused(
            "remote_key_exists",
            format!("{machine} is already enrolled; unenroll it first"),
        ));
    }
    let path = origin_key_path(&ctx.paths, machine);
    if key_file_present(&path)? {
        return Err(leftover_key("remote_key_exists", machine));
    }
    let reach = Reach::read(ctx).map_err(|e| {
        error::refused("remote_unreachable", format!("cannot list Herdr machines: {e:#}"))
    })?;
    let info = reach
        .machines
        .get(machine)
        .filter(|m| m.state == "connected")
        .ok_or_else(|| {
            error::refused(
                "remote_unreachable",
                format!("machine {machine} is not connected"),
            )
        })?;
    let core_id = info
        .id
        .clone()
        .filter(|id| valid_component(id))
        .ok_or_else(|| error::refused("remote_unreachable", "machine reports no core id"))?;
    let origin = ctx.hc.core()?.id;
    let key = read_pairing_file(key_file)?;
    ctx.paths.ensure()?;
    store_new_key(&path, &key)?;
    let enrolled = Enrolled {
        core_id: core_id.clone(),
        cli: vec![
            host_cli.to_string_lossy().into_owned(),
            "--data-dir".into(),
            host_data_dir.to_string_lossy().into_owned(),
        ],
    };
    let paired = Host::pinned(ctx, machine, &enrolled, &reach)
        .and_then(|host| host.hello())
        .and_then(|_| {
            Machines::update(&ctx.paths, |machines| {
                machines.insert(machine.to_owned(), enrolled.clone());
            })
        });
    if let Err(e) = paired {
        let _ = remove_key(&path);
        let (code, exit) = error::exit_of(&e);
        let mut pair = enrolled.cli;
        pair.extend(["remote", "pair", "--origin", &origin, "--key-file"].map(str::to_owned));
        pair.push(key_file.to_string_lossy().into_owned());
        return Err(error::CoordError {
            code,
            message: format!(
                "{e:#}; {machine} must hold the same pairing key: copy the key file there and run `{}`",
                super::shell_join(&pair)
            ),
            exit,
        }
        .into());
    }
    Ok(json!({
        "machine": machine,
        "core_id": core_id,
        "fingerprint": key.fingerprint(),
    }))
}

/// The refusal for an alias whose pairing key outlived its entry in
/// `machines.json`: an enrolment or unenrolment was interrupted.
fn leftover_key(code: &'static str, machine: &str) -> anyhow::Error {
    error::refused(
        code,
        format!(
            "{machine} is not enrolled in machines.json but its pairing key remains from an interrupted enrolment or unenrolment; run `kit-coord machines unenroll {machine} --local-only`"
        ),
    )
}

/// `kit-coord machines unenroll`: the host forgets this origin's key on a
/// signed request once it holds no more than the seal tombstones of its
/// tasks, then this coordinator gives up the host cleanup still pending for
/// the machine's tasks (what the host holds stays there), removes its own
/// key and, last, the machine's entry. With `local_only` the host is not
/// contacted: the explicit recovery when it already forgot the key (an
/// earlier reply was lost) or cannot be reached; it also finishes an alias
/// whose entry is gone but whose key remains. Every task pinned to the
/// machine must be closed first, and every launch issued for one settled
/// by a host seal: the key and the enrolment are the only way left to seal
/// it. The machine's pairing is held exclusively
/// throughout, which revokes its launch authority: no start or recovery on
/// it acts meanwhile. Each step is durable before the next, and a retry of
/// the same or the named command finishes the job from any prefix.
pub fn unenroll(ctx: &Ctx, actor: &Actor, machine: &str, local_only: bool) -> Result<Value> {
    let not_enrolled = || {
        error::refused(
            "remote_not_enrolled",
            format!("machine {machine} is not enrolled in machines.json"),
        )
    };
    if !valid_component(machine) {
        return Err(not_enrolled());
    }
    let _pairing = ctx.paths.pairing_lock(machine, true)?;
    let listed = Machines::load(&ctx.paths)?.machines.contains_key(machine);
    let key = origin_key_path(&ctx.paths, machine);
    let keyed = key_file_present(&key)?;
    if !listed && !keyed {
        return Err(not_enrolled());
    }
    if !listed && !local_only {
        return Err(leftover_key("remote_not_enrolled", machine));
    }
    let on_machine = |t: &&Task| t.host.as_ref().is_some_and(|h| h.machine == machine);
    let j = ctx.journal()?;
    let state = j.read_state()?;
    let open: Vec<&str> = state
        .tasks
        .values()
        .filter(on_machine)
        .filter(|t| t.state != TaskState::Closed)
        .map(|t| t.id.as_str())
        .collect();
    if !open.is_empty() {
        return Err(error::refused(
            "remote_tasks_remain",
            format!("tasks on {machine} are not closed: {}", open.join(", ")),
        ));
    }
    let unresolved = state
        .tasks
        .values()
        .filter(on_machine)
        .filter(|t| t.launch_unresolved);
    let (ambiguous, issued): (Vec<&Task>, Vec<&Task>) =
        unresolved.partition(|t| t.remote_ambiguous.is_some());
    let mut why: Vec<String> = ambiguous
        .iter()
        .map(|t| unproven_dispatch(t.id.as_str(), machine))
        .collect();
    if !issued.is_empty() {
        let ids: Vec<&str> = issued.iter().map(|t| t.id.as_str()).collect();
        why.push(format!(
            "a launch of {} may still run on {machine}: it was issued before the start was interrupted; reconnect {machine} so the watcher seals it, then retry",
            ids.join(", ")
        ));
    }
    if !why.is_empty() {
        return Err(error::refused("launch_unresolved", why.join("; ")));
    }
    if !local_only {
        let lost = |why: String, origin: &str| {
            error::refused(
                "remote_unauthenticated",
                format!(
                    "{why}. Run `kit-coord machines unenroll {machine} --local-only` here; if {machine} still holds the key, run `kit-coord remote unpair --origin {origin}` there"
                ),
            )
        };
        if !keyed {
            return Err(lost(
                format!("this coordinator's key for {machine} is gone: an earlier unenroll was interrupted"),
                &ctx.hc.core()?.id,
            ));
        }
        let host = Host::pin(ctx, machine)?;
        host.call("unpair", &[], None).map_err(|e| {
            if refusal(&e) != Some("remote_unauthenticated") {
                return passed_on(e);
            }
            lost(
                format!("{machine} does not accept this coordinator's key; it forgot it already if an earlier unenroll lost its reply"),
                &host.origin,
            )
        })?;
    }
    let mut lock = j.lock()?;
    let state = lock.state();
    let pending: Vec<&Task> = state
        .tasks
        .values()
        .filter(on_machine)
        .filter(|t| t.remote_cleanup.is_some())
        .collect();
    let entry = |t: &Task, kind: Kind| (Some(t.ws.clone()), Some(t.id.clone()), kind);
    // Nothing can verify or release a tab once its machine is gone: the pane
    // is the person's. Releases come first, so any durable prefix leaves the
    // cleanup pending for a retry.
    let mut items = Vec::new();
    for t in &pending {
        for tab in state.resources.iter().filter(|r| {
            r.task.as_ref() == Some(&t.id) && r.r.r#type == ResType::Tab && r.owned && !r.released
        }) {
            let kind = Kind::ResReleased {
                r#type: ResType::Tab,
                name: tab.r.name.clone(),
                note: Some(format!("{machine} was unenrolled; the pane is the person's")),
            };
            items.push(entry(t, kind));
        }
    }
    let summary = format!("{machine} was unenrolled; any records it holds stay there");
    for t in &pending {
        let kind = Kind::TaskRemoteCleanup {
            pending: false,
            summary: summary.clone(),
        };
        items.push(entry(t, kind));
    }
    lock.append(actor, ctx.now(), items)?;
    drop(lock);
    // The key goes before the alias: while the alias is listed a retry finds
    // it, and once it is gone `--local-only` still finds the key.
    if keyed {
        remove_key(&key)?;
    }
    if listed {
        Machines::update(&ctx.paths, |machines| {
            machines.remove(machine);
        })?;
    }
    Ok(json!({ "machine": machine, "unenrolled": true }))
}

/// Why a launch of `task` dispatched on `machine` without proof of its
/// outcome keeps it: its native run may still create the pane.
pub fn unproven_dispatch(task: &str, machine: &str) -> String {
    format!(
        "the launch of {task} on {machine} was dispatched without proof of its outcome; Kit keeps it until its pane appears on {machine} (then it is recorded and retained until you end it) or {machine} has restarted; reconnect {machine} and retry"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrolment_files_are_strict_and_optional() {
        let dir = tempfile::tempdir().unwrap();
        let paths = CoordPaths::new(dir.path());
        paths.ensure().unwrap();
        assert!(Machines::load(&paths).unwrap().machines.is_empty());
        assert!(Delegation::load(&paths).unwrap().origins.is_empty());
        fs::write(
            Machines::path(&paths),
            r#"{"machines":{"host-b":{"core_id":"c0ffee","cli":["/path/to/kit-coord"],"extra":1}}}"#,
        )
        .unwrap();
        assert!(Machines::load(&paths).is_err());
        fs::write(
            Machines::path(&paths),
            r#"{"machines":{"host-b":{"core_id":"c0ffee","cli":["kit-coord"]}}}"#,
        )
        .unwrap();
        assert!(Machines::load(&paths).is_err());
        fs::write(
            Delegation::path(&paths),
            r#"{"origins":{"../x":{"name":"a","cwd_roots":["/path/to/repo"],"roles":[]}}}"#,
        )
        .unwrap();
        assert!(Delegation::load(&paths).is_err());
    }

    #[test]
    fn keys_refuse_loose_modes_and_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys").join("m.key");
        assert!(load_key(&path).unwrap().is_none());
        let key = Key::generate().unwrap();
        store_new_key(&path, &key).unwrap();
        assert_eq!(load_key(&path).unwrap().unwrap().fingerprint(), key.fingerprint());
        assert_eq!(
            error::exit_of(&store_new_key(&path, &key).unwrap_err()).0,
            "remote_key_exists"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(
            error::exit_of(&load_key(&path).unwrap_err()).0,
            "remote_key_insecure"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            error::exit_of(&load_key(&path).unwrap_err()).0,
            "remote_key_insecure"
        );
        assert!(format!("{key:?}").len() < 20);
    }

    #[test]
    fn headers_sign_and_verify_exactly() {
        let key = Key::generate().unwrap();
        let header = Header {
            v: PROTOCOL,
            origin: "a".into(),
            dest: "b".into(),
            verb: "hello".into(),
            args: BTreeMap::from([("task".into(), "x".into())]),
            ts_ms: 1,
            nonce: "00".into(),
            body_len: 0,
            body_sha256: sha256_hex(b""),
        };
        let line = header.line(&key);
        let (parsed, mac) = Header::parse(line.trim_ascii_end()).unwrap();
        assert_eq!(parsed, header);
        assert!(parsed.authentic(&key, &mac));
        assert!(!parsed.authentic(&Key::generate().unwrap(), &mac));
        let mut forged = parsed.clone();
        forged.dest = "c".into();
        assert!(!forged.authentic(&key, &mac));
        assert!(Header::parse(br#"{"v":2,"mac":"00","extra":1}"#).is_none());
    }
}
