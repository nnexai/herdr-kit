//! Placing a task into an existing Space of an enrolled remote machine,
//! recovering a launch whose reply was lost, messaging its agent and closing
//! it. Every refusal happens before the journal changes, nothing falls back
//! to local, and every mutation is addressed to the pinned core.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use kit_core::usage::resolve::RoleUsageStatus;
use serde::Deserialize;
use serde_json::{Value, json};

use super::adapter::{AppSnapshot, Term, error_kind};
use super::caller::Caller;
use super::host::Launched;
use super::ids::{TaskId, WsId};
use super::journal::{Journal, Locked};
use super::kinds::{
    Actor, AttentionState, Checkout, Kind, Rejected, RemoteClose, RemotePlacement, RemoteStart,
    ResType, ResourceRef, SendVia, SessionRef, TaskOutcome,
};
use super::paths::CoordPaths;
use super::place::{self, Target, refuse};
use super::remote::{self, HelloRole, Host, passed_on, sha256_hex};
use super::state::{Intent, State, Task, TaskState, WsState};
use super::{Ctx, brief, cli, ingest, release};

/// The remote machine a placement goes to, or `None` for a local one.
/// Rungs 4 and 5 create local spaces and are never remote.
pub(super) fn target(
    _snapshot: &AppSnapshot,
    target: Target<'_>,
    state: &State,
    ws: &WsId,
    a: &cli::TaskStart,
) -> Result<Option<String>> {
    let derived = match target {
        Target::Space(id) => remote::qualifier_of(id).map(str::to_owned),
        Target::WorkstreamSpace => state
            .workstreams
            .get(ws)
            .and_then(|w| w.space.as_ref())
            .and_then(|s| remote::qualifier_of(&s.id))
            .map(str::to_owned),
        Target::Session => a
            .session_of
            .as_deref()
            .and_then(|id| TaskId::parse(id).ok())
            .and_then(|id| state.tasks.get(&id))
            .and_then(|p| p.host.as_ref())
            .map(|h| h.machine.clone()),
        Target::Worktree { .. } | Target::Folder(_) => {
            if a.on.is_some() {
                return Err(refuse(
                    "remote_rung_unsupported",
                    "rungs 4 and 5 create local spaces; a remote delegate uses rung 3 with a qualified space, or rung 2 after it",
                ));
            }
            None
        }
    };
    match (&a.on, &derived) {
        (Some(on), Some(m)) if on != m => Err(refuse(
            "space_unavailable",
            format!("the destination is on {m}, not {on}"),
        )),
        (Some(on), None) => Err(refuse(
            "space_unavailable",
            format!("the destination is not on {on}; name the space as {on}/<id>"),
        )),
        _ => Ok(derived),
    }
}

/// Rung 2 reuses the workstream's remote Space only while it is the one it
/// adopted: on the core its machine is pinned to now, shown by the app under
/// that machine, with the recorded folder. Anything else is placed explicitly
/// with rung 3, so a re-enrolled alias never silently receives the task.
fn continuous(
    state: &State,
    ws: &WsId,
    snapshot: &AppSnapshot,
    host: &Host,
    space: &str,
    cwd: &Path,
) -> Result<()> {
    let adopted = state.resources.iter().any(|r| {
        r.r.r#type == ResType::Space
            && r.r.name == space
            && r.ws.as_ref() == Some(ws)
            && !r.released
            && r.r.core_id.as_deref() == Some(host.core_id.as_str())
            && r.r.folder.as_deref() == Some(cwd)
    });
    let mut spaces = snapshot.spaces.iter().filter(|s| s.id == space);
    let shown = spaces.next().is_some_and(|s| {
        s.machine.as_deref() == Some(host.machine.as_str()) && Path::new(&s.folder) == cwd
    }) && spaces.next().is_none();
    if adopted && shown {
        return Ok(());
    }
    Err(refuse(
        "remote_space_changed",
        format!(
            "space {space} is no longer the one this workstream adopted on {}; place the task explicitly with rung 3",
            host.machine
        ),
    ))
}

/// The host's `prepare` reply.
#[derive(Clone, Debug, Deserialize)]
pub(super) struct Prepared {
    pub cwd: PathBuf,
    pub checkout: Checkout,
    pub exe: PathBuf,
    pub result: PathBuf,
    pub cli: String,
    #[serde(default)]
    pub session: Option<SessionRef>,
}
#[derive(Deserialize)]
struct LaunchReply {
    launch: Launched,
}

