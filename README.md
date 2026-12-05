# herdr-kit

A local Rust workspace with native JavaScript mods and a personal layout for
[Herdr](https://herdr.dev). Standalone coordinator and usage/limits mods share
the `kit-core` Rust crate and work together or alone. `kit-coord` and `kit-usage`
each own their CLI and native mod; optional `kit-manager` produces the
`herdr-kit` installer and the `herdr-kit omp` upgrade restart. The layout
composes them. Dependencies point into `kit-core`, never from it into a
capability or the manager.
This is not a Herdr fork or browser frontend.

![Herdr kit usage](preview.png)

## Build and install

Requirements: Linux or macOS (Windows is not supported), Rust/Cargo, Git, tar,
`hc` and `herdr-app`. Agent harnesses are optional and per machine: OMP runs
the built-in coordinator and delegate roles and reports Codex/Claude/Copilot
usage. Antigravity usage collection is currently disabled. The JavaScript runs
inside Herdr's GPUI host, not Node. Node is
only needed for the pure model tests.

Each machine is a separate, independent installation with its own data
directory, local roles and coordinator; nothing is shared between machines.
[Set up herdr-kit on a new machine](docs/coordinator/machine-setup.md) covers
the per-OS differences and an example machine with a different harness set.

```sh
cargo test --locked
node --test tests/*.test.js
cargo build --locked --release
# Installation uses committed source, including Cargo.lock.
./target/release/herdr-kit install --source "$PWD" \
  --app-home "$HOME/.config/herdr-app"
herdr-app do layout.switch --name herdr-kit
```

On macOS, pass your actual Herdr app home. `HERDR_APP_HOME` selects the window
for `herdr-app`; the installer takes its target explicitly. Installation does
not switch layouts, restart Herdr/Core, change shortcuts, or touch terminals.
The first install requires an existing app home and refuses naming collisions.

The stable installed command is `<data-dir>/bin/herdr-kit`. Default data is
`$XDG_DATA_HOME/herdr-kit` (normally `~/.local/share/herdr-kit`) on Linux and
`~/Library/Application Support/herdr-kit` on macOS. `--data-dir` or
`HERDR_KIT_DATA_DIR` provides explicit isolation. No shell configuration or
system-wide PATH is changed.

## Initial update source

The installed tool trusts the exact local Git repository supplied to `install`.
A revision is built from **committed HEAD**, via `git archive`, not from dirty
working files. Nothing is fetched, pulled, reset, stashed, or pushed.

```sh
<data-dir>/bin/herdr-kit status --json
<data-dir>/bin/herdr-kit source
<data-dir>/bin/herdr-kit update check
<data-dir>/bin/herdr-kit update apply
```

`source --repo /absolute/repository` explicitly changes that trust decision.
The source must remain available, with its committed lockfile and build tools.
Cargo can access its configured dependency registry when a build needs it.
This is a trusted **local source-build channel**, not an unsigned remote binary
updater. Internet release downloads and release signing are not implemented.

When selected, the layout bar requests optional manager maintenance at startup
and every six hours. Rust schedules daily checks with one-hour failure backoff
under a cross-process manager lock. Capability-only installs never request
updates. Neither coordinator nor usage requires an installed manager.

Each immutable release contains the executable and matching native assets.
Mods have revision-specific names, and their generated runtime calls the exact
matching executable. A single atomic layout replacement activates a staged
mod generation; native file discovery settles asynchronously. Activation has
an on-disk recovery journal. There is no rollback command. After activation,
the manager sweeps superseded receipt-owned mod folders, their matching app-home
`data/<mod>-<revision>` directories, and immutable `releases/<revision>` trees.
An entire revision is retained while any selected component, any JSON layout
(including independently owned/nested layouts), or a running executable/cwd
still uses it. Retained generations are retried on later installs/updates and
`update maintain`, even when the source check is not due.

Linux checks readable `/proc/*/{exe,cwd}` links; processes whose links cannot
be inspected do not block collection, and may still be using a generation.
Other systems require a successful, diagnostic-free `lsof` census. Unreadable
or malformed layouts, symlinks, managed drift and unknown release files retain
the generation. No privileges are acquired and argv is not treated as proof.
A snapshot is not a cross-process launch lock: do not concurrently introduce
references to retired generations.

Before deletion, exact tree snapshots are persisted in the activation journal.
Recovery accepts already-removed files but refuses changed/added files, rechecks
liveness, and retires receipts only after deletion. A newly busy generation
during recovery leaves the journal pending rather than deleting its remaining
files. Superseded owned layout/descriptor sources in `deployments/` are also
removed after activation. Unowned sibling files/directories are preserved.

After activation, the coordinator hook reports `skipped` with reason
`forbidden_caller` when the invoking caller is not authorized to start it.
This does not assert that the coordinator is running; inspect `kit-coord status`
for its current state. Other hook failures remain failures.

The tool records content hashes. Modified managed layouts, mods, executables
or releases block replacement rather than discarding edits. User clones,
shipped Herdr files, `keys.json`, settings, programs, shared/view state and
layout click state are not owned by the updater. One app home is registered
per data directory; use an explicit separate data directory for an independent
installation.

### Selected component installation

`kit-packages.json` declares artifact ownership and the default `herdr-kit`
bundle. Omit `--component` to install the existing complete suite. An exact
component selection installs only its declared binary/mod assets and never
claims another layout:

```sh
cargo build --locked --release -p kit-manager
./target/release/herdr-kit --data-dir /absolute/private-root install \
  --source "$PWD" --app-home /absolute/consumer-app-home \
  --component kit-coord --revision <full-commit>
```

The JSON response returns `components` and `resolved_mods`; the external layout
owner chooses when to reference that exact generation. `kit-coord`, `kit-usage`,
`kit-coord-ui`, `kit-manager` and layout assets (`herdr-kit`) are separately
selected. `kit-coord-ui` requires only kit-coord, never kit-usage; selecting it
includes its coordinator dependency at the same pinned revision. Neither
capability installs the updater or another layout.

`kit-core` supplies shared data-root/path policy, JSON error formatting and
repository-isolated Git commands. It is a build-time Rust dependency, not an
installable mod, executable or service; it has no lifecycle or data subtree.
Cargo builds it automatically for each selected binary. Standalone source
exports must retain `crates/kit-core`, the workspace manifest and Cargo.lock;
the manager already archives the complete committed source before building
only the selected package. `kit-packages.json` lists runtime artifacts, so
`kit-core` needs no entry or installation receipt.

`update apply --component NAME` changes only selected components; omit it to
update the owned set. UI/coordinator dependency pins advance together.
Runtime bindings and layout projection are structural; protocol keys are never
globally renamed. Drift and unowned collisions refuse replacement.

Manager receipts contain only the current selection and artifact ownership.
Receipts from a different format require an explicitly authorized clean
installation; there is no automatic conversion or compatibility reader.

The currently installed pre-pruning receipts still contain removed rollback
fields (`previous`, `previous_selection`); the new manager deliberately rejects
them. Redeployment therefore requires an explicitly authorized **clean manager
installation/ownership cutover**, not `update apply` with the old writer and not
editing those fields away. Preserve the complete `coord/` tree in place:
coordinator journal, configuration, role overrides, task/session files and all
other coordinator state. Preserve live immutable executables at their existing
paths, independently owned layouts and all user app state. Only proven
manager-owned targets may be released for a fresh install; old generations
without ownership in the fresh receipt are not automatically adopted/deleted.
Do not remove `seen.json`, restart live actors, or run an activation hook that
would restart them as part of that cutover.

## Usage statusbar

The named layout preserves the existing 28px Herdr statusbar. Machine, branch
and agent indicators stay on the left. On the right, the compact Limits
readout sits beside the coordinator status. Resting the pointer on Limits shows
a compact anchored hover card with the highest window, freshness and provider
count; click Limits to view all providers, windows, credits and estimates in
the native details dialog (aligned meters at normal width, stacked meters when
narrow). Escape/Close dismisses it. Narrow bars omit the provider name instead
of shrinking the text; the command-palette shortcut still works.

Rust runs `omp usage --json --redact --no-extensions` for Codex, Claude and
Copilot, keeping only anonymous allowlisted quotas. OMP owns authentication and
may refresh its existing credentials; herdr-kit does not read credentials or
make separate provider quota calls. Antigravity usage collection is disabled.
Override OMP source discovery with `KIT_USAGE_OMP_EXECUTABLE` or
`kit-usage snapshot --omp-executable PATH`.

```sh
<data-dir>/bin/kit-usage snapshot --json --agents-working
```

Source checks are spaced five minutes while idle, one minute after success
while agents work, and back off after failures. A private cache/lease and lock
prevent duplicate collectors across mod copies. UI reads normally run once a
minute. Unknown, zero, unlimited, unavailable and stale remain distinct.
Copilot AIC values are not rescaled. Details retain all accounts, reset times
and conditional pace estimates. Quotas are local to this machine, even when
viewing a remote Space. No Cockpit process, state, cache or installed files are
used.

## Coordinator

The coordinator helps a person organize agent work in workstreams and tasks.
It keeps the coordinator and its watcher visible in Herdr terminals, with a
status icon that can start the watcher when it is not running.

Use [the standalone package guide](docs/coordinator/monorepo-p2.md)
to include only kit-coord in another layout, without usage, this layout or an
installed updater. Explicit overrides are `KIT_COORD_DATA_DIR`, `KIT_COORD_HC`
and `KIT_COORD_HERDR_APP`.

```sh
<data-dir>/bin/kit-coord up
<data-dir>/bin/kit-coord status --json
<data-dir>/bin/kit-coord down
```

To try an uninstalled checkout without using an older installed executable,
build once and use a separate data directory:

```sh
cargo build --locked --release -p kit-coord
./target/release/kit-coord --data-dir "$HOME/.local/share/herdr-kit-preview" up
```

Keep that executable in place while the preview runs; rebuilding a running
development binary can invalidate its saved launch path. Suite installation
includes the coordinator status source and the Coordinator dialog.

The person can open and close workstreams, start, send to and close tasks,
release resources, record decisions and instructions, and rate outcomes.
The coordinator can do the same work-management operations, but only the person
can change configuration or ratings and start or stop the coordinator. Delegates
report and add notes to their own tasks. Anyone can read the board, log,
explanations, inbox, roles and statistics. `kit-coord --help` lists commands.

For a closed task whose delegate never reported, the coordinator may record a
separate recovery result already reported by another task:

```sh
kit-coord reconcile-result <closed-task> --source-task <recovery-task> --result /absolute/path/to/result.md
kit-coord release <workstream>
```

Reconciliation requires the exact owned terminal to be definitively finished,
without a foreground process or visible recorded tab. It records provenance,
not a delegate report, and does not remove resources. Ordinary release checks
still apply; live, unknown, missing, or mismatched terminals are refused.

In the Coordinator dialog, choose **Clear context** to request a fresh session
when the coordinator is idle. While waiting, **Restart now** offers a
confirmation before interrupting a turn. The prior session remains in history.

### Delegate host setup

A coordinator can place a task into an existing Space of another Herdr
machine. That machine, the delegate host, runs the same `kit-coord` binary
with its own data directory; it starts no coordinator or watcher and only
answers requests the coordinator signs with a key the two share. Add the host
as a Herdr machine first (`hc machine add <machine>`).

1. On the delegate host, the host operator lists the coordinator in
   `<data-dir>/coord/delegate.json` by its Herdr core id (`hc server status
   --json` on the coordinator's machine), with the folders tasks may run in
   and the roles they may use. Roles come from the host's own
   `<data-dir>/coord/roles` and must be `omp` roles whose program resolves to
   an installed native executable:

   ```json
   {"origins":{"<coordinator core id>":{"name":"<label>","cwd_roots":["/path/to/repos"],"roles":["coord-default"]}}}
   ```

2. On the coordinator's machine, the person enrolls the machine while it is
   connected:

   ```sh
   <data-dir>/bin/kit-coord machines enroll <machine> --host-cli /path/to/host/kit-coord --host-data-dir /path/to/host/data
   ```

   `--host-cli` and `--host-data-dir` name the host's binary and data
   directory, as absolute paths on the host; the coordinator's own data
   directory stays the global `--data-dir`, and the two may be the same path.
   This reads the machine's core id from `hc machine ls`, generates
   a key in `<data-dir>/coord/remote-keys/<machine>.key`, hands it to the
   host, which stores it in `<host data dir>/coord/origin-keys/<coordinator
   core id>.key`, and writes `<data-dir>/coord/machines.json`. Neither side
   ever replaces an existing key; the command prints only the key's
   fingerprint.

3. Place a task with `kit-coord task start --rung 3 --space <machine>/<space-id> …`.
   The board shows its host and whether that host is reachable.

To unenroll, delete the machine's entry from `machines.json` and its key file
on the coordinator's machine, and the coordinator's entry from `delegate.json`
and its key file on the host. Key files and their directories must be owned
by the user with modes 0600 and 0700; anything else is refused rather than
fixed.

### Blocked delegates

The Coordinator dialog and each new coordinator session's startup read keep a **Needs you**
item for every blocked/question episode, including its message, tab, terminal
and start time. Acknowledging the inbox or handing off does not dismiss it;
blocked tasks are not counted or displayed as simply running. The existing
80px coordinator bar item stays in its attention color while anything needs
you; when the counts do not fit, it keeps the needs-you count (`● 1`) beside
the icon. The bottom-bar layout is unchanged.

These open items are derived directly from journal events, not a second queue.
They resolve on attention clear, a subsequent non-blocked report, task close,
or the coordinator's answer (`task send` or an answer to its linked question).
Progress updates alone do not resolve a blocker. A repeated blocked signal
updates the same episode rather than adding another item.

If the coordinator has not handled an episode, the watcher reminds it after
10 minutes, then after gaps of 20, 40, 80 and 160 minutes, capped at 4 hours.
Only successful deliveries advance this journal-backed schedule; restarts
do not reset it and a long absence produces no catch-up burst.
Use `kit-coord ask --task TASK "..."` to queue the person-facing question:
an open question linked to that task pauses its reminders, and its answer
resolves the item. Clearing the blocker also closes that episode's linked
questions automatically. There are no repeating person-facing notifications.
The existing configuration keys `blocked_reminder_secs` (600) and
`blocked_reminder_cap_secs` (14400) control the initial gap and cap.

The latest handoff note is included at the beginning of the next startup
read and consumed when that coordinator session starts successfully.


### Coordinator dialog

Clicking the running coordinator status item under the sidebar footer opens the
dialog. It shows needs-you items, your messages, coordinator replies and
workstream receipts; each receipt can expand to a trace. The menu offers the
Journal, raw terminal and Clear context. When off or degraded, the
status item starts or repairs the coordinator instead. Standalone `kit-coord`
focuses the raw terminal when running. See
[docs/coordinator/dialog.md](docs/coordinator/dialog.md) for the full layout.

The Journal lists events newest first, grouped by day and workstream, in plain
sentences; click an event for its reason, task and raw fields. System events
(watcher, inbox, resources, nudges, turns, coordinator sessions) are hidden
unless "System events" is checked.

The package manager binds the dialog to the coordinator at the same revision.
`kit-coord-ui` is mounted as an invisible block that receives the `show`
command; the herdr-kit bar sends it through its `coord_ui_mod` prop.

Question options send an answer; Reply selects a question for the composer.
The send icon delivers the draft, and Enter inserts a newline. The composer
wraps and grows to six lines, then scrolls. Working state and elapsed time
come from the coordinator's actual hc turn.
Reduce motion in the menu stops the receipt spinner and the working pulse; the
OS animation preference is read once when the view opens when no override is
set. The motion override is kept across revision-named suite updates.

```sh
kit-coord conversation --json
kit-coord say --text 'A message for the coordinator'
```

`say` is person-only and always targets the recorded coordinator, never a
delegate. It sends the text unchanged through supported `hc send`, under the
same terminal lock as watcher delivery. `--question QID` records an answer
only after confirmed delivery. Use `kit-coord task send` for delegates.

`conversation` projects the exact current coordinator OMP session's active
branch. It excludes thinking, tool results, intermediate tool-use replies,
the startup brief and operational input. It reads the recorded session,
not terminal screen text, and reports missing, ambiguous or malformed
sources explicitly. After Clear context, prior-session replies remain in
OMP history rather than being copied into the new session's conversation.
The mod itself reads only coordinator CLI JSON. If kit-coord or the
coordinator is unavailable, it keeps the draft and shows a clear state.

State lives under `<data-dir>/coord/`, including the append-only journal,
configuration, roles and task files. The product is machine-neutral: it ships
the coordinator instructions and two portable built-in roles, `coord-main`
(the coordinator) and `coord-default` (a general delegate), both `omp` on the
harness default model. A machine's own role set, models, subscriptions and
fallbacks are local role files in `<data-dir>/coord/roles/`, and optional
helper commands for the coordinator are local extensions in
`<data-dir>/coord/extensions.json` (`kit-coord ext [NAME]`). The coordinator's
first message lists the roles that can start on the machine, derived from the
role files' `description` and `fallback` fields (`kit-coord roles --guidance`
previews it). See [setting up a machine](docs/coordinator/machine-setup.md),
including a Copilot-only example role set and a local extension.

`kit-coord roles` lists effective roles as JSON (`source`: `builtin`, `file`, or
`override`, `available` with `unavailable_reason` when the role's program is
not on `PATH`, `description`, `fallback`, resolved fields, `resolved_model`,
`steering`, prompt `body`, and per-role subscription `usage` read via
`kit-core` from the shared `kit-usage` cache). `kit-coord task start` refuses
roles whose harness is not installed (`harness_unavailable`) and roles whose
subscription is `exhausted` or `not_signed_in` (`subscription_exhausted` /
`subscription_not_signed_in`) unless `--allow-exhausted` is explicitly passed.
Harness support for `omp`, `agy`, `claude`, `codex` and `copilot` is built in;
`omp` and steering-enabled `agy` roles support mid-turn steering. Create,
edit, reset and delete roles with `kit-coord roles create|edit|reset|delete`,
or manage them from the Coordinator dialog's `⋯` → **Roles** view. See
[roles and models](docs/coordinator-spec.md#roles-and-models) for role-file
details, usage-aware fallback rules, resume rules, steering limits and
statistics.
Autostart is controlled by coordinator configuration. The watcher is a
`kit-coord watch` subcommand running in an hc terminal, not a hidden service.

The coordinator never closes spaces created by the person, never types into
startup dialogs or mid-task permission prompts (trusted-repo worktrees use
verified per-launch harness flags without editing persistent config; remaining
startup dialogs surface on the board for the person), and does not reopen a
coordinator tab the person closed.
The journal includes insight records such as operation and cause identifiers,
ratings and outcomes; `kit-coord stats --json` summarizes them. See
[the coordinator specification](docs/coordinator-spec.md) for the full model
and safety rules.

## Restarting live OMP sessions

After `omp` is upgraded, sessions that are already running keep the old (often
deleted) executable. `herdr-kit omp` finds them and restarts them in place with
OMP's own `/restart`: same terminal, process id, session file, model and
thinking level. Linux only.

```sh
# once per machine; sessions pick it up when they next start or /restart
omp plugin link /path/to/herdr-kit/omp-plugin
herdr-kit omp status            # read-only census, the preview of a run
herdr-kit omp restart t3 docs   # named terminals (address or name)
herdr-kit omp restart --all     # every eligible personal OMP session
herdr-kit omp restart --all --force # also current images, to load changed extensions
```

Without `--force`, current images are left alone. With `--force`, named targets
or `--all` also consider current images; it does not override any safety check.
Sessions that started without the plugin cannot reload it this way: they are
skipped as `no_bridge`, and rerunning or scheduling the command never changes
that. OMP 19.1.1 gives a running session no way to load a plugin or restart
except input typed into its own terminal, so each of them needs one restart by
the person (`/restart` when its last turn finished and nothing runs, or `/exit` and
`omp --resume <session>` in a shell) or a new session; after that it has the
bridge and later runs reach it. `omp status` previews the default
(upgrade-only) behavior.

Nothing is typed into terminals. The plugin in each session takes a request
addressed to its exact process (pid, start time, loaded image) through a
private `$XDG_RUNTIME_DIR/herdr-kit/omp` directory and decides in one
synchronous step on OMP's own event loop: idle, nothing queued, no background
job, an empty composer that has keyboard focus (no dialog or picker open), a
saved transcript, at least 30 s since it loaded, and its launcher now names
the target executable. Only then does it submit `/restart`.

`/restart` always relaunches with `--restore`, which goes on with any turn or
subagent it considers unfinished, and that cannot be switched off. So the
plugin also refuses (`restorable_tail`, `restorable_subagent`) unless the
session's branch and every subagent transcript below it end in a finished
answer or a recorded normal exit, a rule stricter than OMP's own. Preflight
checks `omp --help` for `--restore` and reports `target.restore_flag` in JSON
output, without blocking restarts on a baked-in OMP version list.

Runs are serial and hold a lock. Every session is re-checked right before it
is asked; afterwards the same process must run the target image with the same
terminal, session, model and thinking, and must not have started work on its
own. The first failure, Ctrl-C or a target change stops the run; the JSON
result lists `restarted`, `skipped` (with the reason), `failed`, `current` and
`not_attempted` sessions. A plain rerun only touches what is still old; a
forced rerun can restart eligible current sessions again.
Skipped: remote, coordinator-managed and calling terminals, sessions without
the plugin, busy, drafting or `--restore`-unsafe sessions, sessions sharing a
session file, and launchers that do not resolve to the target (for example a
versioned path). Stopped sessions are Revive's job; the coordinator restarts
through `kit-coord`; OMP's shared worker daemon is left alone.

The submit uses `TUI.injectDebugInput`, which OMP documents for debug and test
input; the plugin checks it exists and refuses otherwise. It is meant to be
replaced by an extension restart API
([can1357/oh-my-pi#15236](https://github.com/can1357/oh-my-pi/issues/15236))
that can also relaunch with `--resume` instead of `--restore`.

## Structure and extension boundary

- `Cargo.toml`: workspace, shared dependency versions and lockfile; no kit-core.
- `kit-packages.json`: explicit packages, binary/mod/layout ownership and bundle.
- `crates/kit-manager/src/main.rs`: optional installation/update CLI only.
- `crates/kit-manager/src/omp.rs`: `herdr-kit omp` census and serial restart.
- `omp-plugin/`: opt-in OMP plugin answering `herdr-kit omp restart`.
- `crates/kit-coord/`: independent coordinator CLI, engine, roles and fixtures.
- `mods/kit-coord/`: independent native status source and strip.
- `crates/kit-usage/`: independent usage CLI, bounded OMP adapter and cache.
- `crates/kit-deck/`: standalone OpenDeck (OpenAction) Stream Deck plugin and CLI.
- `crates/kit-manager/src/manager/`: selected builds/receipts/activation/recovery.
- `mods/kit-usage/`: native GPUI presentation and pure view model.
- `mods/herdr-kit-bar/`: host chrome, readout composition and optional maintenance.
- `layouts/herdr-kit.json`: managed personal layout, built-in mods reused.

Independent capabilities belong in their own vertical packages, not behind an
accidental usage or updater dependency. Shared third-party versions and the
small compatible data-path policy do not justify a core service. Future
secure-store adapters must keep credentials in Rust and the OS keychain, use
them internally or through a child tool's supported input, and never return
them to JS/JSON or put them in argv/logs. This is an exposure policy, not a
same-user process sandbox. No secret-store commands ship today.

The suite's layout composes `kit-coord` and `kit-usage` together. Standalone
`kit-deck` adds an optional OpenDeck / OpenAction Stream Deck extension.

## Stream Deck (OpenDeck)

`crates/kit-deck/` provides a standalone Rust OpenAction plugin (`dev.herdr.kit.sdPlugin`)
for Stream Deck hardware via OpenDeck, surfacing live `hc` agents, Coordinator
needs-you inbox items, quick replies, and Codex/Claude/Copilot
usage gauges without reading provider credentials:

```sh
cargo build --locked --release -p kit-deck
./target/release/kit-deck status --json
./target/release/kit-deck install
```

See [crates/kit-deck/README.md](crates/kit-deck/README.md) for actions,
Property Inspector options, and recommended 5×3 layouts.

## Verification and provenance

Unit checks are the two commands above; native acceptance additionally needs
`herdr-app check` and a real window/screenshot in an isolated app home/core.
Never test update/recovery experiments against a personal running installation.
Native macOS verification remains unperformed.

The usage parser/scheduling and view calculations adapt MIT-licensed Cockpit
by Konni Hartmann. Repository packaging follows Herdr's documented layout/mod
convention, illustrated by [herdr-max](https://github.com/maxjkfc/herdr-max);
its installer, keybindings and unrelated automation are not copied.
