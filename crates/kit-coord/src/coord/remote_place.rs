//! Placing a task into an existing Space of an enrolled remote machine,
//! handing a follow-up to its running agent, and messaging it. Every refusal
//! happens before the journal changes, and nothing falls back to local.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kit_core::usage::resolve::RoleUsageStatus;
use serde::Deserialize;
use serde_json::{Value, json};

use super::adapter::{AppSnapshot, RunSpec, Term, error_kind};
use super::caller::Caller;
use super::ids::{TaskId, WsId};
use super::journal::Journal;
use super::kinds::{
    AttentionState, Kind, Rejected, RemoteStart, ResType, ResourceRef, SendVia, SessionRef,
    TaskOutcome,
};
use super::launch::PostLaunchError;
use super::place::{self, Target, refuse};
use super::remote::{self, Host, HostIncarnation, HelloRole, passed_on};
use super::state::{State, Task, TaskState, WsState};
use super::{Ctx, brief, cli};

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
        Target::Space(id) => remote::machine_of(id).map(str::to_owned),
        Target::WorkstreamSpace => state
            .workstreams
            .get(ws)
            .and_then(|w| w.space.as_ref())
            .and_then(|s| remote::machine_of(&s.id))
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
                    "rungs 4 and 5 create local spaces; a remote delegate uses rung 3 with a qualified space, or rungs 1 and 2 after it",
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

/// The host's `prepare` reply.
#[derive(Debug, Deserialize)]
struct Prepared {
    argv: Vec<String>,
    session: Option<SessionRef>,
    result: PathBuf,
    cli: String,
    #[serde(default)]
    send_text: Option<String>,
}