/// The allowlisted OMP role the host offers, with its usage gate applied.
fn host_role(
    host: &Host,
    a: &cli::TaskStart,
    name: &str,
    cwd: &std::path::Path,
) -> Result<(HelloRole, Value)> {
    let hello = host.hello()?;
    let role = hello
        .roles
        .iter()
        .find(|r| r.name == name)
        .cloned()
        .ok_or_else(|| {
            refuse(
                "remote_role_not_allowed",
                format!(
                    "{} does not offer role {name} to this coordinator",
                    host.machine
                ),
            )
        })?;
    if role.harness != "omp" {
        return Err(refuse(
            "remote_harness_unsupported",
            format!(
                "role {name} uses {}; remote delegates run omp only",
                role.harness
            ),
        ));
    }
    if !role.program_ok {
        return Err(refuse(
            "remote_program_unpinned",
            format!(
                "role '{name}' has no pinned native program on {}",
                host.machine
            ),
        ));
    }
    if !hello.cwd_roots.iter().any(|root| cwd.starts_with(root)) {
        return Err(refuse(
            "remote_cwd_not_allowed",
            format!(
                "{} is outside the roots {} allows",
                cwd.display(),
                host.machine
            ),
        ));
    }
    let status = role
        .usage
        .get("status")
        .and_then(|s| serde_json::from_value::<RoleUsageStatus>(s.clone()).ok())
        .unwrap_or(RoleUsageStatus::Unknown);
    if !a.allow_exhausted {
        place::usage_gate(
            name,
            role.usage["provider"].as_str().unwrap_or("unknown"),
            status,
            role.usage["blocking_window"].as_str(),
            role.usage["resets_in_s"].as_u64(),
            role.usage["resets_at_ms"].as_u64(),
        )?;
    }
    let mut usage = role.usage.clone();
    usage["overridden"] = json!(a.allow_exhausted);
    Ok((role, usage))
}

/// Confirm with the host, right now, that the task's bound agent is the
/// original incarnation; returns its terminal as the host reports it.
pub(super) fn confirm(host: &Host, t: &Task) -> Result<Term> {
    let binding = t
        .remote_binding
        .as_ref()
        .ok_or_else(|| refuse("not_bound", "the remote agent never started"))?;
    let verified = host.verify(t.id.as_str()).map_err(passed_on)?;
    if !verified.bound_to(binding) {
        return Err(refuse(
            "incarnation_mismatch",
            format!(
                "the agent of {} on {} is {}, not the one started",
                t.id.as_str(),
                host.machine,
                verified.state
            ),
        ));
    }
    let mut term = verified
        .term
        .context("the host reported no terminal for a bound agent")?;
    term.address = host.address(&binding.incarnation.terminal);
    Ok(term)
}

fn prepare(
    host: &Host,
    task: &TaskId,
    ws: &WsId,
    p: &RemotePlacement,
    title: &str,
    brief: &[u8],
) -> Result<Prepared> {
    host.call_as(
        "prepare",
        &[
            ("task", task.as_str().to_owned()),
            ("ws", ws.as_str().to_owned()),
            ("role", p.role.clone()),
            ("cwd", p.cwd.to_string_lossy().into_owned()),
            ("space", p.space.clone()),
            ("title", title.to_owned()),
        ],
        Some(brief),
    )
}

/// A launched agent with what its host prepared for it.
#[derive(Deserialize)]
struct Started {
    prepared: Prepared,
    launch: Launched,
}
/// The host's `seal` reply: final once sealed, but for a launch dispatched
/// without a record, whose outcome (`dispatch`, with the `pane` it created)
/// the host proves only later.
#[derive(Deserialize)]
struct SealReply {
    final_seq: u64,
    started: Option<Started>,
    dispatched: bool,
    dispatch: String,
    pane: Option<String>,
}

/// Why a start whose launch was dispatched without a recorded outcome is ambiguous.
fn unrecorded_dispatch(host: &Host, task: &TaskId) -> String {
    format!(
        "{} dispatched a launch of {} without a recorded outcome (launch_ambiguous); it is never bound",
        host.machine,
        task.as_str()
    )
}

