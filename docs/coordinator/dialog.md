# Coordinator dialog

`kit-coord-ui` shows one dialog for talking to the coordinator, reviewing its work, and managing roles. It reads and writes only through the coordinator CLI (`status`, `conversation`, `log`, `board --all`, `roles`), and it sends messages only with `say`.

## What it answers, in order

1. **Does anything need me?** Open questions and blocked delegates are pinned at the top, and only while there are any.
2. **What happened to what I asked?** The stream shows your messages, the coordinator's replies, and a live *receipt* per workstream under the ask that started it.
3. **What is the coordinator doing right now?** A quiet working line above the composer.

Everything else is record: rungs, resources, nudges, models, paths and watcher plumbing. It lives in a receipt's trace or in the Journal. The dialog does not repeat agent process status, because Herdr's Agents list already shows it.

## Opening it

The coordinator item in the kit row under the sidebar footer is the only entry point. When the sidebar is folded to a rail, the item shows only its icon, which still takes the attention colour.

- **Running coordinator:** left-click opens the dialog. Right-click opens it in any state.
- **Off or degraded:** left-click starts or repairs the coordinator.
- **Needs you:** the item turns to its attention colour. When the counts do not fit its 80px, it keeps the needs-you count (`● 1`).
- **Mounting:** `kit-coord-ui` is mounted as an invisible 0px block that receives the `show` command; the bar sends it through its `coord_ui_mod` prop.
- **Standalone `kit-coord`** (without the dialog): clicking its status item focuses the raw coordinator terminal.

## Parts

- **Header**
  - The title "Coordinator" and a state badge: Idle, Working · 0:12, Off or Degraded.
  - A ⋯ menu with Journal, Roles, Show raw coordinator, Clear context and Reduce motion. Clear context is the graceful restart; it is hidden while the coordinator is off. While a restart is pending, the menu instead offers "Restart now…" behind a confirmation.
  - A close ×.
- **Needs you**
  - One block per item: the workstream title, age, the text (clamped to 3 lines), option chips and "Reply…".
  - A chip sends that option as the answer (`say --question`). "Reply…" puts an "Answering: …" chip above the composer.
  - At most two blocks show at once.
  - Questions come only from the authoritative `open_questions` projection. Blocked, stalled and start-blocked tasks come from the board's attention items. Linked questions are never shown twice.
- **Stream** (newest at the bottom; it follows new content while you are at the bottom, and "Jump to latest" returns there)
  - **Days:** separators read Today, Yesterday or a date with a subtle hairline rule. Earlier days collapse to one toggle line, e.g. "▸ Mon Nov 16 — 8 workstreams, all done".
  - **Your message:** a bordered raised block with its monospace time. Messages come from the current session's conversation and from journal `coord.sent` entries, so asks sent from the dialog survive coordinator restarts. Asks typed into the raw terminal show only for the current session.
  - **Coordinator reply:** plain markdown text on the dialog surface.
  - **Receipt:** one per workstream that has `ws.opened` in the loaded journal or appears on the board; board data wins.
    - Placement: it hangs under the latest person message at most 10 minutes before the workstream opened, with no other message in between. Otherwise it stands alone at its open time.
    - Layout: two lines for attachment-free receipts. Line one has a state glyph (spinner, ✓, !, ?), the title, the space and the duration. Line two is one truncated sentence: progress, outcome, the blocker or "Waiting on you ↑". When a workstream has report attachments, a compact inline strip of filename chips sits directly under line two, ordering the latest distinct files first (up to 4 visible immediately, with a quiet `+N more` inline toggle for additional/earlier items and bounded chip widths so long names truncate cleanly without shifting layout).
    - Interaction: hover shows "Open terminal" and "Trace" in the same fixed-size slot as the space and duration, so the row never shifts (shortening to "Terminal" / "Hide" inside a compact fixed slot below 460px width). Clicking the receipt title row toggles the chronological trace and its terminal/space links (with a date separator whenever the day changes).
    - Attachments & inline previews: clicking any attachment chip toggles a structured inline preview drawer directly beneath the chips (1 click at both normal and narrow widths, with no nested dialog or subpage). Safe raster images (`PNG`, `JPEG`, `WebP`, `GIF`) load on demand on a centered preview stage via bounded Rust header/dimension validation and ephemeral mod-data staging (`data/<mod>/preview/`, cleaned on hide/switch/close); logs, text, markdown and HTML load on demand as scrollable inert plain text (64 KiB cap, ANSI/control characters stripped, no HTML execution); unavailable (`Missing`, `Pruned`, `Remote`, `Blocked`) and non-previewable files show their status cleanly. When a receipt has multiple attachments, the preview header includes a compact `‹ i/N ›` stepper alongside quiet secondary actions (`Open`, `Browser…` with inline HTML confirmation strip, `Reveal`, `Copy`, `×`) so multiple files can be inspected in place without open/back loops; available local chips also support native `drag_paths`. Esc closes open previews before dismissing the dialog. Live `lstat` availability (`kit-coord artifacts list --ws <ws> --json`) is fetched lazily on first attachment click or trace expand, never on the 2-second poll. Needs-you cards and expanded journal entries reuse the same compact chip and inline preview drawer.
  - **Echo line:** a workstream gets at most one echo. It is a one-line "✓ title — outcome" that appears only when a person message or reply lies between the receipt and its latest done, blocked or question report. Its ↑ jumps to the receipt.
- **Working line and composer**
  - **Working line:** the coordinator's real turn step and elapsed time. The pulse stops under reduced motion.
  - **Composer:** multi-line with recessed surface and live focus border. Enter inserts a newline; only the send icon sends, and it is disabled when the text is empty.
  - **Off:** the composer is replaced by "Coordinator is off" and a Start button.
  - **Notices:** delivery confirmations fade after a few seconds; failures stay.
- **Journal** (from ⋯, back arrow to return)
  - Newest first, grouped by day, then by runs of one workstream whose title is shown once.
  - Each row is "time · glyph · sentence" on one line, in plain language with no tiers, rungs or ids (with a quiet `· N files` suffix when a report carries attachments). Click a row for the full sentence, a framed block of the reason, task and raw fields, and any report attachments with the same contextual actions and inline image preview.
  - "System events" (off by default) adds watcher, inbox, resource, nudge, turn and coordinator-session events.
  - "Load older" pages backwards.
- **Roles** (from ⋯, back arrow to return)
  - Keeps the same dialog header and horizontal margins as the stream (adapting margins and form stacking cleanly below 460px width).
  - Lists effective roles with name, harness, model, effort and source (`builtin`, `file`, `override`), filterable with a top search input and "+ New role" button at the top.
  - Hovering a role swaps its right-hand source slot for per-role actions (`Edit`, `Copy`, and `Delete` or `Reset`) inside the same fixed-size slot so rows never shift.
  - Clicking a role opens its detail view (all resolved fields and prompt body); actions (`Edit`, `Copy`, `Delete`/`Reset`, `Save`/`Cancel`) sit in the top bar with no bottom-anchored buttons.
  - All creates, edits, overrides, resets and deletes go through `kit-coord roles`.

There are no keyboard shortcuts. Enter (newline in the composer, or activating a focused control) and Esc (close the menu, then the dialog) are the only key handling.
