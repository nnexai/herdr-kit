//! Remote delegates: enrolment files, the host protocol's shared types, and
//! the origin's client. The origin reaches an enrolled machine only through
//! `hc exec --on <machine>` over Herdr's authenticated machine link, and
//! trusts a reply only from the core id the machine is pinned to.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use kit_core::paths::{SymlinkMessage, no_links};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Ctx;
use super::adapter::{Exec, MachineInfo, error_kind};
use super::error;
use super::kinds::{HostRef, Incarnation};
use super::paths::CoordPaths;
use super::state::Task;

/// The host protocol version both sides must speak.
pub const PROTOCOL: u64 = 1;
/// Seconds one host verb may take.
pub const EXEC_SECS: u64 = 30;
/// The largest blob chunk a host returns.
pub const MAX_CHUNK: u64 = 4 * 1024 * 1024;
/// The largest reply of a host verb other than `blob`.
pub const MAX_REPLY: usize = 1024 * 1024;

/// `<data-dir>/coord/machines.json` on the origin: the machines it may place on.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machines {
    pub machines: BTreeMap<String, Enrolled>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enrolled {
    /// The Herdr core id the machine must report.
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
            ensure!(
                !name.is_empty() && !name.contains('/'),
                "invalid machine name: {name}"
            );
            ensure!(
                m.cli.first().is_some_and(|p| Path::new(p).is_absolute()),
                "machine {name}: cli must start with an absolute program path"
            );
            ensure!(!m.core_id.is_empty(), "machine {name}: core_id is empty");
        }
        Ok(machines)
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

/// A process on a delegate host: its local terminal, pid, terminal creation
/// time, process start time and host boot. Equal values prove it is the same
/// process; created_ms and labels alone survive a host reboot and do not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIncarnation {
    pub terminal: String,
    pub pid: u32,
    pub created_ms: u64,
    pub starttime: u64,
    pub boot_id: String,
}
impl HostIncarnation {
    /// Whether this is the agent the origin journaled for `task` on `machine`.
    pub fn is_of(&self, task: &Task, machine: &str) -> bool {
        task.terminal.as_deref() == Some(format!("{machine}/{}", self.terminal).as_str())
            && task.pid == Some(self.pid)
            && task.created_ms == Some(self.created_ms)
            && task.remote.as_ref().is_some_and(|r| {
                r.incarnation
                    == Incarnation {
                        starttime: self.starttime,
                        boot_id: self.boot_id.clone(),
                    }
            })
    }
}

/// The machine of a federated address `machine/local`.
pub fn machine_of(address: &str) -> Option<&str> {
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
    "remote_os_unsupported",
    "remote_role_not_allowed",
    "remote_harness_unsupported",
    "remote_cwd_not_allowed",
    "harness_unavailable",
    "task_exists",
    "not_prepared",
    "not_bound",
    "binding_conflict",
    "terminal_mismatch",
    "incarnation_mismatch",
    "outbox_not_empty",
    "terminal_live",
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
            Some(_) => "unreachable",
            None => "unreachable",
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
impl Host {
    pub fn host_ref(&self) -> HostRef {
        HostRef {
            machine: self.machine.clone(),
            core_id: self.core_id.clone(),
        }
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
            exec: ctx.hc.executor(),
        })
    }
    /// Run `kit-coord remote <verb>` there and return its reply. Anything but a
    /// complete reply from the pinned core is an error; a host refusal is a
    /// [`HostRefusal`].
    pub fn call(&self, verb: &str, args: &[String], input: Option<&[u8]>) -> Result<Value> {
        let mut argv = self.cli.clone();
        argv.extend(
            ["remote", verb, "--origin", &self.origin, "--json"]
                .iter()
                .map(|s| (*s).to_owned()),
        );
        argv.extend(args.iter().cloned());
        let reply = self
            .exec
            .exec(&self.machine, &argv, input, EXEC_SECS)
            .map_err(|e| match error_kind(&e) {
                Some("unavailable" | "machine_unknown") => error::refused(
                    "remote_unreachable",
                    format!("machine {} is unavailable: {e:#}", self.machine),
                ),
                _ => e,
            })?;
        if reply.timed_out {
            return Err(error::refused(
                "remote_unreachable",
                format!("remote {verb} timed out on {}", self.machine),
            ));
        }
        ensure!(
            !reply.truncated,
            "remote {verb} reply from {} was truncated",
            self.machine
        );
        let value: Value = serde_json::from_slice(&reply.stdout).with_context(|| {
            format!(
                "invalid remote {verb} reply from {} (exit {:?}): {}",
                self.machine,
                reply.code,
                String::from_utf8_lossy(&reply.stderr)
            )
        })?;
        if let Some(err) = value.get("error") {
            return Err(HostRefusal {
                code: err["code"].as_str().unwrap_or("operation_failed").to_owned(),
                message: err["message"].as_str().unwrap_or_default().to_owned(),
            }
            .into());
        }
        if value.pointer("/core/id").and_then(Value::as_str) != Some(self.core_id.as_str()) {
            return Err(error::refused(
                "remote_identity_mismatch",
                format!("{} replied from another core", self.machine),
            ));
        }
        Ok(value)
    }
    /// A typed reply.
    pub fn call_as<T: DeserializeOwned>(
        &self,
        verb: &str,
        args: &[String],
        input: Option<&[u8]>,
    ) -> Result<T> {
        serde_json::from_value(self.call(verb, args, input)?)
            .with_context(|| format!("unexpected remote {verb} reply from {}", self.machine))
    }
    /// The state of the task's bound agent on the host.
    pub fn verify(&self, task: &str) -> Result<Verified> {
        self.call_as("verify", &task_arg(task), None)
    }
}
pub fn task_arg(task: &str) -> Vec<String> {
    vec!["--task".into(), task.into()]
}

/// The host's `verify` reply.
#[derive(Clone, Debug, Deserialize)]
pub struct Verified {
    pub state: String,
    pub incarnation_now: Option<HostIncarnation>,
}
impl Verified {
    /// Whether the agent the origin journaled for `task` is the bound, live one.
    pub fn bound_to(&self, task: &Task, machine: &str) -> bool {
        self.state == "bound"
            && self
                .incarnation_now
                .as_ref()
                .is_some_and(|i| i.is_of(task, machine))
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
impl Host {
    /// `hello`, refusing a host that speaks another protocol.
    pub fn hello(&self) -> Result<Hello> {
        let value = self.call("hello", &[], None)?;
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

/// A host incarnation journaled by the origin for the agent of `task`.
pub fn journaled(task: &Task) -> Option<HostIncarnation> {
    let remote = task.remote.as_ref()?;
    Some(HostIncarnation {
        terminal: local_of(task.terminal.as_deref()?).to_owned(),
        pid: task.pid?,
        created_ms: task.created_ms?,
        starttime: remote.incarnation.starttime,
        boot_id: remote.incarnation.boot_id.clone(),
    })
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
}