/// Record a launched agent as the task's in one append under the journal
/// lock: `res.created` for its tab, `task.started` with the immutable
/// binding, and `task.dormant` when a host restart already replaced it.
/// Nothing is appended once the start is recorded (its remote intent is
/// consumed) or the task is closed. Returns whether it recorded.
fn record_start(
    lock: &mut Locked<'_>,
    actor: &Actor,
    now: u64,
    host: &Host,
    task: &TaskId,
    started: &Started,
    replaced: bool,
) -> Result<bool> {
    let state = lock.state();
    let Some(t) = state.tasks.get(task).filter(|t| t.state != TaskState::Closed) else {
        return Ok(false);
    };
    let Some(intent) = state
        .intents
        .values()
        .find(|i| i.task.as_ref() == Some(task) && i.r.remote.is_some())
    else {
        return Ok(false);
    };
    let ws = t.ws.clone();
    let space = intent.r.space.clone().context("remote intent has no space")?;
    let (prepared, launched) = (&started.prepared, &started.launch);
    let entry = |kind: Kind| (Some(ws.clone()), Some(task.clone()), kind);
    let address = host.address(&launched.incarnation.terminal);
    let mut entries = Vec::new();
    // A crash between the two lines of a start left the tab recorded already.
    if !state
        .resources
        .iter()
        .any(|r| r.r.r#type == ResType::Tab && r.r.name == address && !r.released)
    {
        let mut tab = ResourceRef::new(ResType::Tab, address.clone());
        tab.space = Some(space.clone());
        entries.push(entry(Kind::ResCreated(tab)));
    }
    entries.push(entry(Kind::TaskStarted {
        terminal: address,
        tab: None,
        tab_name: t.title.clone(),
        space,
        cwd: prepared.cwd.clone(),
        pid: Some(launched.incarnation.pid),
        created_ms: launched.incarnation.created_ms,
        session: prepared.session.clone(),
        resumed: false,
        remote: Some(RemoteStart {
            core_id: host.core_id.clone(),
            incarnation: launched.incarnation.clone(),
            cli: prepared.cli.clone(),
            result: prepared.result.clone(),
            exe: launched.exe.clone(),
        }),
    }));
    if replaced {
        entries.push(entry(Kind::TaskDormant {
            reason: "replaced_after_restart".into(),
        }));
    }
    lock.append(actor, now, entries)?;
    Ok(true)
}

/// The host's `status` reply: what it durably recorded of a task's start.
#[derive(Deserialize)]
struct Status {
    started: Option<Started>,
    dispatched: bool,
}

/// Record a launch the host reports as the task's start, dormant at once
/// when a host restart revived the original as another process: what it
/// filed still drains against the original, and the replacement is never
/// sent to or ended. Returns whether it recorded.
fn record_launch(
    j: &Journal,
    actor: &Actor,
    now: u64,
    host: &Host,
    task: &TaskId,
    started: &Started,
) -> Result<bool> {
    let replaced = host.verify(task.as_str())?.state == "replaced";
    record_start(&mut j.lock()?, actor, now, host, task, started, replaced)
}

/// Whether the task's remote tab intent is still open: no start, ambiguity
/// or close retired it yet.
fn intended(state: &State, task: &TaskId) -> bool {
    state
        .intents
        .values()
        .any(|i| i.task.as_ref() == Some(task) && i.r.remote.is_some())
}

/// Prepare and launch a task on its host from its recorded placement, and
/// journal what the host prepared while its intent is open (a close may
/// retire it meanwhile; the host's seal then refuses the launch). That line
/// is durable before `launch` is sent, so every launch issued leaves its task
/// unresolved until a start, an ambiguity or a host seal settles it (a
/// recovered placement carries a checkout only once that line is folded).
/// The outer error is local; the inner one is the host's answer to
/// `prepare` or `launch`.
#[allow(clippy::too_many_arguments)]
fn prepare_and_launch(
    j: &Journal,
    actor: &Actor,
    now: &dyn Fn() -> u64,
    host: &Host,
    ws: &WsId,
    task: &TaskId,
    p: &RemotePlacement,
    title: &str,
    brief: &[u8],
) -> Result<Result<Started>> {
    let prepared = match prepare(host, task, ws, p, title, brief) {
        Ok(prepared) => prepared,
        Err(e) => return Ok(Err(e)),
    };
    if p.checkout.is_none() {
        let mut l = j.lock()?;
        if intended(l.state(), task) {
            l.append(
                actor,
                now(),
                vec![(
                    Some(ws.clone()),
                    Some(task.clone()),
                    Kind::TaskRemotePrepared {
                        cwd: prepared.cwd.clone(),
                        checkout: prepared.checkout.clone(),
                        exe: prepared.exe.clone(),
                    },
                )],
            )?;
        }
    }
    Ok(host
        .call_as::<LaunchReply>("launch", &remote::task_arg(task.as_str()), None)
        .map(|reply| Started {
            prepared,
            launch: reply.launch,
        }))
}

/// What a seal decided about a start its host refused.
enum Decided {
    /// The launch it names, recorded as the task's start.
    Launched(Started),
    /// A launch was dispatched without a recorded outcome, for this reason:
    /// the start is ambiguous and never bound.
    Ambiguous(String),
    /// Nothing was dispatched: the task is closed as never launched.
    Abandoned,
}

/// Settle a start the host refused before anything could launch. Only a
/// signed `seal` reply decides, and the seal fences every later prepare and
/// launch: a launch it names is recorded as the task's; a launch dispatched
/// without a record keeps the start ambiguous (`task.remote_ambiguous` while
/// its intent is open); with neither the task is closed as never launched,
/// and its host cleanup follows from that close. A seal that fails decides
/// nothing and the intent stays.
fn seal_then_decide(
    j: &Journal,
    actor: &Actor,
    now: &dyn Fn() -> u64,
    host: &Host,
    ws: &WsId,
    task: &TaskId,
    reason: &str,
) -> Result<Decided> {
    let sealed: SealReply = host.call_as("seal", &remote::task_arg(task.as_str()), None)?;
    if let Some(started) = sealed.started {
        record_launch(j, actor, now(), host, task, &started)?;
        return Ok(Decided::Launched(started));
    }
    let mut lock = j.lock()?;
    let open = intended(lock.state(), task);
    if sealed.dispatched {
        let reason = unrecorded_dispatch(host, task);
        if open {
            let kind = Kind::TaskRemoteAmbiguous {
                reason: reason.clone(),
            };
            lock.append(actor, now(), vec![(Some(ws.clone()), Some(task.clone()), kind)])?;
        }
        return Ok(Decided::Ambiguous(reason));
    }
    if open {
        let close = RemoteClose {
            final_seq: Some(sealed.final_seq),
            discard_unread: false,
        };
        place::abandon_launch(&mut lock, actor, now(), ws, task, reason, Some(close))?;
    }
    Ok(Decided::Abandoned)
}

#[allow(clippy::too_many_arguments)]
pub fn task_start(
    ctx: &Ctx,
    c: &Caller,
    a: &cli::TaskStart,
    rejected: &[Rejected],
    snapshot: &AppSnapshot,
    input: &str,
    machine: String,
) -> Result<Value> {
    let ws = WsId::parse(&a.ws)?;
    let j = ctx.journal()?;
    let state = j.read_state()?;
    let w = state
        .workstreams
        .get(&ws)
        .ok_or_else(|| refuse("unknown_ws", "unknown workstream"))?;
    if w.state != WsState::Open {
        return Err(refuse("ws_not_open", "workstream is not open"));
    }
    if let Some(p) = place::predecessor(&state, &ws, a)? {
        // Continuing a remote agent as a new task is a v1 limit: follow-ups
        // go to the same task with `task send`.
        return Err(match p.state {
            TaskState::Dormant | TaskState::Closed => refuse(
                "remote_resume_unsupported",
                "a remote session cannot be resumed",
            ),
            _ => refuse(
                "remote_handover_unsupported",
                format!(
                    "a running remote agent is not handed a new task; use task send {}",
                    p.id.as_str()
                ),
            ),
        });
    }
    // The machine's launch authority, shared from before the enrolment check
    // until the start settled: an unenrolment or a close that cannot seal
    // the host takes it exclusively, so it waits for this start and then
    // sees its task, or this start sees the machine gone.
    let authority = ctx.paths.pairing_lock(&machine, false)?;
    if !remote::Machines::load(&ctx.paths)?
        .machines
        .contains_key(&machine)
    {
        return Err(refuse(
            "remote_not_enrolled",
            format!("machine {machine} is not enrolled in machines.json"),
        ));
    }
    let (space, cwd, space_label) = match a.space.as_deref() {
        Some(id) => {
            let mut spaces = snapshot.spaces.iter().filter(|s| s.id == id);
            let s = spaces.next().ok_or_else(|| {
                refuse(
                    "space_unavailable",
                    "space is unavailable; reconnect the machine or choose another space",
                )
            })?;
            if spaces.next().is_some() {
                return Err(refuse(
                    "space_ambiguous",
                    "space identity is ambiguous; choose a uniquely identified space",
                ));
            }
            if s.machine.as_deref() != Some(machine.as_str()) {
                return Err(refuse(
                    "space_unavailable",
                    format!("space {id} is not on machine {machine}"),
                ));
            }
            (s.id.clone(), PathBuf::from(&s.folder), Some(s.name.clone()))
        }
        None => (
            w.space
                .as_ref()
                .ok_or_else(|| refuse("no_space", "workstream has no space"))?
                .id
                .clone(),
            w.cwd
                .clone()
                .ok_or_else(|| refuse("no_space", "workstream has no cwd"))?,
            None,
        ),
    };
    let raw_space = remote::local_of(&space).to_owned();
    // Reachability and identity are checked before anything is recorded.
    let host = Host::pin(ctx, &machine)?;
    if a.space.is_none() {
        continuous(&state, &ws, snapshot, &host, &space, &cwd)?;
    }
    let role_name = a
        .role
        .clone()
        .ok_or_else(|| refuse("role_invalid", "role required"))?;
    let (role, usage) = host_role(&host, a, &role_name, &cwd)?;
    let title = a.title.clone().unwrap_or_else(|| brief::title_of(input));
    let placement = RemotePlacement {
        machine: host.machine.clone(),
        core_id: host.core_id.clone(),
        space: raw_space,
        cwd: cwd.clone(),
        role: role.name.clone(),
        brief_sha256: sha256_hex(input.as_bytes()),
        checkout: None,
        exe: None,
    };

    // The task id is reserved in the journal before any host call that acts.
    let mut l = j.lock()?;
    let state = l.state();
    let w = state
        .workstreams
        .get(&ws)
        .filter(|w| w.state == WsState::Open)
        .ok_or_else(|| refuse("ws_not_open", "workstream is not open"))?;
    let follows = place::followed_task(state, a, None)?;
    let last_number = w.tasks.iter().map(TaskId::n).max().unwrap_or(0);
    let id = TaskId::new(&ws, last_number.checked_add(1).context("task id overflow")?);
    let entry = |kind: Kind| (Some(ws.clone()), Some(id.clone()), kind);
    let brief_path = ctx.paths.brief(id.as_str());
    std::fs::write(&brief_path, input)?;
    let mut items = vec![entry(Kind::TaskPlaced {
        rung: a.rung,
        reason: a.reason.clone(),
        rejected: rejected.to_vec(),
        role: role.name.clone(),
        harness: role.harness.clone(),
        model: role.model.clone(),
        effort: role.effort.clone(),
        title: title.clone(),
        brief: brief_path.clone(),
        session_of: None,
        session: None,
        request: a.request.clone(),
        follows,
        role_hash: String::new(),
        brief_bytes: input.len() as u64,
        host: Some(host.host_ref()),
        usage: Some(usage.clone()),
    })];
    let adopted = state.resources.iter().any(|r| {
        r.r.r#type == ResType::Space
            && r.r.name == space
            && r.ws.as_ref() == Some(&ws)
            && !r.released
    });
    if !adopted {
        let mut r = ResourceRef::new(ResType::Space, space.clone());
        r.folder = Some(cwd.clone());
        r.label = space_label.clone();
        r.core_id = Some(host.core_id.clone());
        items.push(entry(Kind::ResAdopted(r)));
    }
    let mut intent = ResourceRef::new(ResType::Tab, id.as_str());
    intent.space = Some(space.clone());
    intent.remote = Some(placement.clone());
    items.push(entry(Kind::ResIntent(intent)));
    l.append(&c.actor(), ctx.now(), items)?;
    drop(l);

    // A refusal decides nothing alone: only a seal reply without a launch
    // closes the task. Any other failure keeps the intent, and the watcher
    // finishes it from the recorded placement.
    let unreachable = |e: anyhow::Error| {
        refuse(
            "remote_unreachable",
            format!(
                "{} did not settle the start of {}; it is finished or closed when the host is reachable: {e:#}",
                host.machine,
                id.as_str()
            ),
        )
    };
    let now = || ctx.now();
    let (title, brief) = (title.as_str(), input.as_bytes());
    let started = match prepare_and_launch(&j, &c.actor(), &now, &host, &ws, &id, &placement, title, brief)? {
        Ok(started) => started,
        Err(e) if remote::refusal(&e) == Some("launch_ambiguous") => {
            let reason = format!("{e:#}");
            j.lock()?.append(
                &c.actor(),
                ctx.now(),
                vec![entry(Kind::TaskRemoteAmbiguous {
                    reason: reason.clone(),
                })],
            )?;
            return Err(refuse("launch_ambiguous", reason));
        }
        Err(e) if remote::before_dispatch(&e) => {
            let e = passed_on(e);
            let reason = format!("launch failed: {e:#}");
            match seal_then_decide(&j, &c.actor(), &now, &host, &ws, &id, &reason) {
                Ok(Decided::Launched(started)) => started,
                Ok(Decided::Ambiguous(reason)) => return Err(refuse("launch_ambiguous", reason)),
                Ok(Decided::Abandoned) => return Err(e),
                Err(seal) => return Err(unreachable(seal)),
            }
        }
        Err(e) => return Err(unreachable(e)),
    };
    // A close that sealed the host meanwhile recorded this agent itself.
    {
        let mut l = j.lock()?;
        if !record_start(&mut l, &c.actor(), ctx.now(), &host, &id, &started, false)?
            && l.state()
                .tasks
                .get(&id)
                .is_some_and(|t| t.state == TaskState::Closed)
        {
            return Err(refuse(
                "task_closed",
                format!("{} was closed while it started", id.as_str()),
            ));
        }
    }
    drop(authority);
    let terminal = &started.launch.incarnation.terminal;
    let address = host.address(terminal);
    let app_address = format!("{}/{}", host.machine, terminal);
    let tab = own_tab(ctx, &space, &app_address, &title);
    let session = session(&host, &id, started.prepared.session.clone(), 10_000);
    j.lock()?.append(
        &c.actor(),
        ctx.now(),
        vec![entry(Kind::TaskLaunchDetails {
            terminal: address.clone(),
            tab: tab.clone(),
            session: session.clone().filter(|s| s.id.is_some()),
        })],
    )?;
    Ok(json!({
        "task": id,
        "state": "running",
        "terminal": address,
        "space": space,
        "tab": tab,
        "session": session.and_then(|s| s.id),
        "usage": usage,
        "host": host.host_ref(),
    }))
}

/// Finish a remote tab intent the starting command left behind. What the
/// host durably recorded decides first, whatever it would admit now: a
/// recorded launch is the task's start, and a launch dispatched without a
/// record is ambiguous. Only then are the idempotent `prepare` and `launch`
/// repeated from the recorded placement, never from the workstream's
/// current folder. A refusal closes the task only through a seal reply
/// showing neither a launch nor a dispatch, and one showing a dispatch keeps
/// it ambiguous; any other failure, a request never sent included, keeps the
/// intent for the next pass.
pub fn recover_intent(
    paths: &CoordPaths,
    host: &Host,
    intent: &Intent,
    now: &dyn Fn() -> u64,
) -> Result<()> {
    let (Some(task), Some(ws), Some(p)) = (&intent.task, &intent.ws, &intent.r.remote) else {
        return Ok(());
    };
    if p.core_id != host.core_id {
        return Ok(());
    }
    let _authority = host.authority(paths)?;
    let j = Journal::with_context(paths, super::new_op()?, None)?;
    let state = j.read_state()?;
    let Some(t) = state.tasks.get(task).filter(|t| t.state == TaskState::Placed) else {
        return Ok(());
    };
    let actor = Actor::Watcher;
    let ambiguous = |reason: String| -> Result<()> {
        j.lock()?.append(
            &actor,
            now(),
            vec![(Some(ws.clone()), Some(task.clone()), Kind::TaskRemoteAmbiguous { reason })],
        )?;
        Ok(())
    };
    let status: Status = host.call_as("status", &remote::task_arg(task.as_str()), None)?;
    if let Some(started) = status.started {
        return record_launch(&j, &actor, now(), host, task, &started).map(drop);
    }
    if status.dispatched {
        return ambiguous(unrecorded_dispatch(host, task));
    }
    let refused = |reason: String| seal_then_decide(&j, &actor, now, host, ws, task, &reason).map(drop);
    let brief = std::fs::read(&t.brief)?;
    if sha256_hex(&brief) != p.brief_sha256 {
        return refused("the brief changed after placement".into());
    }
    match prepare_and_launch(&j, &actor, now, host, ws, task, p, &t.title, &brief)? {
        Ok(started) => record_launch(&j, &actor, now(), host, task, &started).map(drop),
        Err(e) if remote::refusal(&e) == Some("launch_ambiguous") => ambiguous(format!("{e:#}")),
        Err(e) if remote::before_dispatch(&e) => refused(format!("launch failed: {e:#}")),
        Err(e) => Err(e),
    }
}

/// The task's app tab once the app shows exactly our terminal in one tab of
/// the recorded space; only such a tab is renamed after the task.
fn own_tab(ctx: &Ctx, space: &str, app_address: &str, title: &str) -> Option<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let tab = loop {
        let found = ctx.app.ls().ok().and_then(|snapshot| {
            let space = snapshot.space(space)?;
            let mut holders = space
                .tabs
                .iter()
                .filter(|t| t.terminals.iter().any(|p| p.terminal == app_address));
            match (holders.next(), holders.next()) {
                (Some(tab), None) => Some(tab.clone()),
                _ => None,
            }
        });
        if let Some(tab) = found {
            break Some(tab);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(250));
    }?;
    if tab.terminals.iter().all(|p| p.terminal == app_address) {
        let _ = ctx
            .app
            .command("tab.rename", json!({"id": tab.id, "name": title}));
    }
    Some(tab.id)
}

