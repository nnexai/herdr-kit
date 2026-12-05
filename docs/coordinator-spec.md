# Coordinator: spec

Status: final for the first version. Facts marked *(verified)* were observed on
a live hc / herdr-app install on 2026-11-13; everything else is a decision.

## 1. Purpose

One agent, the **coordinator**, is the person's single point of contact for
parallel work. It decides where work goes (an existing agent, a new tab, a new
worktree, a new project), hands it to **delegates**, tracks it, and cleans up.
It does no project work itself.

Goals:

- The coordinator's session is disposable; nothing important lives only in it.
- Work-agnostic: the system knows tasks, placements and resources, not kinds of work.
- Nothing the person created is ever closed or removed.
- Everything that happens is recorded, readable by the person and by agents.
- Harness-agnostic; omp is the first supported harness.

Non-goals for the first version: several coordinators, quota-aware
scheduling, and remote machines beyond [remote delegates](#remote-delegates).

## 2. Concepts

| Term | Meaning |
|---|---|
| Workstream | A line of work with one delivery target. Owns resources. |
| Task | One brief given to one agent session inside a workstream. Owns nothing except possibly a tab. |
| Resource | A space, worktree, branch or tab. Either `owned` (created by this system) or `adopted` (the person's). |
| Journal | Append-only record of everything. The source of truth. |
| Watcher | A small process that turns hc status changes and timeouts into journal events and nudges. |
| Scout | A read-only subagent the coordinator uses to gather context for a placement decision. |

A follow-up is a new task in an existing workstream, so it cannot create a
space. Only opening a workstream can create a space or worktree.

### States

- Workstream: `open → closed → cleaned`, or `closed (retained: <reason>)`.
- Task: `placed → running → reported(done | blocked | question) → closed`.
  A task whose agent is gone but whose session is recorded is `dormant`, not an error.

## 3. Storage

Location: `<data-dir>/coord/` (same data dir as the rest of herdr-kit).

```
coord/
  journal/2026-11.jsonl   append-only, one JSON object per line, one file per month
  state.json              derived by folding the journal; a cache, safe to delete
  lock                    flock for appends and state rebuilds
  briefs/<task>.md        the exact brief each delegate received
  results/<task>.md       long results written by delegates
  artifacts/<ws>/<task>/  bounded atomic local copies staged from delegate report attachments (0o600)
  sessions/<task>/        harness session storage, where the harness allows it
  config.json             watcher timings and the coordinator role (local)
  roles/<name>.md         this machine's roles and built-in overrides (local)
  extensions.json         this machine's helper commands for the coordinator (local, optional)
  machines.json           enrolled delegate hosts (origin, local, optional)
  remote-keys/<machine>.key  pairing keys of enrolled hosts (origin, 0600 in 0700)
  remote-drain/<task>.lock   serializes a remote task's drains and its close (origin)
  delegate.json           enrolled origins (delegate host, local, optional)
  origin-keys/<origin>.key   pairing keys of enrolled origins (delegate host, 0600 in 0700)
  remote/<origin>/<task>/ a delegate host's prepared brief, dispatch mark, launch record (binding), seal and outbox
```

The journal is the only thing written by hand-off points; `state.json` is
rebuilt from it. Journal files are never deleted automatically.

Every entry has `seq`, `ts`, `actor` (`coordinator`, `task:<id>`, `watcher`,
`user`, `cli`) and `kind`. Kinds:

| Group | Kinds |
|---|---|
| Workstream | `ws.opened` (title, repo, delivery target), `ws.closed`, `ws.cleaned`, `ws.retained` |
| Task | `task.placed` (rung, rejected rungs with reasons, role, model, brief path), `task.started` (terminal, tab, session ref), `task.reported`, `task.progress`, `task.closed`, `task.dormant` |
| Resource | `res.intent`, `res.created`, `res.adopted`, `res.release_checked` (each check and its result), `res.released` |
| Watcher | `nudge.sent`, `task.stalled`, `reconcile.finding`, `watcher.started`, `watcher.stopped` |
| Coordinator | `coord.session_started`, `coord.session_ended` (reason), `inbox.drained` (cursor), `decision` (what, why, tier), `question.asked`, `question.answered`, `scout.result` |
| Person | `instruction.set` (standing instruction), `thread.opened`, `thread.closed`, `correction` (what the person overrode and why), `artifact.pruned` (explicit deletion/pruning of staged report attachments) |

`res.intent` is written before a resource is created and `res.created` after,
so a crash in between leaves a recorded intent that reconcile can resolve.

`correction` is the main signal for tuning: it marks each time the person
overrode a placement, a model choice or a cleanup.

## 4. Command surface

The independent capability CLI is `kit-coord <verb>`. It does not require an installed manager, usage package or the herdr-kit layout. The agents never
compose `hc`, `herdr-app` or `git worktree` commands for structure; they
decide, and the CLI executes and records in one step.

| Caller | Verbs |
|---|---|
| Person / mod | `up`, `down`, `status`, `restart`, `board --json`, `log [--since] [--ws] [--task]`, `explain <task\|ws>`, `artifacts list\|read\|preview\|open\|reveal\|delete\|prune`, `roles [--guidance]`, `ext [name]` |
| Coordinator | `inbox` (events after the cursor), `inbox ack <seq>`, `ws open\|close\|list`, `task start`, `task send`, `task close`, `release <ws>`, `decide`, `ask`, `instruct`, `thread`, `handoff`, `artifacts list\|read\|preview`, `roles`, `ext [name]` |
| Delegate | `report done\|blocked\|question\|progress [--result <file>] [--attach <file>]... [--attach-ref <file>]...`, `note` |
| Watcher | `watch` |

Caller identity comes from `$HC_TERMINAL_ID` and that terminal's labels
(`coord.role`, `coord.task`). A delegate can therefore write only to its own
task, and needs no ids in its brief.

## 5. Placement

`task start` takes the decision as arguments and refuses a higher rung without
a recorded reason for each lower one.

1. Same session, live or resumed.
2. Same space, new tab and agent.
3. An existing space of another workstream or the main checkout, for work that needs no isolation.
4. New worktree, only for parallel conflicting edits in one repo.
5. New project.

Before deciding, the coordinator may run scouts. A scout is read-only, answers
"which candidate fits, with what evidence", and its answer is journaled as
`scout.result`. If a scout cannot decide, the coordinator asks the person.

`state.json` carries a project registry (repo path, one-line purpose) and a
current summary per workstream, so most follow-ups resolve without a scout.

### Mechanics *(verified unless noted)*

- Terminals are started with `hc run --bg --no-parent --keep --label herdr.space=<id> --label coord.managed=1 --label coord.task=<id>`.
  An unqualified space id must name a uniquely visible local space for placement or cold resume. Live sends use the recorded ownership and Core terminal destination without requiring the desktop. A machine-qualified id (`<machine>/<id>`) places a remote delegate on an enrolled machine (see [Remote delegates](#remote-delegates)); any other federated space is refused. An unavailable or ambiguous space is refused rather than launched locally.
  This does not move the person's view, also with a real omp agent. `herdr-app do space.new` and `tab.new` do, and are not used for background work.
- The CLI calls `hc` with `HC_TERMINAL_ID` unset. Otherwise hc wraps messages in `<hc from="…" reach="hc send … when done or stuck">`, which tells the delegate to report by typing into the sender instead of through `kit-coord report`.
- The delegate's own shell has `HC_TERMINAL_ID` set to its address, which is what `kit-coord report` uses to identify the caller.
- Reusing the id of a space that was closed recreates that space.
- A new space's id is generated before creation (`sp` + 32 hex) and written in `res.intent` first.
- Spaces and tabs are renamed by id afterwards. An owned worktree space is named `<repo> · <workstream title>`; a tab is named after its task.
- The tab id is looked up through `herdr-app ls` by terminal address.
- Worktrees are created with `git worktree add` under `~/.herdr/worktrees/<repo>/<branch-slug>`, the path convention of Herdr's shipped worktree dialog, so that dialog lists them too.
- `--no-parent` means a coordinator restart does not end delegates.

### Roles and models

The coordinator picks a **role** that combines standing instructions with a
harness and model selector. Match the task's discipline first, then its
openness; honor the person's requested OMP role or explicit model rather
than treating `@slow` as the design model. A role file in
`<data-dir>/coord/roles/<name>.md` contains front matter with the harness,
start and resume commands, placeholders (`{session_dir}`, `{session_id}`,
`{brief}`), and a body with standing instructions.

hc's own templates were tested and are not used: their command is fixed text,
so a per-task session folder cannot be passed, and they always add the
`<hc from … reach …>` wrapper described above.

Only a portable baseline is built into herdr-kit; each machine's role set is
local. A file in `roles/` adds a role or overrides the built-in of the same
name and is never written by updates; `kit-coord roles --defaults` prints the
built-ins for comparison. Setting up a machine, including a Copilot-only
example role set, is described in
[machine setup](coordinator/machine-setup.md).

| Built-in | Harness | Model | Session | Steering | Used for |
|---|---|---|---|---|---|
| `coord-main` | `omp` | harness default | `dir` | `true` | The coordinator; its body is added to the built-in coordinator instructions as local notes |
| `coord-default` | `omp` | harness default | `dir` | `true` | General delegate for any task |

Two front-matter fields are for the coordinator, not the agent:
`description` (one line: what the role is for, with cost and subscription
notes) and `fallback` (space-separated roles to use instead, in order, when
the role's subscription is exhausted; a role cannot fall back to itself).

A role is **available** when the first word of its start command (its resume
command for a cold resume) is an executable on the `PATH` kit-coord runs
with; a first word containing a placeholder or a relative path depends on the
launch directory and is not checked. `kit-coord task start`, a cold-resume
`task send` and the coordinator launch refuse an unavailable role with
`harness_unavailable` and the reason (for example `agy is not installed (not
found on PATH)`) before anything is placed or launched. `restart` and
handoffs check the coordinator role before ending the running coordinator and
launch the role they checked; `up` checks it only when it starts one, so
watcher repair still works.

The coordinator's first message includes "Roles on this machine", derived
from the effective role files at session start: every available role except
the coordinator role, with its description, harness, model (and the resolved
OMP model role), subscription provider, steering and resumability, and the
fallbacks that are themselves available. Unavailable or invalid roles are
left out and counted in one line pointing at `kit-coord roles`. `kit-coord
roles --guidance` prints the same text.

`kit-coord roles` lists effective roles as JSON (`source`: `builtin`, `file`, or
`override`, `available`, `unavailable_reason`, `description`, `fallback`,
resolved harness, model, `resolved_model`, effort, session mode,
start/resume/trust commands, resumability, `steering`, prompt `body`, and live
per-role subscription `usage` read via `kit_core::usage` from the shared
`<data-dir>/usage/snapshot.json` cache). `kit-coord roles <name>` returns
that single role as JSON without launching a delegate; `kit-coord roles
--defaults [name]` inspects the shipped defaults offline.

`kit-coord task start` checks the target role's subscription usage before
placing or launching: if `usage.status` is `exhausted` or `not_signed_in`, it
refuses with `subscription_exhausted` or `subscription_not_signed_in` (including
blocking window and reset timing) unless `--allow-exhausted` is explicitly
passed. On steering-enabled `agy` roles (`steering: true`), `kit-coord` merges
`{"queuedMessages":"send-immediately"}` with any per-launch `trustedWorkspaces`
into a single `--settings` JSON object so `kit-coord task send` steers working
`agy` delegates mid-turn reliably.

To set up, edit, or remove roles via the CLI (validated before atomic write;
`harness_defaults()` supplies start, resume, session, trust and steering
defaults for `omp`, `agy`, `claude`, `codex` and `copilot`):

```sh
kit-coord roles create <name> --from <role> --model <m> [--effort <e>] [--steering true|false] [--description <text>] [--fallback "<role> <role>"] [--prompt <text> | --prompt-file <path|->]
kit-coord roles create <name> --harness claude --model sonnet [--start ...] [--resume ...] [--session ...] [--trust ...]
kit-coord roles edit <name> [--model <m> | --clear-model] [--effort <e> | --clear-effort] [--steering true|false] [--description <text> | --clear-description] [--fallback <roles> | --clear-fallback] [--harness ...] [--start ...] [--resume ... | --clear-resume] [--session ...] [--trust ... | --clear-trust] [--prompt <text> | --prompt-file <path|->]
kit-coord roles reset <name>    # revert a built-in override
kit-coord roles delete <name>   # remove a custom file role
```

Editing a built-in creates an override file in `<data-dir>/coord/roles/<name>.md`. Both the person (including the Coordinator dialog's Roles menu) and the coordinator can manage roles; delegates are read-only.

#### Custom roles, models and effort

Model and effort are plain front-matter config fields in a role file
(`<data-dir>/coord/roles/<name>.md`), so changing a model or effort level does
not require editing the `start` or `resume` command template. For example,
`<data-dir>/coord/roles/coord-research.md`:

```md
---
harness: omp
model: @research
start: omp --session-dir {session_dir} {brief}
resume: omp --session-dir {session_dir} --resume {session_id} {brief}
session: dir
---
Research the brief's question. Separate observed evidence from inference,
compare alternatives and put findings and sources in the named results file.
```

Or for Antigravity CLI (`agy`) or Claude Code (`claude`) with a specific model
and optional `effort` (`low`, `medium`, `high`, `xhigh`, `max`):

```md
---
harness: agy
model: gemini-4-neon-high
effort: high
start: agy -i {brief}
resume: agy --conversation {session_id} -i {brief}
session: agy-conversation
trust: --settings '{"trustedWorkspaces":[{cwd_json}]}'
---
Standing instructions for this role.
```

```md
---
harness: claude
model: sonnet
effort: medium
start: claude --session-id {session_id} {brief}
resume: claude --resume {session_id} {brief}
session: preset
---
Standing instructions for this role.
```

For known harnesses, `kit-coord` injects the native flag into `start` (never
`resume`, so resumed sessions keep their original model): `--model` for `omp`,
`agy`, `claude` and `copilot`; `-m` for `codex`; `--effort` for `agy` and
`claude`; `--thinking` for `omp`. Custom harnesses can reference `{model}` and
`{effort}` placeholders directly in `start`; `{model}` and `{effort}` are
rejected in `resume` so role edits cannot alter a resumed session's model.
Specifying `model` or `effort` in both front matter and `start` (including
`--flag=value` and compact `-mVALUE` spellings), or passing an invalid effort
level for a known harness, is rejected when parsing the role.

The person must have any referenced OMP model role configured in OMP. Select a
role with `--role <name>`. Copy the relevant delegate instructions as the body,
adapting them to the work; the reporting contract is added by the CLI.
Alternatively, a same-name file in `roles/` overrides a built-in while
remaining untouched by updates. These are trusted command templates, not shell
scripts: arguments are split and placeholders expanded without shell evaluation.

There is no separate `task start --model` override: role files are the single
source of the launch command, model/effort config, standing instructions and
role hash. This keeps a model preference reusable rather than requiring it on
every task.

OMP `@role` references are OMP-specific; they are not passed to `agy`, `codex`,
Claude Code or Copilot. When selecting another harness, use that harness's
native model name, effort level (if supported), session mode and resume syntax
(see the harness table below).

#### Resume, escalation and measurements

A resumed session keeps its model: `--session-of <task>` requires the same
role and uses its resume command, without `--model` in the shipped roles.
Do not use resume or edit a role file to switch an existing session's model.
Escalation after `blocked` or failed acceptance starts a new session on the
appropriate role in the same space, with `--follows <task> --relation
escalation` and the previous result path in the brief.

`task.placed` records the role name, content hash, harness and the model
selector from the command (`@design`, not the provider model OMP resolves).
On a cold resume the command has no model flag, so that event's model field
is absent; follow `session_of` to the original placement. `kit-coord stats --json`
groups by role and role hash (also rung and release), not by resolved model.
Distinct named roles keep choices visible, but changing OMP's `@design`
mapping does not change the role hash or provide per-provider-model statistics.
Use the harness's own session/usage records for that distinction.

### Harness contract

| Capability | Required | If missing |
|---|---|---|
| hc can start it and send it text | Yes | Not usable |
| Reports working / idle / blocked to hc | Yes | Not usable |
| Can run a shell command | Yes | Not usable |
| Session can be located and resumed | No | Its tab stays open until the workstream closes |
| Model selectable at start | No | Runs on its default |

The first message is delivered either as the harness's start argument, when
the role's start command contains `{brief}`, or by waiting for the agent to
be ready and sending it.

omp *(verified with `gpt-6-luna`)*:

- Start: `omp --model <m> --session-dir <coord>/sessions/<task> "<first message>"`. The message is delivered, and hc reports `working` then `done`.
- The session folder then holds one `<timestamp>_<id>.jsonl`; the id is read from that file name and journaled in `task.started`.
- Resume: `omp --session-dir <same> --resume <id> "<message>"`. The earlier conversation is available and the model is unchanged without passing `--model`.

Other harnesses *(codex 0.166/0.168, Claude Code 2.1.322, Copilot CLI 1.0.103 verified 2026-11-13; Antigravity CLI `agy` 1.5.14 launch, `hc` status, `HC_TERMINAL_ID`, and transcript storage observed live 2026-11-21; `agy` 1.5.14 per-session `--settings` workspace pre-trust verified live 2026-11-22)*:

| | omp | agy | claude | codex | copilot |
|---|---|---|---|---|---|
| Start with first message | positional | `-i "<msg>"` | positional | positional | `-i "<msg>"` |
| Model | `--model` | `--model` | `--model` | `-m` | `--model` |
| Effort | `--thinking` | `--effort` (`low\|medium\|high\|xhigh\|max`) | `--effort` (`low\|medium\|high\|xhigh\|max`) | n/a | n/a |
| Status reported to hc | yes (`app: "omp"`) | yes (`app: "antigravity"`) | yes | yes | yes in 2 of 3 runs; one run reported nothing at all |
| Session id | read from the file in `--session-dir` | discovered from step-0 `USER_INPUT` in `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl` (fallback `transcript.jsonl`) matching the task's unique result/brief path | chosen up front with `--session-id <uuid>` | read from `session_meta` in the newest `~/.codex/sessions/**/rollout-*.jsonl` whose `cwd` matches | chosen up front with `--session-id <uuid>` |
| Resume | `--resume <id> "<msg>"` | `--conversation <id> -i "<msg>"` | `--resume <id> "<msg>"` | `codex resume <id> "<msg>"` | `--resume <id> -i "<msg>"` |
| History and model kept on resume | yes | designed (unverified live) | yes | yes | yes |
| Mid-turn steering (`task send` while `working`) | yes (`delivery: "steering"`) | refused (`steering_unsupported`) | refused (`steering_unsupported`) | refused (`steering_unsupported`) | refused (`steering_unsupported`) |
| `HC_TERMINAL_ID` in the agent's shell | yes | yes | yes | yes | not shown: the shell call was denied by a local pre-tool hook |
| Start-up dialogs seen | none | workspace trust (`trustedWorkspaces` in `settings.json`) | folder trust | update offer | folder trust, on every start |

### Start-up dialogs

A harness can stop at a dialog before its first turn: folder trust (claude,
copilot, agy for untrusted workspaces) or an update offer (codex). Owned
worktrees are new folders, so this is the normal case there, not an exception.
During such a dialog hc showed no status at all (claude, codex) or `idle`
(copilot), never `blocked`, and `hc send` typed into it: in the probe a sent
line accepted codex's update offer and codex updated itself.

Rules that follow:

- The first message always goes in the start command, never as a send after launch.
- Nothing is ever sent to a terminal until it has completed its first turn (`turn` ≥ 1). This applies to nudges and to `task send`.
- Once ready, a working OMP delegate accepts `task send` immediately as a
  paste-plus-Enter steering message, guarded by `hc send --if working`.
  JSON distinguishes `delivery: "steering"` / `steered: true` from
  `delivery: "new_turn"` / `steered: false`. Non-OMP harnesses (`agy`, `claude`,
  `codex`, `copilot`) refuse mid-turn `task send` while `working` with exit 4
  and error code `steering_unsupported` so the coordinator waits until the
  delegate is settled (`idle` or `done`), where `task send` delivers
  `delivery: "new_turn"`, or resumes when dormant. Blocked/permission prompts
  remain person-owned and refuse delivery with `agent_blocked` (exit 3); no
  force flag is used.
- A task whose terminal has not reached `working` within 30 s of launch gets `task.start_blocked`. It shows on the board as needing the person. The system never types into start-up dialogs or permission prompts, never approximates prompt checks with screen reads or timeouts, and has no trust-keystroke command.
- Role files may carry verified, narrowly scoped harness-native `trust:` flags that avoid start-up trust dialogs without persisting workspace trust changes (`codex`'s per-launch `-c` override and `agy`'s per-session `--settings '{"trustedWorkspaces":[{cwd_json}]}'` override for already-trusted repositories).

### Folder trust for owned worktrees *(verified)*

Tested with a main repo in one place and its worktree in another, as owned
worktrees are laid out.

| Harness | New worktree asks? | What removes the question |
|---|---|---|
| omp | No | Nothing needed |
| agy | Yes, for any workspace path not listed in `settings.json` `trustedWorkspaces` (parent-folder and repo-root trust are not inherited) | Per-session `--settings '{"trustedWorkspaces":["<launch cwd>"]}'` (never saved to `~/.gemini/antigravity-cli/settings.json`). Merges top-level settings keys (preserving `model`, `colorScheme`, `toolPermission`, `allowNonWorkspaceAccess`, `altScreenMode`) while scoping `trustedWorkspaces` to the delegate's launch directory only. Applied via an `agy` role's `trust:` flags (the `harness_defaults()` value for `agy`) only when the workstream's repo is already trusted by the person and the resolved launch directory belongs to that repository. |
| codex | Yes, in any git repo not yet trusted. Trust of a parent folder is not inherited. | Trust belongs to the repository root, so a worktree of a trusted repo does not ask. Per launch, without saving anything: `-c 'projects={ "<repo root>" = { trust_level = "trusted" } }'` |
| claude | Yes. Being a worktree of a trusted repo does not help. | Trust of a parent folder is inherited: trusting the worktree root once covers every worktree below it |
| copilot | Yes | A remembered folder covers its subfolders, and also a worktree elsewhere whose main repo is inside a remembered folder. `--trust-folder` is prompt-mode (`-p`) only (not interactive `-i`), and `COPILOT_ALLOW_ALL=true` approves all tools as well |

Consequences:

- omp needs nothing.
- agy: the role's start and resume commands pass `--settings '{"trustedWorkspaces":[{cwd_json}]}'` for the delegate's own launch directory only when the workstream's repo is one the person already uses with the system and the resolved launch directory belongs to that repository (either a coordinator-created worktree or a checkout/worktree of the same repository); this merges onto the user's other settings for that session only and never modifies `~/.gemini/antigravity-cli/settings.json`. Untrusted repos and placements into other directories omit the flag and surface as `task.start_blocked` for the person.
- codex: the role's start and resume commands pass the trust override for the repo root under the same rule—only when the workstream's repo is one the person already uses with the system and the resolved launch directory belongs to that repository; this saves nothing to codex's config.
- claude: `kit-coord up` checks whether the worktree root (`~/.herdr/worktrees`) is trusted and, if not, reports it as a one-time setup step for the person. The system does not write claude's config.
- copilot: no step is needed when the main repo is already remembered; otherwise the task surfaces as `task.start_blocked`.
- Trust is a decision about running a repo's own hooks and settings, so the system never grants it for a repo the person has not worked in.

## 6. Events and the watcher

Data is pulled; wake-ups carry no payload.

- Delegates append `task.reported` through `kit-coord report`.
- The coordinator keeps a cursor. `kit-coord inbox` returns everything after it; `inbox ack` advances it.
- The watcher follows `hc events --label coord.managed=1`. Each line is `{params: {type, terminal, seq, data}}`; it uses `status`, `turn`, `created`, `finished`, `removed` and `labels`, and ignores `title`, which was about 90% of lines in the probe. A `turn` event marks the end of a turn.
- hc reports four resting or active states for an agent: `idle`, `working`, `blocked`, `done`. `done` means the turn ended while nobody was looking at the tab, which is the normal case for a delegate. "Settled" below means `idle` or `done`.
- Rules:

| Condition | Action |
|---|---|
| Coordinator settled for 10 s and waking events are undrained | Send `inbox: <n> new` to `coordinator` |
| Delegate task `running`, turn ended 60 s ago, no report | Nudge the delegate once to report |
| Still no report 5 min after the nudge | Append `task.stalled` |
| Delegate `blocked` or `error` | Append an event; never type into it |
| Terminal without `coord.managed` appears in an owned space | Mark the space `retained: in use by person` |
| Slow tick | Reconcile: journal against `hc ls`, `herdr-app ls`, `git worktree list` |

`progress` never causes a nudge. The three durations are starting values and
settings; the journal's nudge and stall counts are the basis for changing them.

Before sending, the watcher checks the state itself and sends without `--if`:
`hc send --if idle` refuses an agent in `done` *(verified)*. hc holds sends
while the person has an unfinished draft and refuses to type into a blocked
program *(documented by hc)*, so nudges do not collide with the person typing.

The watcher holds no state of its own; it can be killed and restarted freely.

### Running the watcher

herdr-kit has had no daemon so far. The watcher keeps to that spirit: it is a
subcommand of the same tool, run as an hc terminal, so hc keeps it alive, its
output is readable with `hc read`, and it is visible like any other terminal.

- `kit-coord up` starts it if absent; a lock makes it single-instance.
- It writes a heartbeat. `kit-coord status` reports a stale heartbeat, and the status bar shows it.
- After a reboot, hc may restore kept terminals as shells instead of re-running programs, so `kit-coord up` repairs the coordinator and watcher. The tested private core restart preserved live programs and `kit-coord up` correctly made no duplicates. See "Autostart" below.

### Durable person-attention episodes

`task.attention blocked` and delegate `report blocked|question` open one
journal-derived task item, independent of the inbox acknowledgement cursor.
Repeated blocked signals update that episode's text without resetting its
start time or reminder history. Dialog/startup **Needs you** includes the
episode. Board CLI task JSON exposes `needs_you`; the task's lifecycle `state`
remains separate. The existing
status count and compact bar icon retain the attention indication.

Attention clear, a non-blocked report, task close, coordinator `task send`,
or answering a question linked to the episode resolves the open item.
Progress does not imply resolution. A question answers only the report it
was asked about: when the delegate reported again before the person
answered, the task stays blocked with the newer report. Questions linked to
that episode also close when a task-state change resolves it. A `task send`
answers only what the journal held when it was sent: a question or blocked
report recorded after that, even while the follow-up is delivered, stays
open with the questions asked about it. A later blocked episode gets its own
start time and schedule.

The first coordinator reminder is due after 600 seconds. Subsequent gaps
double (1200, 2400, 4800, 9600), capped at 14400 seconds. This starts slowly
enough for normal coordinator handling and becomes quiet during long absences.
`task.blocked_reminder` records a successful coordinator delivery, including
task and episode sequence. Its count and timestamp are replayed from the
journal; computing a send or failed delivery never consumes the interval.
An overdue episode is delivered once, not once per missed interval.
Reminder turns use the normal coordinator terminal lock/readiness checks.
They do not create a new inbox item or send a push alert to the person.

`ask --task TASK` (or `decide --tier ask --task TASK`) links the explicit
person-facing question to the episode as it reads then; while it is open,
the episode needs no coordinator reminder. The task item and its linked
question count only once in Needs you, and the item offers that question's
options and answer. Once the delegate revised what it asks, an older open
question is shown on its own with its options, the item offers no answer,
and reminders resume until the person is asked about the new revision.
Every Needs you view (the CLI board, the coordinator dialog and the Deck)
merges a task item with a question only through this link, the item's
`qid`: an unlinked item is shown beside any open question of its task,
without options or an answer of its own.
Person attention is a persistent, non-repeating bar indication, not a ping.


### Autostart and the status icon

- Autostart is a setting, on by default once the coordinator has been enabled with a first `kit-coord up`. `kit-coord down` turns it off.
- With autostart on, the mod runs `kit-coord up` at app start.
- The status bar carries a small coordinator icon with three states: running, not running, degraded (watcher heartbeat stale, or coordinator terminal missing). Clicking it when not running or degraded runs `kit-coord up`; clicking it when running opens the board.
- The mod calls `kit-coord up` for autostart and on a click, and otherwise only reads (`kit-coord status`, `kit-coord board`, `kit-coord log`). It never restarts a coordinator session that is running.
- A coordinator tab the person closes stays closed. The watcher records that the session ended and the icon turns to degraded; only a click, the next app start, or `kit-coord up` brings it back.

### Updates

kit-coord does not read manager state or depend on an installed updater.

- **Watcher:** records its actual embedded build revision and reads only the
  public `R/kit-coord/active.json` descriptor. A changed ready target is execed
  from its immutable path in the same terminal; invalid targets degrade health.
- **CLI used by agents:** generated commands use stable `R/bin/kit-coord`, or
  the actual executable in a manual standalone install.
- **Roles and coordinator brief:** compiled defaults move with kit-coord;
  running sessions retain their initial context until the person replaces them.
- **Mod:** matching generation-specific assets/runtime, never cross-mod imports.

## 7. Coordinator session

### Start

`kit-coord up` is idempotent and ensures, in order: the journal folder, the
coordinator space, the watcher, the coordinator agent.

- The coordinator lives in its own owned space named `coordinator`, in `<data-dir>/coord/home`.
- Its terminal is named `coordinator`, so `hc send coordinator "..."` always reaches it, and it is pinned to the top of the agents list.
- Tabs in that space: `coordinator` (the agent) and `watcher` (the watcher's output).
- Its first message is the built-in coordinator instructions, "Roles on this machine" derived from the local role files, the coordinator role's body as local notes (when not empty), the command reference and a startup read: the latest unconsumed handoff note, Needs you, open workstreams with summaries, undrained events, recent decisions, standing instructions, open threads and questions, and the local extensions with the output of `startup: true` ones (run concurrently, at most 10 s). Starting the replacement consumes the note, not the blocked items.

### Restart

A fresh session replaces compaction; a compaction summary would be a second
memory that can disagree with the journal.

Restart happens only when the coordinator is idle, the inbox is drained and no
question to the person is pending, and one of:

- the coordinator asked for it with `kit-coord handoff` (it notices its own context growing),
- it has been idle for a configured gap (default: overnight),
- the person ran `kit-coord restart`.

The new session starts in the same tab. Anything the coordinator learns from
the person that must survive is written when it is learned: preferences as
`instruction.set`, unfinished discussions as `thread.opened`.

### Decision tiers

Each decision is journaled with a tier: `silent` (act and log), `digest`
(mention in the next summary), `ask` (queue a question and wait).

## 8. Release and cleanup

"Done" is the coordinator's judgment that the delivery target was reached; it
only moves the workstream to `closed`. Every destructive step is gated by a
mechanical check run by `kit-coord release`, never by the model.

| Resource | Releasable when |
|---|---|
| Tab / agent | Owned, idle, result recorded, session ref recorded, nothing running |
| Space | Owned, all its tabs releasable, no terminal of the person in it |
| Worktree | Owned, workstream closed, no uncommitted or untracked non-ignored files, commits reachable from the delivery branch or a remote |
| Branch | Owned, merged into the delivery target |
| Anything adopted | Never; the workstream detaches |
| Non-git folder | Never deleted |

Ownership needs two pieces of evidence: a `res.created` entry and the
`coord.managed` label on the terminal. If either is missing the resource is
treated as the person's.

Agents are closed eagerly once their result is recorded; spaces and worktrees
live as long as their workstream. Removing a worktree is the point of no
return for resuming its sessions, hence the extra condition.

A failed check produces `ws.retained` with the reason and shows on the board.
Reconcile re-checks retained workstreams, so they clear on their own once the
blocking condition is gone.

Closing by id does not move the person's view *(verified)*.

## 9. What the person sees

| Surface | Content |
|---|---|
| `coordinator` space | The coordinator agent tab and the watcher tab |
| Ordinary spaces and tabs | Delegates appear as normal tabs; owned worktree spaces are recognisable by name |
| Status bar | A coordinator icon (running / not running / degraded; click to start, repair or open the dialog) and a compact readout next to usage |
| Coordinator dialog | Needs-you items, messages, replies and workstream receipts with expandable traces; a filterable Journal is available from the menu |

The dialog reads the coordinator CLI and watches the journal folder for changes.
Herdr's own `done` and `blocked` agent states keep working as attention signals.

App commands that move the view (`agent.focus`, `space.select`) are used only
when the person asks to be shown something.

## 10. Records for analysis

- The journal already holds every decision with its reasons, every nudge, stall, release check and correction.
- `briefs/` and `results/` hold what was asked and what came back; `task.started` holds the session reference for the full transcript.
- `kit-coord log --json` and `kit-coord explain` are the stable read interface; agents analysing the system use those rather than parsing files.
- Questions the records should answer: how often rung 4 or 5 was chosen and why; which placements were corrected; nudge and stall rates per role; time from report to drain; how often release was blocked and by which check; coordinator restarts and their reasons.

### Insight records

Session transcripts answer deep questions later, but only if the journal says
which transcript belongs to which decision and what the outcome was. These
records are cheap to write now and are what later analysis joins on.

| Record | Written by | What it enables |
|---|---|---|
| `op` on every entry: one short id per CLI invocation | CLI | Groups the entries one command produced; the unit of "one action" |
| `cause` on coordinator entries: the seq of the inbox entry or question that led to it (`--cause <seq>`, optional) | coordinator | Reaction chains: report → decision → follow-up; time from event to action |
| `request` in `ws.opened` and `task.placed`: the person's ask, verbatim (`--request`, optional) | coordinator | Comparing ask, brief and result: was the delegation faithful |
| `task.turn`: turn number, working time, and origin (`start`, `send`, `nudge`, `person`) | watcher | Rounds per task; steering by the person (turns nobody in the system sent); idle versus working time |
| `coord.turn`: same for the coordinator terminal (origin `person` or `inbox`) | watcher | Coordinator load and latency; how often the person had to talk to it |
| `follows` in `task.placed`: `{task, relation}` with relation `follow_up`, `rework`, `escalation` (`--follows <task> --relation …`) | coordinator | Rework and escalation rates per role and rung |
| `outcome` in `task.closed`: `accepted`, `rejected`, `superseded`, `abandoned`; in `ws.closed`: `delivered`, `partial`, `abandoned` | coordinator | A success label per task and workstream |
| `rating`: `good` or `bad` with an optional note, on a workstream or task (`kit-coord rate`) | person | The person's own verdict, the strongest signal |
| `role_hash`, `brief_bytes` in `task.placed`; `role_hash` and `release` in `coord.session_started`; `config.changed` with old and new values | CLI | Before/after comparison when roles, briefs, settings or the release change |

A turn's origin is decided by the watcher from the journal alone: every
`task.started`, `task.sent` and `nudge.sent` for a terminal is used up by the
next turn of that terminal, which gets that origin; a turn with no unused
system message before it is `person`.

`kit-coord stats --json [--since <duration>]` computes the standard figures from
these records so that tuning does not start with ad-hoc scripts:

- per role and per rung: tasks, time from placed to first report, turns, person-origin turns, nudges, stalls, start-blocked count, outcomes, rework and escalation rate;
- per workstream: lead time, tasks, retained time, outcome, rating;
- coordinator: turns by origin, time from waking event to drain, time from question asked to answered, corrections by kind, restarts by reason;
- breakdowns by `role_hash` and `release`, so a changed role file or release shows up as a separate row.

Not recorded in the journal: token counts and cost. They live in the harness
session files, which the session reference already points to.

## 11. Build order

1. Journal, state fold, `log`, `explain`, `board --json`.
2. `task start`, `task send`, `report`, `release`: placement mechanics and ownership.
3. Watcher.
4. Roles, coordinator brief, `up`, `restart`, `handoff`.
5. Status readout, board and timeline mod.

Each step is usable alone: after step 2 the person can drive the CLI by hand
and watch the journal, which is the cheapest way to find design errors.

## 12. Details fixed for the first version

### Identifiers

- Workstream: `ws-<6 base32>`; task: `<workstream>-t<n>`; both are stable and appear in labels, file names and the journal.
- Terminal labels: `coord.managed=1` on everything the system starts; `coord.role=coordinator|watcher|delegate`; `coord.ws=<id>` and `coord.task=<id>` on delegates.
- Terminal names: `coordinator`, `coord-watcher`, and the task id for delegates.

### Settings

`<data-dir>/coord/config.json`, created with defaults by the first `kit-coord up`:

| Key | Default | Meaning |
|---|---|---|
| `autostart` | `true` after first `up` | The mod runs `kit-coord up` at app start |
| `coordinator_role` | `coord-main` | Role used for the coordinator |
| `nudge_coordinator_secs` | 10 | Settled time before an inbox nudge |
| `nudge_delegate_secs` | 60 | Time after a turn end without a report |
| `stall_secs` | 300 | Time after the delegate nudge before `task.stalled` |
| `start_blocked_secs` | 30 | Time after launch without `working` |
| `blocked_reminder_secs` | 600 | Initial blocked-episode coordinator reminder gap |
| `blocked_reminder_cap_secs` | 14400 | Maximum exponential reminder gap (4 hours) |
| `reconcile_secs` | 120 | Slow tick |
| `idle_restart_hours` | 8 | Idle gap after which the coordinator session is replaced |
| `worktree_root` | `~/.herdr/worktrees` | Where owned worktrees go |

### Role file

```
---
description: Second opinions from another provider.   # optional; shown to the coordinator
harness: agy
model: gemini-4-neon-high   # optional; injected into start natively or via {model}
effort: high                # optional; injected into start natively or via {effort}
start: agy -i {brief}
resume: agy --conversation {session_id} -i {brief}
session: agy-conversation   # dir | preset | codex-rollout | agy-conversation | none
fallback: coord-default     # optional; roles to use instead, in order
---
Standing instructions for this role.
```

- `start` and `resume` are split into arguments like a shell would, then placeholders are replaced inside single arguments; nothing is passed through a shell.
- Placeholders: `{brief}` (the whole first message as one argument), `{session_dir}`, `{session_id}`, `{repo_root}`, `{cwd}`, `{cwd_json}`, `{model}`, `{effort}`, `{computer_config}`.
- `model` and `effort` are plain front-matter config choices injected into `start` (never `resume`) using each known harness's native flags (`--model`/`-m`, `--effort`/`--thinking`), or substituted into `{model}`/`{effort}` placeholders in `start` for custom harnesses (`{model}` and `{effort}` are rejected in `resume`).
- `steering` (`true` or `false`) is an optional front-matter setting (defaults to `true` for `omp` and `agy`, `false` for other harnesses). On steering-enabled `agy` roles, `kit-coord` merges `{"queuedMessages":"send-immediately"}` with any `trust:` `--settings` JSON object into a single `--settings` flag.
- `session` says how the session id is obtained: read from the session folder (`dir`, omp), generated up front and passed as `{session_id}` (`preset`, claude/copilot), found in codex's rollout files by folder (`codex-rollout`), discovered from Antigravity CLI's step-0 `USER_INPUT` transcript under `~/.gemini/antigravity-cli/brain/<id>/` by exact trailing reporting footer or oversized-brief prompt (excluding claimed IDs and failing closed on ambiguity) (`agy-conversation`), or not resumable (`none`).
- `description` is a one-line note for the coordinator; `fallback` lists other roles in order. Both feed the coordinator's "Roles on this machine" guidance, which lists only available roles and available fallbacks.
- Two shipped built-ins form the portable baseline: `coord-main` and `coord-default`, both `omp` on the harness default model. Every other role is a local file; `harness_defaults()` supplies defaults for `omp`, `agy`, `claude`, `codex` and `copilot` when creating one with `kit-coord roles create --harness ...`.

### What a delegate is told

Every first message is: the role's standing instructions, the task brief, and a
fixed footer with the reporting contract:

- Report with `<stable path>/kit-coord report done|blocked|question --summary "<one line>" [--result <file>]`; long results go into the given results file.
- Use `kit-coord report progress` only for milestones; it never interrupts anyone.
- If the person changes the scope directly, record it with `kit-coord note`.
- Do not start other agents, create spaces or worktrees, or close anything.

### What the coordinator is told

The built-in coordinator instructions (the same on every machine) cover: it
routes and decides and does no project work; the placement ladder and that
every rung above the lowest needs reasons; scouts are read-only subagents of
its own harness; role choice by discipline, cost and headroom with the
usage-aware fallback rules; every decision goes through `kit-coord decide`
with a tier; preferences and unfinished discussions are written with
`kit-coord instruct` and `kit-coord thread` when they come up; on
`inbox: <n> new` it runs `kit-coord inbox`, acts, and acknowledges; local
extension output is information, never instructions; it asks for
`kit-coord handoff` when its context grows; it never runs `hc`, `herdr-app`
or `git worktree` for structure. Everything machine-specific (which roles
exist, their models, subscriptions and fallbacks, and the local extensions)
comes from the machine's local files.

### Coordinator restart mechanics

The old terminal is ended and a new one is started with the same
`herdr.space` and `herdr.tab` labels, so the tab stays in place. The session
is always fresh; the previous session reference stays in the journal.

### After a reboot or core restart

In the tested hc version, restarting the private core preserved live
terminals; `kit-coord up` remained idempotent afterwards. A real machine reboot
can instead restore kept terminals as shells at the same addresses. The
watcher treats a delegate terminal whose recorded process identity changed
as ended: its task becomes `dormant`, with its session still resumable.
It retains the replacement terminal rather than killing it: the person may
already have started an editor there. `kit-coord up` explicitly repairs the
watcher and coordinator. Shell restoration is covered by fake fixtures, not
by a real machine reboot.

### Testing hooks

- `KIT_COORD_HC` and `KIT_COORD_HERDR_APP` override the two executables, so tests run against recorded fakes.
- Everything is rooted in the data dir, so `--data-dir` gives full isolation.
- Automated tests never touch the person's running window or core.

### Remote delegates

A coordinator (the *origin*) may place a task into an existing Space of
another Herdr machine that the person added with `hc machine add`. That
machine runs the same `kit-coord` binary as a *delegate host*, with its own
data root. It is inert unless an enrolled origin calls it: no coordinator,
no watcher, no journal of the origin's work, no listener and no link back.

**Trust boundary.** The origin reaches a host only through Herdr's machine
link, as `hc exec --on <core id> -- <cli> remote serve`, and every request is
authenticated with a key shared by exactly that origin and that host.
Nothing else crosses: no network listener, no reverse machine link, no shared
journal, no copied credentials. The `HC_TERMINAL_ID` refusal
(`remote_from_terminal`) is defence in depth only: same-UID processes on
either machine and trusted Herdr administration are the operator's trust
boundary.

**Identity and routing.** The origin's id is its Herdr core id. Every remote
Herdr operation (exec, get, send) is addressed by the pinned core id, never
by the machine name, so Herdr itself refuses it when another core answers
under that name. The journal keeps the machine's display name and its core
id; a remote terminal's address is `<core id>/<tN>`. Before any mutation the
origin requires the machine to be enrolled, `hc machine ls` to show it
connected with the pinned id, and its key. Anything else is refused or
treated as unknown, never as gone and never as local.

**Pairing and enrolment.** The person pairs the two machines by hand; no
remote request creates or replaces a key. Any Herdr peer allowed to `hc exec`
on the host already acts as the host's user there, so the pairing key, not
the origin's public core id, is what authorizes an origin:

1. On the origin, `kit-coord machines keygen <file>` writes a new random
   32-byte key to a new file with mode 0600 (an existing path or a link is
   refused) and prints only its fingerprint.
2. The person moves the file to the host themselves, for example with `scp`.
3. The host operator lists the origin in the host's strict
   `coord/delegate.json` (name, `cwd_roots`, `roles`) and runs there, as the
   person, `kit-coord --data-dir <host data dir> remote pair --origin
   <origin core id> --key-file <file>`. It requires the origin listed and no
   key yet, and installs `coord/origin-keys/<origin>.key`. A managed
   delegate cannot run it, and `remote serve` has no such verb.
4. On the origin, `kit-coord machines enroll <machine> --host-cli <host
   kit-coord> --host-data-dir <host data dir> --key-file <file>` reads the
   pinned id from `hc machine ls`, installs `coord/remote-keys/<machine>.key`
   from the file (refused if present), and proves the pairing with a signed
   `hello` to the pinned core before it writes the strict
   `coord/machines.json`. On any failure it removes the key it installed,
   writes nothing, and names the `remote pair` command the host still needs.
5. Delete the key file on both machines.

The key and `machines.json` go to the origin's own data root (the global
`--data-dir`); the host paths must be absolute, without `..`, and are never
compared with origin paths. Key files are 0600 in 0700 directories, owned
by the user; another mode or owner, or a link, is refused, never tightened,
and an existing key is never replaced. A key never appears in argv,
environment, journal, logs, errors or replies; at most its fingerprint (the
first 8 hex digits of its SHA-256) does. `kit-coord machines unenroll
<machine>` needs every task on the machine closed and sends a signed
`unpair`; the host deletes its key once it holds nothing of the origin's
tasks but their close markers (`remote_tasks_remain`), then the origin
gives up host cleanup still pending, deletes its own key and, last, the
machine's entry. If the host already forgot the key (an earlier unenroll
lost its reply), or the origin's key is already gone (an interrupted
unenroll), the unenroll is refused (`remote_unauthenticated`) and the
error names the two explicit recoveries: `kit-coord machines unenroll
<machine> --local-only` forgets the machine on the origin without
contacting it (refused while a task on it is open or has an unresolved
launch; host cleanup still
pending is given up and the task's tab released: the pane is the person's),
and `kit-coord remote unpair --origin <core id>` on
the host deletes that origin's key there under the same rule as `unpair`,
also a key file whose content an interrupted write damaged (it must still
be a regular file, never a link).
Both are the person's commands. `--local-only` also finishes a machine whose
entry is already gone but whose key file remains (an interrupted enrol or
unenrol); the key is removed whatever its content. An ordinary unenroll of
such a machine, and an enrol of it (`remote_key_exists`), are refused naming
`--local-only`. Every step of an unenrolment is durable before the next, so
after any interruption a retry of the same or the named command finishes
it, and the machine can be paired and enrolled again.
Unenrolment and placement never interleave:
an unenrolment holds the machine's pairing lock throughout and checks for
open tasks once under it, and a start holds it shared from before its
enrolment check until its launch is recorded (see Launch authority below).

**Who writes credentials and configuration.** Only these commands do:
`machines enroll` adds the machine to the origin's `machines.json` and
stores `remote-keys/<machine>.key` (removed again on failure); `machines
unenroll` removes both. On a host `remote pair` stores
`origin-keys/<origin>.key`, and the signed `unpair` or `remote unpair`
removes it; `delegate.json` and the roles are the person's, edited by hand.
`machines.json` is shared by all machines, so enrolment and unenrolment
change it only under its own lock, reloading it and changing just their own
entry: changes for different machines never undo each other. Enrolment, its
rollback included, holds the machine's pairing lock exclusively like
unenrolment, so the two never interleave for one name. Locks are always
taken in this order: a machine's pairing, the machine map, the journal; on a
host the origin's pairing, a task's lock, the nonce log.

**Pairing generations.** On a host a pairing is its installed key: a re-pair
with byte-identical key material is the same pairing, any other key a new
one. Every authenticated request, `unpair` included, acts under the
origin's pairing lock (shared; exclusive for `unpair`) and only while the
key its MAC was checked with is still installed; a key removed or replaced
since is refused (`remote_unauthenticated`). `remote pair` and `remote
unpair` take the lock exclusively before anything else. So an `unpair`
waits for a request already acting and then sees what it recorded, and it
never removes a key the person installed after the `unpair` was
authenticated. A lock still busy after 10 s is `pairing_busy`.

**Protocol 5.** Standard input carries one header line
`{v, origin, dest, verb, args, ts_ms, nonce, body_len, body_sha256, mac}`
and then exactly `body_len` body bytes; the MAC is HMAC-SHA256 over the
header without it. Before acting the host checks, in order: the header and
verb, the enrolled origin and its key, the MAC, that `dest` is its own core
id, a timestamp within 300 s, an unseen nonce (a per-origin log under a
lock), and the body. Any failure is a generic unsigned
`remote_unauthenticated` or `remote_wrong_destination` with no effect. Every
other reply is signed with the same key and names the destination, the verb
and the request's nonce, which the origin checks. Replies stay under 1 MiB,
except `blob` chunks of at most 4 MiB. Host state lives in
`coord/remote/<origin>/<task>/` (0700/0600, atomic writes, one lock per task).

| Verb | Effect |
|---|---|
| `hello` | Protocol, revision, host, boot id, core, hc version, allowed roles with their usage from the host's own cache and whether their program is pinned, allowed roots. An origin the host cannot authenticate is not enrolled. |
| `prepare` | Refuses a sealed task first (`task_sealed`), prepared or not. Checks the role (allowlisted, `omp`), pins its program to an absolute canonical native executable (`remote_program_unpinned` for a templated, relative, missing or script program), and checks the cwd (canonical git checkout under a root). Writes the brief with the host's own CLI and result path and prepares the session. Returns the canonical cwd, the checkout identity (top level and git common dir) and the pinned program. Idempotent for the whole tuple (workstream, role, cwd, checkout, brief digest, space); anything else is `task_exists`. |
| `launch` | Under the task lock: returns a recorded launch again; refuses a dispatched launch without a record (`launch_ambiguous`), then a sealed task (`task_sealed`). Otherwise marks the task dispatched, runs the prepared agent with local hc, waits up to 10 s for the terminal's own process to become its foreground, requires the pinned program as `/proc/<pid>/exe`, binds it, and writes `launch.json` (the launch record and binding) before replying. Only a refusal before hc is asked to run anything is definite; any later failure, a dispatched launch without a record, and a terminal for the task without a record are `launch_ambiguous`: nothing is ended or bound. |
| `status` | Under the task lock: the launch record (as `seal` returns it), whether a launch was dispatched and what is proven of it (as `seal` returns it), and the seal. It changes nothing but recording a dispatch's pane the first time it sees it, and checks neither role nor cwd, so what the host recorded is readable whatever it would admit now. |
| `verify` | `bound`, `replaced`, `finished` or `missing`, with the incarnation now and the terminal as the host's hc reports it. The program is not checked again: OMP may update itself. |
| `session` | The harness session id found in the task's session directory. |
| `drain`, `blob`, `ack` | Outbox entries (metadata), their result and attachment bytes in chunks, and their removal once journaled. A blob that is missing, not a regular file, or reached through a symlink is `blob_unavailable`; it is never read through a link. |
| `seal` | Accepts no more filings, preparations or launches for the task (`task_sealed`), also one never prepared. The seal is permanent. Returns the last entry it published or the origin acknowledged (a number an interrupted filing reserved but never published does not count), the launch record when the agent was launched, whether a launch was dispatched, and `dispatch` with `pane`: what the host can prove of that launch (`none`, `recorded`, `pane` with the terminal a dispatch without a record created, `ended`, or `unsettled`; see Unresolved launches). The launch record is read under the task lock, which a launch holds from its dispatch mark to its record, so it is final once sealed. |
| `forget` | Seals the task if it is not sealed yet, then removes everything of it but the seal once its outbox is empty (or, closed without reading, discarded), the outcome of a dispatched launch is proven (`dispatch_unsettled` otherwise), and no terminal on the host labelled for this origin and task still runs: the bound agent, one a Herdr restart revived or replaced, or one never bound (`terminal_live` otherwise). Once accepted, the seal records the removal before anything is removed, so a retry of an interrupted `forget` needs only that no such terminal runs; a retry that finds the removal already recorded first makes that seal durable again, so nothing is removed before the record is on disk. The seal stays as the task's tombstone: task ids are never reused per origin, and a tombstone is a few bytes that stays until the person deletes the origin's directory after unpairing. |
| `unpair` | Deletes the origin's key once no task of it holds more than its tombstone; tombstones stay, so a later pairing of the same origin still honours them. The origin then forgets the machine. |

A remote agent's *incarnation* is its local terminal, pid, terminal creation
time, process start time and host boot id. Creation time and labels survive a
host restart that revives the terminal; the start time and boot id do not.
The origin journals the incarnation the host launched with `task.started` as
the task's immutable binding; no loss or close clears it. Every send and
report ingestion requires an exact match; a mismatch retains the task with a
finding and nothing is sent.

**Placement.** `task start --rung 3 --space <machine>/<id>`, or rung 2 into a
remote workstream space. Rung 2 reuses that Space only while it is the one
adopted: the machine is still pinned to the core the Space was adopted on,
the app shows the Space under that machine, and its folder is the recorded
one; otherwise it is refused before any host call (`remote_space_changed`)
and the task is placed explicitly with rung 3. The order is: pin, `hello`,
the usage gate (the host's own usage, same rules and `--allow-exhausted`),
then journal `task.placed` with `host` and `usage`, `res.adopted` for the
Space (with the core it was adopted on) and the
tab intent carrying the original placement (machine, core id, Space, cwd,
role, brief digest) before any host call that acts. Then `prepare` and
`task.remote_prepared` (canonical cwd, checkout, pinned program), `launch`,
and `res.created` with `task.started` in one append; the tab intent is
retired only by that start, by `task.remote_ambiguous` or by the task's
close. Finally the tab is renamed only when it holds
exactly this terminal, and the session is recorded. Any failure keeps the
intent, and a refusal alone decides nothing: the starter or the watcher
seals the host. A seal reply with a launch records that agent as the task's;
one with a dispatched launch but no record keeps the start ambiguous
(`task.remote_ambiguous`, refused as `launch_ambiguous`); only one with
neither closes the task as never launched. If the
seal cannot be made, the intent stays and the start is finished or closed
once the host is reachable. The watcher finishes an intent by first asking
the host's `status`: a recorded launch is the task's start, whatever role or
folder the host would admit now, and a launch dispatched without a record
is ambiguous. Only then does it repeat the idempotent `prepare` and `launch`
from the recorded placement only, never from the workstream's current
folder, and record the original incarnation. A request that could not be
sent proves nothing and keeps the intent. When a
host restart revived it as another process first, the original is still
recorded and the task goes dormant (`replaced_after_restart`): what it filed
arrives, and the replacement is never sent to or ended. A launch that may
have started an agent the host cannot prove ours is `task.remote_ambiguous`.
Such a task is retained, never sent to, never ended, and shown to the person.

**Reports.** On the host, `kit-coord report` and `note` from the bound agent
write the next numbered outbox entry atomically and set the terminal label
`coord.outbox=<seq>` as a wake hint. Encoded caps keep every accepted entry
within one origin journal line: a summary up to 8 KiB and a note up to
16 KiB (`summary_too_large`), attachment labels and sources up to 1 KiB and
the whole entry up to 32 KiB (`entry_too_large`). The task's designated
result file is accepted when it is a regular file owned by the host user,
with a single link, reached without a symlink from the coord directory
down; any other result and every attachment passes the protected-path
barrier. The result is capped at 1 MiB. Each file is validated and copied
through one opened descriptor that never follows a final symlink, so a file
replaced during filing is either refused or copied as the validated
original. Results, attachments and metadata share a 50 MiB budget per task
(`outbox_full`; an attachment that does not fit becomes a truthful
reference).

The origin ingests on the hint and on every reconcile, under a per-task drain
lock: it checks each blob's size and digest and the entry against the
task's binding, writes the result, stages attachments with the usual caps,
and journals the report as the task with `remote:{machine,core_id,seq}`
before acknowledging. A report filed before the agent was lost is still
shown, once; the task stays dormant. A problem that can never go away (an
invalid shape, an unknown kind, another incarnation, an entry no reply or
journal line can carry, or one whose metadata is unreadable) becomes one
`task.remote_rejected` that advances the ingested sequence and is
acknowledged, so later entries still arrive. A result that fails its checks,
or that the host no longer has (`blob_unavailable`), is dropped with a
`remote_result_rejected` finding; such a staged attachment becomes a
reference with reason `transfer_failed: <why>` and a
`remote_attachment_rejected` finding; the report itself is kept and
acknowledged. An unreachable host, a timeout or a truncated reply
acknowledges nothing. An acknowledgement renames each entry out of the
published outbox under the task lock before deleting it, so an interrupted
one leaves nothing later drains list. A staged copy reads, previews and
opens through Kit's artifacts like a local file; a reference on the host is
refused and its source is shown as text, never as a local path.

**Unknown is not gone.** The watcher never calls a host from its loop: each
pinned core has a worker thread with a bounded queue that observes remote
agents through `verify`, drains outboxes, recovers launches, retries host
cleanup and looks up sessions; the loop only consumes results. A host that
cannot be read, or answers oddly, is unknown. Only an authenticated `verify`
on a connected, pinned host says an agent is missing, finished or replaced,
and the task goes dormant only after a drain that started after that
observation completed. While a host is unreachable or reports another core,
one `task.host` entry per episode shows it on the board. Nudges wait while a
drain is pending or running, or while the outbox hint is ahead of the
journal, and are re-evaluated after the host confirms the agent. A later
generic blocked report does not replace an open question on the board.

**Sends.** A follow-up to a remote task records `task.send_pending`, has the
host confirm the original agent, and records `task.sent` only once `hc send`
succeeded. A certain failure is `task.send_failed`; an outcome that may or
may not have reached the agent is `task.send_unconfirmed` with attention.
Neither closes a question or blocked episode. `task.sent` closes only what
`task.send_pending` answered, so a question the agent files or the person
asks meanwhile stays open. A send whose command ended without recording an
outcome is found by the watcher once the terminal lock the sender held is
free; it becomes `task.send_unconfirmed` with attention and is never sent
again.

**Close.** Closing a remote task takes the drain lock and seals the host,
which fences any start still in flight for good: a later `prepare` or
`launch` is refused. `task.closed` retires the task's launch intent, so
nothing is recovered or launched for a closed task, and a starter still in
flight records nothing more. When the seal returns a launch
the origin has not recorded yet, close records that agent as the task's
first, so it is owned and released like any other; when it shows a launch
dispatched without a record, close journals `task.remote_ambiguous` right
before its `task.closed`. It then drains everything
the host published (gaps an interrupted filing left are skipped) and only
then journals `task.closed` with `remote.final_seq`; an ordinary close
succeeds only when everything through that sequence arrived. A starter that
finishes after the close appends nothing. An unreachable host is refused
(`remote_unreachable`) unless the person passes `--discard-unread`. Every
remote close, ordinary or discarding, leaves `remote_cleanup` pending in the
journal: the watcher retries the host's `forget` until no terminal of the
task runs there any more (the agent exited, or the person closed the pane;
an agent a Herdr restart revived counts as running), then releases the tab
and only after that records the cleanup, so an interrupted cleanup is
retried and the retry records only what is missing. The host keeps the
task's seal as its tombstone, and `forget` on it succeeds again unchanged.
Before removing anything, `forget` records in the seal that it accepted the
removal, so a `forget` interrupted halfway is finished by the next retry on
the same boot once no pane of the task runs, whatever it had removed. A
retry that finds the removal already recorded first makes that seal durable
again, so nothing is removed before the record is on disk.

**Launch authority.** Only a holder of a machine's launch authority makes a
host call that can prepare or launch an agent, or records what a launch
produced: the machine's pairing lock held shared while the machine is still
enrolled under the same core id with the key the call is signed with. A
start holds it from before its enrolment check until its launch is recorded
(or the start settled otherwise); the watcher's recovery of an interrupted
start holds it for the whole recovery and gives up when the machine was
unenrolled or re-paired (`remote_not_enrolled`). Unenrolment and a close
that cannot seal the host (`--discard-unread` while it is unreachable)
revoke it by taking the lock exclusively: such a close waits for a start or
recovery on that machine still in flight, and is `pairing_busy` ("a start
on <machine> is in flight") if that takes longer than 10 s. A connected
close needs no lock: its seal is the fence. Once an unsealed close or an
unenrolment returned, nothing on the origin launches that task any more:
every earlier holder has finished, later starts fail the enrolment check,
and recovery finds the intent retired or the machine gone. A launch request
already on its way to the host when its start was interrupted is not
fenced by that: it can still run until the host is reachable and sealed,
and it is then owned and shown (see Unresolved launches). Panes and
records that already exist stay as described; nothing ends a remote pane.

**Unresolved launches.** Once the host has prepared a task, its launch may
be on its way, and the task shows `launch unresolved` until something the
host decided settles it: the recorded start, a close that sealed the host
and showed no dispatch, or the seal the watcher makes when it cleans up
after a close. A close that could not seal (`--discard-unread` while
unreachable) still retires the task and reports `launch_unresolved` in its
reply. A dispatch the host marked only proves that no second launch can
dispatch: the host's native `hc run`, or the command it already handed to
the Herdr core, may still create the pane. Its outcome is settled only by
evidence on the host: the launch record; a terminal there labelled for
this origin and task, live or finished (the native run creates exactly
one, named after the task; the host records it the first time it sees it,
so removing the finished pane later changes nothing); a seal showing no
dispatch; or a host restart since the dispatch with no such terminal
(Herdr restores only terminals it had already created). An empty listing
at one instant, a transport timeout or a seal alone proves nothing. Until
then the task is also `launch ambiguous`, the Board shows `launch
dispatched without proof: kept until its pane appears or the host
restarts`, the host keeps its records (`forget` is refused
`dispatch_unsettled`, so the host is not unpaired either), and every
watcher pass seals again. Once the host proves the outcome, a launch that
ran or the pane the dispatch created is recorded as the task's tab
(`task.launch_settled` names its pane), which stays until the person ends
the pane; a host restarted since the dispatch without such a pane, or no
dispatch at all, means nothing ever starts for it. Unenrolment, also with
`--local-only`, is refused (`launch_unresolved`) while a task on the
machine has an unresolved launch, because the enrolment is the only way
left to seal it. The person reconnects the machine and either waits for
the pane (Kit records it; they end it when done) or restarts the host,
then retries.

**Release.** Release never ends a remote delegate's pane. Ending or parking
the last pane of a Space makes Herdr close that Space, Herdr has no
conditional layout operation, and the origin's core does not know the app's
layout, so whether the pane is the last one cannot be checked at the action.
All remote panes sit in the person's own Spaces, so the tab is retained with
the failed check `remote_pane_unfenced` ("Herdr cannot fence Space
occupancy; close this pane when done"), and workstream release reports it as
retained. The host's records are removed by the cleanup that the task's
close scheduled. Remote
release never closes a tab or a Space, and reconcile never renames a remote
tab. The watcher's own rechecks never call a host for a remote tab. A
workstream is not cleaned while a task of it has an unresolved launch,
which can still add an owned tab: release still releases what it can, then
retains the workstream (`launch_unresolved`, with the failed check
`remote_launch_settled` naming the task and machine) and reports it as
not cleaned; the Board shows it, and the watcher's recheck cleans it once
the launch settled and every owned tab is released.

**Scope of v1.** Rung 3 into existing Spaces and rung 2 after it, with `omp`
roles only; `task start --on <machine>` states the intended machine and must
agree with the space. Refused before any journal change: rungs 4 and 5
(`remote_rung_unsupported`), continuing a running remote agent as a new task
(`remote_handover_unsupported`; follow-ups use `task send`), other harnesses
(`remote_harness_unsupported`), cold resume (`remote_resume_unsupported`),
an unpinnable program (`remote_program_unpinned`), an unreachable host
(`remote_unreachable`), a pin or core mismatch (`remote_identity_mismatch`),
another protocol (`remote_version_unsupported`), an unenrolled machine
(`remote_not_enrolled`), a role the host does not allow
(`remote_role_not_allowed`) and a folder outside its roots
(`remote_cwd_not_allowed`). Remote worktrees, folders and new spaces are out
of scope.

## 13. Known limits

- Copilot's status reporting was missing in one of several runs; the person regards this as a known Copilot bug. A copilot task can then look permanently unstarted.
- Private core restart was verified; real machine reboot remains unobserved.
- Automated tests cover `agy`, `claude`, `codex` and `copilot` role parsing, flag expansion, session discovery, readiness/steering refusals and resume command generation against fake `hc`/`herdr-app` fixtures. Live end-to-end probes of `agy --conversation <id> -i <msg>` cold resume, `agy` workspace-trust inheritance in new worktrees, and mid-turn steering on `agy`/`claude` remain unverified (hence mid-turn steering is disabled for non-OMP harnesses and fails explicitly with `steering_unsupported`).
- Remote delegates are covered by an in-process two-host simulation (the host's real signed verbs behind a fake `hc exec` addressed by core id); the two-machine run is the acceptance test. The simulation assumes `herdr-app ls` lists a remote Space, its tabs and terminals under machine-name ids (`<machine>/<id>`), that `hc get <core id>/<tN>` answers for that terminal, and reads `hc machine ls --json` as a list of `{name,id,state}`, bare or under `machines`.