/// The allowlisted OMP role the host offers, with its usage gate applied.
fn host_role(
    host: &Host,
    a: &cli::TaskStart,
    name: &str,
    cwd: &Path,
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
                format!("{} does not offer role {name} to this coordinator", host.machine),
            )
        })?;
    if role.harness != "omp" {
        return Err(refuse(
            "remote_harness_unsupported",
            format!("role {name} uses {}; remote delegates run omp only", role.harness),
        ));
    }
    if !role.program_ok {
        return Err(refuse(
            "harness_unavailable",
            format!("role '{name}' cannot start on {}", host.machine),
        ));
    }
    if !hello.cwd_roots.iter().any(|root| cwd.starts_with(root)) {
        return Err(refuse(
            "remote_cwd_not_allowed",
            format!("{} is outside the roots {} allows", cwd.display(), host.machine),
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

/// The task's agent while it still runs on its host as journaled.
fn live(ctx: &Ctx, t: &Task) -> Result<Option<Term>> {
    let Some(address) = &t.terminal else {
        return Ok(None);
    };
    Ok(ctx
        .hc
        .get(address)?
        .filter(|term| term.live() && term.pid == t.pid && Some(term.created_ms) == t.created_ms))
}

/// The pinned host of a remote task, which must still be the core it ran on.
fn task_host(ctx: &Ctx, t: &Task) -> Result<Host> {
    let pinned = t.host.as_ref().context("task is not remote")?;
    let host = Host::pin(ctx, &pinned.machine)?;
    if host.core_id != pinned.core_id {
        return Err(refuse(
            "remote_identity_mismatch",
            format!(
                "{} is now pinned to another core than the one {} ran on",
                pinned.machine,
                t.id.as_str()
            ),
        ));
    }
    Ok(host)
}

/// The recorded destination and ownership of a live remote agent.
fn destination(state: &State, term: &Term, t: &Task) -> Result<()> {
    let space = t.space.as_deref().context("task has no space")?;
    if term.label("herdr.space") != Some(remote::local_of(space)) {
        return Err(refuse(
            "space_unavailable",
            "terminal destination differs from the recorded space",
        ));
    }
    if !place::owns_terminal(state, term, &t.id) {
        return Err(refuse("terminal_not_owned", "task terminal is not owned"));
    }
    Ok(())
}

/// Confirm with the host that `t`'s agent is still the bound incarnation.
pub(super) fn confirm(host: &Host, t: &Task) -> Result<()> {
    let verified = host.verify(t.id.as_str()).map_err(passed_on)?;
    if !verified.bound_to(t, &host.machine) {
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
    Ok(())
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
    let previous = place::predecessor(&state, &ws, a)?;
    if !remote::Machines::load(&ctx.paths)?
        .machines
        .contains_key(&machine)
    {
        return Err(refuse(
            "remote_not_enrolled",
            format!("machine {machine} is not enrolled in machines.json"),
        ));
    }
    let missing = |what: &'static str| refuse("no_space", what);
    let (space, cwd, space_label) = match (a.space.as_deref(), &previous) {
        (Some(id), _) => {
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
        (None, Some(p)) => (
            p.space.clone().ok_or_else(|| missing("predecessor has no space"))?,
            p.cwd.clone().ok_or_else(|| missing("predecessor has no cwd"))?,
            None,
        ),
        (None, None) => (
            w.space
                .as_ref()
                .ok_or_else(|| missing("workstream has no space"))?
                .id
                .clone(),
            w.cwd.clone().ok_or_else(|| missing("workstream has no cwd"))?,
            None,
        ),
    };
    let host = Host::pin(ctx, &machine)?;
    if let Some(p) = &previous {
        if p.host.as_ref().map(|h| h.core_id.as_str()) != Some(host.core_id.as_str()) {
            return Err(refuse(
                "remote_identity_mismatch",
                format!("{} is now pinned to another core", host.machine),
            ));
        }
    }
    let role_name = a
        .role
        .clone()
        .or_else(|| previous.as_ref().map(|p| p.role.clone()))
        .ok_or_else(|| refuse("role_invalid", "role required"))?;
    let (role, usage) = host_role(&host, a, &role_name, &cwd)?;
    if let Some(p) = &previous {
        let term = live(ctx, p)?.ok_or_else(|| {
            refuse(
                "remote_resume_unsupported",
                "the predecessor's remote agent is not running; a remote session cannot be resumed",
            )
        })?;
        return handover(
            ctx, c, a, &j, &host, rejected, p, term, &role, usage, input,
        );
    }

    let title = a.title.clone().unwrap_or_else(|| brief::title_of(input));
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
        r.r.r#type == ResType::Space && r.r.name == space && r.ws.as_ref() == Some(&ws) && !r.released
    });
    if !adopted {
        let mut r = ResourceRef::new(ResType::Space, space.clone());
        r.folder = Some(cwd.clone());
        r.label = space_label.clone();
        items.push(entry(Kind::ResAdopted(r)));
    }
    let mut intent = ResourceRef::new(ResType::Tab, id.as_str());
    intent.space = Some(space.clone());
    items.push(entry(Kind::ResIntent(intent)));
    l.append(&c.actor(), ctx.now(), items)?;
    drop(l);

    let mut args = remote::task_arg(id.as_str());
    args.extend([
        "--ws".into(),
        ws.as_str().into(),
        "--role".into(),
        role.name.clone(),
        "--cwd".into(),
        cwd.to_string_lossy().into_owned(),
        "--title".into(),
        title.clone(),
    ]);
    let prepared: Prepared = match host
        .call_as("prepare", &args, Some(input.as_bytes()))
        .map_err(passed_on)
    {
        Ok(p) => p,
        Err(e) => {
            // Nothing was launched: the task closes and its intent is released.
            place::launch_failed(ctx, &j, c, &ws, &id, &e)?;
            return Err(e);
        }
    };
    let spec = RunSpec {
        on: Some(host.machine.clone()),
        name: id.as_str().into(),
        cwd: cwd.clone(),
        labels: vec![
            ("herdr.space".into(), remote::local_of(&space).into()),
            ("coord.managed".into(), "1".into()),
            ("coord.role".into(), "delegate".into()),
            ("coord.ws".into(), ws.as_str().into()),
            ("coord.task".into(), id.as_str().into()),
            ("coord.origin".into(), host.origin.clone()),
        ],
        argv: prepared.argv.clone(),
    };
    // A failed or lost run reply may still have started the agent: the
    // intent stays for reconcile, which binds whatever runs and never runs twice.
    let term = match ctx.hc.run(&spec) {
        Ok(term) => term,
        Err(e) => return Err(run_failed(ctx, c, &ws, &id, &host, e)),
    };
    let incarnation = bind(&host, &id, &term).map_err(|e| anyhow::Error::new(PostLaunchError(e)))?;
    let mut tab = ResourceRef::new(ResType::Tab, term.address.clone());
    tab.space = Some(space.clone());
    j.lock()?.append(
        &c.actor(),
        ctx.now(),
        vec![
            entry(Kind::ResCreated(tab)),
            entry(Kind::TaskStarted {
                terminal: term.address.clone(),
                tab: None,
                tab_name: title.clone(),
                space: space.clone(),
                cwd: cwd.clone(),
                pid: term.pid,
                created_ms: term.created_ms,
                session: prepared.session.clone(),
                resumed: false,
                remote: Some(RemoteStart {
                    incarnation: super::kinds::Incarnation {
                        starttime: incarnation.starttime,
                        boot_id: incarnation.boot_id,
                    },
                    cli: prepared.cli.clone(),
                    result: prepared.result.clone(),
                }),
            }),
        ],
    )?;
    let tab = own_tab(ctx, &term.address, &title).map_err(PostLaunchError)?;
    let session = session(&host, &id, prepared.session.clone(), 10_000);
    j.lock()?.append(
        &c.actor(),
        ctx.now(),
        vec![entry(Kind::TaskLaunchDetails {
            terminal: term.address.clone(),
            tab: tab.clone(),
            session: session.clone().filter(|s| s.id.is_some()),
        })],
    )?;
    Ok(json!({
        "task": id,
        "state": "running",
        "terminal": term.address,
        "space": space,
        "tab": tab,
        "session": session.and_then(|s| s.id),
        "usage": usage,
        "host": host.host_ref(),
    }))
}

/// Bind the agent a lost run reply started, learning how it was told to
/// report from the host's idempotent `prepare` of the same brief.
pub(super) fn recover(
    host: &Host,
    t: &Task,
    cwd: &Path,
    input: &[u8],
    term: &Term,
) -> Result<(RemoteStart, Option<SessionRef>)> {
    let mut args = remote::task_arg(t.id.as_str());
    args.extend([
        "--ws".into(),
        t.ws.as_str().into(),
        "--role".into(),
        t.role.clone(),
        "--cwd".into(),
        cwd.to_string_lossy().into_owned(),
        "--title".into(),
        t.title.clone(),
    ]);
    let prepared: Prepared = host
        .call_as("prepare", &args, Some(input))
        .map_err(passed_on)?;
    let inc = bind(host, &t.id, term)?;
    Ok((
        RemoteStart {
            incarnation: super::kinds::Incarnation {
                starttime: inc.starttime,
                boot_id: inc.boot_id,
            },
            cli: prepared.cli,
            result: prepared.result,
        },
        prepared.session,
    ))
}

/// Bind a started terminal on the host and check it is the one hc reported.
fn bind(host: &Host, id: &TaskId, term: &Term) -> Result<HostIncarnation> {
    let mut args = remote::task_arg(id.as_str());
    args.extend([
        "--terminal".into(),
        remote::local_of(&term.address).to_owned(),
    ]);
    #[derive(Deserialize)]
    struct Bound {
        incarnation: HostIncarnation,
    }
    let bound: Bound = host.call_as("bind", &args, None).map_err(passed_on)?;
    let inc = bound.incarnation;
    anyhow::ensure!(
        Some(inc.pid) == term.pid
            && inc.created_ms == term.created_ms
            && inc.terminal == remote::local_of(&term.address),
        "host bound another process than the one started"
    );
    Ok(inc)
}

/// Record why a remote run gave no terminal; the intent stays.
fn run_failed(
    ctx: &Ctx,
    c: &Caller,
    ws: &WsId,
    id: &TaskId,
    host: &Host,
    e: anyhow::Error,
) -> anyhow::Error {
    match error_kind(&e) {
        Some("name_taken") => refuse(
            "name_taken",
            format!(
                "a terminal named {} already runs on {}; reconcile adopts it without a second launch",
                id.as_str(),
                host.machine
            ),
        ),
        Some("unavailable") => {
            let finding = Kind::ReconcileFinding {
                code: "remote_unreachable".into(),
                summary: format!(
                    "{} became unavailable while starting {}; its intent is kept",
                    host.machine,
                    id.as_str()
                ),
            };
            if let Err(e) = place::append(ctx, c, Some(ws.clone()), Some(id.clone()), finding) {
                return e;
            }
            refuse(
                "remote_unreachable",
                format!("{} became unavailable while starting the task", host.machine),
            )
        }
        _ => anyhow::Error::new(PostLaunchError(e)),
    }
}

/// Wait for the terminal's app tab and name it after the task.
fn own_tab(ctx: &Ctx, address: &str, title: &str) -> Result<Option<String>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let tab = loop {
        if let Ok(snapshot) = ctx.app.ls() {
            if let Some((_, tab)) = snapshot.tab_of(address) {
                break Some(tab.id.clone());
            }
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    if let Some(tab) = &tab {
        ctx.app
            .command("tab.rename", json!({"id": tab, "name": title}))?;
    }
    Ok(tab)
}

/// The task's session with the id the host discovered, if any.
pub fn session(host: &Host, id: &TaskId, base: Option<SessionRef>, wait_ms: u64) -> Option<SessionRef> {
    let mut base = base?;
    if base.id.is_some() {
        return Some(base);
    }
    let mut args = remote::task_arg(id.as_str());
    args.extend(["--wait-ms".into(), wait_ms.to_string()]);
    if let Ok(reply) = host.call("session", &args, None) {
        base.id = reply["session_id"].as_str().map(str::to_owned);
    }
    Some(base)
}

/// Rung 1 with a running remote predecessor: its agent takes the brief as
/// its next turn under the new task.
#[allow(clippy::too_many_arguments)]
fn handover(
    ctx: &Ctx,
    c: &Caller,
    a: &cli::TaskStart,
    j: &Journal,
    host: &Host,
    rejected: &[Rejected],
    p: &Task,
    term: Term,
    role: &HelloRole,
    usage: Value,
    input: &str,
) -> Result<Value> {
    let state = j.read_state()?;
    destination(&state, &term, p)?;
    place::send_guard(&term)?;
    confirm(host, p)?;
    let ws = p.ws.clone();
    let id = {
        let w = state.workstreams.get(&ws).context("unknown workstream")?;
        TaskId::new(&ws, w.tasks.iter().map(TaskId::n).max().unwrap_or(0) + 1)
    };
    let title = a.title.clone().unwrap_or_else(|| brief::title_of(input));
    let cwd = p.cwd.clone().context("predecessor has no cwd")?;
    let mut args = remote::task_arg(id.as_str());
    args.extend([
        "--ws".into(),
        ws.as_str().into(),
        "--role".into(),
        p.role.clone(),
        "--cwd".into(),
        cwd.to_string_lossy().into_owned(),
        "--handover".into(),
    ]);
    let prepared: Prepared = host
        .call_as("prepare", &args, Some(input.as_bytes()))
        .map_err(passed_on)?;
    let text = prepared
        .send_text
        .clone()
        .context("host prepared no hand-over text")?;
    let previous_start = p.remote.clone().context("predecessor has no remote start")?;
    let _guard = ctx.terminal_lock(&term.address)?;
    let mut l = j.lock()?;
    let state = l.state();
    let w = state
        .workstreams
        .get(&ws)
        .filter(|w| w.state == WsState::Open)
        .ok_or_else(|| refuse("ws_not_open", "workstream is not open"))?;
    if w.tasks.iter().any(|t| *t == id) {
        return Err(super::error::not_ready(
            "task_busy",
            "another task was placed meanwhile; retry",
        ));
    }
    if !place::owns_terminal(state, &term, &p.id) {
        return Err(refuse("terminal_not_owned", "predecessor terminal is not owned"));
    }
    let follows = place::followed_task(state, a, Some(p))?;
    let brief_path = ctx.paths.brief(id.as_str());
    std::fs::write(&brief_path, input)?;
    let entry = |kind: Kind| (Some(ws.clone()), Some(id.clone()), kind);
    let space = p.space.clone().context("predecessor has no space")?;
    l.append(
        &c.actor(),
        ctx.now(),
        vec![
            entry(Kind::TaskPlaced {
                rung: a.rung,
                reason: a.reason.clone(),
                rejected: rejected.to_vec(),
                role: role.name.clone(),
                harness: role.harness.clone(),
                model: role.model.clone(),
                effort: role.effort.clone(),
                title: title.clone(),
                brief: brief_path.clone(),
                session_of: Some(p.id.clone()),
                session: p.session.clone(),
                request: a.request.clone(),
                follows,
                role_hash: String::new(),
                brief_bytes: input.len() as u64,
                host: Some(host.host_ref()),
                usage: Some(usage.clone()),
            }),
            (
                Some(ws.clone()),
                Some(p.id.clone()),
                Kind::TaskClosed {
                    reason: format!("superseded by {}", id.as_str()),
                    outcome: Some(TaskOutcome::Superseded),
                },
            ),
            entry(Kind::TaskStarted {
                terminal: term.address.clone(),
                tab: p.tab.clone(),
                tab_name: title.clone(),
                space: space.clone(),
                cwd,
                pid: term.pid,
                created_ms: term.created_ms,
                session: p.session.clone(),
                resumed: true,
                remote: Some(RemoteStart {
                    incarnation: previous_start.incarnation,
                    cli: prepared.cli,
                    result: prepared.result,
                }),
            }),
            entry(Kind::TaskSent {
                message: brief_path,
                via: SendVia::Send,
                terminal: term.address.clone(),
                started: None,
            }),
        ],
    )?;
    drop(l);
    let labels = [("coord.task", id.as_str()), ("coord.ws", ws.as_str())];
    // The host binds the agent afresh right before the send; it must still be
    // the predecessor's journaled incarnation.
    let delivered = ctx
        .hc
        .label(&term.address, &labels)
        .and_then(|()| bind(host, &id, &term))
        .and_then(|inc| {
            if remote::journaled(p).as_ref() == Some(&inc) {
                Ok(())
            } else {
                Err(refuse(
                    "incarnation_mismatch",
                    format!(
                        "the agent of {} on {} is not the one started",
                        p.id.as_str(),
                        host.machine
                    ),
                ))
            }
        })
        .and_then(|()| ctx.hc.send(&term.address, &text).map(drop));
    if let Err(e) = delivered {
        let attention = Kind::TaskAttention {
            state: AttentionState::Error,
            msg: Some(format!("handover failed: {e}")),
        };
        place::append(ctx, c, Some(ws.clone()), Some(id.clone()), attention)?;
        return Err(e);
    }
    if let Some(tab) = &p.tab {
        ctx.app
            .command("tab.rename", json!({"id": tab, "name": title}))?;
    }
    Ok(json!({
        "task": id,
        "state": "running",
        "terminal": term.address,
        "space": space,
        "tab": p.tab,
        "session": p.session.as_ref().and_then(|s| s.id.clone()),
        "usage": usage,
        "host": host.host_ref(),
    }))
}

/// A follow-up to a remote task's running agent. A remote session is never
/// resumed cold, and nothing is sent unless the host confirms the agent.
pub fn task_send(
    ctx: &Ctx,
    c: &Caller,
    j: &Journal,
    state: &State,
    t: &Task,
    text: &str,
) -> Result<Value> {
    let host = task_host(ctx, t)?;
    let start = t.remote.as_ref().ok_or_else(|| {
        refuse(
            "remote_resume_unsupported",
            "the remote agent never started; a remote session cannot be resumed",
        )
    })?;
    let term = match t.state {
        TaskState::Dormant | TaskState::Placed => None,
        _ => live(ctx, t)?,
    }
    .ok_or_else(|| {
        refuse(
            "remote_resume_unsupported",
            "the remote agent is not running; a remote session cannot be resumed",
        )
    })?;
    destination(state, &term, t)?;
    let message = brief::follow_up(text, &start.cli, &start.result);
    let path = ctx.paths.brief(&format!(
        "{}-followup-{}",
        t.id.as_str(),
        state.last_seq + 1
    ));
    place::send_to_terminal(ctx, c, j, t, &term, &path, &message, &|| confirm(&host, t))
}