/// The task's session with the id the host discovered, if any.
pub fn session(
    host: &Host,
    id: &TaskId,
    base: Option<SessionRef>,
    wait_ms: u64,
) -> Option<SessionRef> {
    let mut base = base?;
    if base.id.is_some() {
        return Some(base);
    }
    let reply = host
        .call(
            "session",
            &[
                ("task", id.as_str().to_owned()),
                ("wait_ms", wait_ms.to_string()),
            ],
            None,
        )
        .ok()?;
    base.id = reply["session_id"].as_str().map(str::to_owned);
    Some(base)
}

/// A follow-up to a remote task's running agent. It is recorded as pending,
/// the host confirms the original agent, and only a delivered message is
/// recorded as sent; a failed or unconfirmed one leaves any question open.
/// It answers only what `state` had recorded: a question that arrives later,
/// even while it is delivered, stays open.
pub fn task_send(
    ctx: &Ctx,
    c: &Caller,
    j: &Journal,
    state: &State,
    t: &Task,
    text: &str,
) -> Result<Value> {
    if let Some(reason) = &t.remote_ambiguous {
        return Err(refuse(
            "launch_ambiguous",
            format!("the remote agent cannot be proven to be this task's: {reason}"),
        ));
    }
    let binding = t.remote_binding.as_ref().ok_or_else(|| {
        refuse(
            "remote_resume_unsupported",
            "the remote agent never started; a remote session cannot be resumed",
        )
    })?;
    if matches!(t.state, TaskState::Dormant | TaskState::Placed) {
        return Err(refuse(
            "remote_resume_unsupported",
            "the remote agent is not running; a remote session cannot be resumed",
        ));
    }
    let pinned = t.host.as_ref().context("task is not remote")?;
    let host = Host::of_task(ctx, pinned)?;
    let address = host.address(&binding.incarnation.terminal);
    if t.terminal.as_deref() != Some(address.as_str()) {
        return Err(refuse("terminal_not_owned", "task terminal is not owned"));
    }
    let _guard = ctx.terminal_lock(&address)?;
    let message = brief::follow_up(text, &binding.cli, &binding.result);
    let path = ctx.paths.brief(&format!(
        "{}-followup-{}",
        t.id.as_str(),
        state.last_seq + 1
    ));
    std::fs::write(&path, &message)?;
    let entry = |kind: Kind| (Some(t.ws.clone()), Some(t.id.clone()), kind);
    {
        let mut l = j.lock()?;
        let current = l
            .state()
            .tasks
            .get(&t.id)
            .ok_or_else(|| refuse("unknown_task", "task disappeared"))?;
        if current.state != t.state || current.terminal != t.terminal {
            return Err(super::error::not_ready(
                "agent_not_ready",
                "task changed before send",
            ));
        }
        l.append(
            &c.actor(),
            ctx.now(),
            vec![entry(Kind::TaskSendPending {
                message: path.clone(),
                terminal: address.clone(),
                answers_upto: Some(state.last_seq),
            })],
        )?;
    }
    let failed = |reason: String| -> Result<()> {
        j.lock()?.append(
            &c.actor(),
            ctx.now(),
            vec![entry(Kind::TaskSendFailed { reason })],
        )?;
        Ok(())
    };
    let steered = match confirm(&host, t).and_then(|term| place::delivery_steers(ctx, t, &term)) {
        Ok(steered) => steered,
        Err(e) => {
            failed(format!("{e:#}"))?;
            return Err(e);
        }
    };
    let outcome = if steered {
        ctx.hc.steer(&address, &message)
    } else {
        ctx.hc.send(&address, &message)
    };
    match outcome {
        Ok(sent) => {
            j.lock()?.append(
                &c.actor(),
                ctx.now(),
                vec![entry(Kind::TaskSent {
                    message: path,
                    via: SendVia::Send,
                    terminal: address,
                    started: sent.started,
                    answers_upto: Some(state.last_seq),
                })],
            )?;
            Ok(json!({
                "task": t.id,
                "sent": true,
                "delivery": if steered { "steering" } else { "new_turn" },
                "steered": steered,
                "turn": sent.turn,
                "started": sent.started,
                "host": host.host_ref(),
            }))
        }
        // hc refused before dispatch: certainly not delivered.
        Err(e) if matches!(error_kind(&e), Some(kind) if kind != "unavailable") => {
            failed(format!("{e:#}"))?;
            Err(e)
        }
        Err(e) => {
            let reason = format!("{e:#}");
            j.lock()?.append(
                &c.actor(),
                ctx.now(),
                send_unconfirmed(&reason).into_iter().map(entry).collect(),
            )?;
            Err(refuse(
                "send_unconfirmed",
                format!("the follow-up may or may not have reached the agent: {reason}"),
            ))
        }
    }
}

/// What a follow-up that may or may not have reached the agent records:
/// its outcome and an attention error. Its questions stay open.
pub(super) fn send_unconfirmed(reason: &str) -> [Kind; 2] {
    [
        Kind::TaskSendUnconfirmed {
            reason: reason.into(),
        },
        Kind::TaskAttention {
            state: AttentionState::Error,
            msg: Some(format!("follow-up may not have arrived: {reason}")),
        },
    ]
}

/// Close a remote task: its host stops accepting filings, preparations and
/// launches; an agent it launched that the origin has not recorded is
/// recorded, and a launch it dispatched without a record is recorded as
/// ambiguous; everything it accepted is ingested under the drain lock, and
/// only then is the task closed with that final sequence. An unreachable
/// host is refused unless the person discards what it still holds.
pub fn task_close(
    ctx: &Ctx,
    c: &Caller,
    j: &Journal,
    t: &Task,
    reason: &str,
    outcome: Option<TaskOutcome>,
    discard_unread: bool,
) -> Result<Value> {
    let pinned = t.host.as_ref().context("task is not remote")?;
    let close = |remote: RemoteClose, ambiguous: Option<String>| -> Result<u64> {
        let mut l = j.lock()?;
        let Some(fresh) = l
            .state()
            .tasks
            .get(&t.id)
            .filter(|t| t.state != TaskState::Closed)
        else {
            return Err(refuse("task_closed", "task already closed"));
        };
        let entry = |kind: Kind| (Some(t.ws.clone()), Some(t.id.clone()), kind);
        let mut items: Vec<_> = ambiguous
            .filter(|_| fresh.remote_ambiguous.is_none())
            .map(|reason| entry(Kind::TaskRemoteAmbiguous { reason }))
            .into_iter()
            .collect();
        items.push(entry(Kind::TaskClosed {
            reason: reason.into(),
            outcome,
            remote: Some(remote),
        }));
        let entries = l.append(&c.actor(), ctx.now(), items)?;
        Ok(entries[entries.len() - 1].seq)
    };
    let host = match Host::of_task(ctx, pinned) {
        Ok(host) => host,
        Err(e) if !discard_unread => return Err(e),
        Err(_) => {
            // Without a seal the close revokes the machine's launch
            // authority instead: a start or recovery in flight finishes
            // first, and none can launch the task once it is closed. A
            // launch already issued stays unresolved, owned by the cleanup
            // that seals the host once it is reachable.
            let revoked = ctx.paths.pairing_lock(&pinned.machine, true).map_err(|e| {
                if super::error::exit_of(&e).0 != "pairing_busy" {
                    return e;
                }
                super::error::not_ready(
                    "pairing_busy",
                    format!(
                        "a start on {} is in flight; retry the close when it ended",
                        pinned.machine
                    ),
                )
            })?;
            let seq = close(
                RemoteClose {
                    final_seq: None,
                    discard_unread: true,
                },
                None,
            )?;
            drop(revoked);
            let checks = release::release_task_tab(ctx, j, &c.actor(), &t.id)?;
            let mut out = json!({"seq": seq, "checks": checks, "discarded_unread": true});
            if j.read_state()?.tasks.get(&t.id).is_some_and(|t| t.launch_unresolved) {
                out["launch_unresolved"] = json!(true);
            }
            return Ok(out);
        }
    };
    let lock = ingest::drain_lock(&ctx.paths, &t.id, Duration::from_secs(30))?;
    let sealed: SealReply = host
        .call_as("seal", &remote::task_arg(t.id.as_str()), None)
        .map_err(passed_on)?;
    // Decided from fresh state: a launch the origin has not recorded yet (its
    // start is in flight or its reply was lost) is recorded now, so the agent
    // is owned and what it filed drains against the original incarnation.
    if let Some(started) = &sealed.started {
        if intended(&j.read_state()?, &t.id) {
            record_launch(j, &c.actor(), ctx.now(), &host, &t.id, started).map_err(passed_on)?;
        }
    }
    let last = sealed.final_seq;
    if last > 0 {
        let now = || ctx.now();
        ingest::drain_locked(&host, &ctx.paths, &t.id, &now, &lock)?;
        let seen = j.read_state()?.tasks.get(&t.id).map_or(0, |t| t.remote_seq);
        if seen < last {
            return Err(super::error::not_ready(
                "remote_unread",
                format!(
                    "{} holds reports through {last} but only {seen} arrived; retry the close",
                    host.machine
                ),
            ));
        }
    }
    let ambiguous = (sealed.started.is_none() && sealed.dispatched)
        .then(|| unrecorded_dispatch(&host, &t.id));
    let seq = close(
        RemoteClose {
            final_seq: Some(last),
            discard_unread: false,
        },
        ambiguous,
    )?;
    drop(lock);
    let checks = release::release_task_tab(ctx, j, &c.actor(), &t.id)?;
    Ok(json!({"seq": seq, "checks": checks, "remote_final_seq": last}))
}

/// Remove a closed remote task's host records once its host is reachable
/// and its agent no longer runs; a task closed without reading discards
/// what is left. A launch the task's close left unresolved is settled
/// first, and while its host cannot prove its outcome nothing is removed.
/// The host keeps the task's seal as its tombstone. Then, from fresh state,
/// its tab is released (what remains of the pane is the person's) and only
/// after that the cleanup recorded: any durable prefix keeps it pending,
/// and the retry appends only what is missing.
pub fn cleanup(paths: &CoordPaths, host: &Host, t: &Task, now: &dyn Fn() -> u64) -> Result<()> {
    let j = Journal::with_context(paths, super::new_op()?, None)?;
    if t.launch_unresolved && !settle_launch(&j, host, t, now)? {
        eprintln!(
            "watch cleanup {}: {} has not proven the outcome of its dispatched launch; kept until its pane appears or the host restarts",
            t.id.as_str(),
            host.machine
        );
        return Ok(());
    }
    let mut args = remote::task_arg(t.id.as_str());
    if t.remote_close.as_ref().is_some_and(|c| c.discard_unread) {
        args.push(("discard", "1".into()));
    }
    host.call("forget", &args, None)?;
    let mut l = j.lock()?;
    let state = l.state();
    let entry = |kind: Kind| (Some(t.ws.clone()), Some(t.id.clone()), kind);
    let mut items = Vec::new();
    if let Some(tab) = state.resources.iter().find(|r| {
        r.task.as_ref() == Some(&t.id) && r.r.r#type == ResType::Tab && r.owned && !r.released
    }) {
        items.push(entry(Kind::ResReleased {
            r#type: ResType::Tab,
            name: tab.r.name.clone(),
            note: Some(format!("agent ended on {}", host.machine)),
        }));
    }
    if state.tasks.get(&t.id).is_some_and(|t| t.remote_cleanup.is_some()) {
        items.push(entry(Kind::TaskRemoteCleanup {
            pending: false,
            summary: format!("{} removed its records of {}", host.machine, t.id.as_str()),
        }));
    }
    l.append(&Actor::Watcher, now(), items)?;
    Ok(())
}

/// Settle a launch issued before the task's start was interrupted, or
/// dispatched without a record: only the host's seal decides, and it refuses
/// every later launch. A launch it names, or the pane a dispatch created,
/// becomes the task's owned tab, retained until the person ends the pane; a
/// dispatch the host restarted after without a pane, or no dispatch, ran
/// nothing. A dispatch whose outcome the host cannot prove yet is recorded
/// as ambiguous and stays unresolved: returns `false`. Appended from fresh
/// state with the settling line last, so a retry after any durable prefix
/// seals again and appends only what is missing.
fn settle_launch(j: &Journal, host: &Host, t: &Task, now: &dyn Fn() -> u64) -> Result<bool> {
    let sealed: SealReply = host.call_as("seal", &remote::task_arg(t.id.as_str()), None)?;
    let mut l = j.lock()?;
    let state = l.state();
    let Some(fresh) = state.tasks.get(&t.id).filter(|t| t.launch_unresolved) else {
        return Ok(true);
    };
    let entry = |kind: Kind| (Some(t.ws.clone()), Some(t.id.clone()), kind);
    let (machine, task) = (&host.machine, t.id.as_str());
    let mut items = Vec::new();
    let ambiguous = fresh.remote_ambiguous.is_none().then(|| {
        entry(Kind::TaskRemoteAmbiguous {
            reason: unrecorded_dispatch(host, &t.id),
        })
    });
    let tab = |address: &str| {
        let recorded = state
            .resources
            .iter()
            .any(|r| r.r.r#type == ResType::Tab && r.r.name == address && !r.released);
        (!recorded).then(|| entry(Kind::ResCreated(ResourceRef::new(ResType::Tab, address))))
    };
    let settled = |terminal: Option<String>, summary: String| {
        entry(Kind::TaskLaunchSettled { terminal, summary })
    };
    match (&sealed.started, sealed.dispatch.as_str(), &sealed.pane) {
        (Some(started), ..) => {
            let address = host.address(&started.launch.incarnation.terminal);
            items.extend(tab(&address));
            items.push(settled(
                Some(address),
                format!(
                    "{machine} launched {task} before its seal; the pane is retained until the person ends it"
                ),
            ));
        }
        (None, "pane", Some(pane)) => {
            let address = host.address(pane);
            items.extend(ambiguous);
            items.extend(tab(&address));
            items.push(settled(
                Some(address),
                format!(
                    "{machine} started a pane for {task} after an unproven dispatch; it is retained until the person ends it"
                ),
            ));
        }
        (None, "ended", _) => items.push(settled(
            None,
            format!("{machine} restarted since the dispatch of {task}; no pane appeared"),
        )),
        (None, "none", _) => items.push(settled(None, format!("{machine} sealed {task}; no launch ran"))),
        (None, "unsettled", _) => {
            items.extend(ambiguous);
            l.append(&Actor::Watcher, now(), items)?;
            return Ok(false);
        }
        (None, other, _) => bail!("{machine} answered an unknown dispatch outcome {other} for {task}"),
    }
    l.append(&Actor::Watcher, now(), items)?;
    Ok(true)
}
