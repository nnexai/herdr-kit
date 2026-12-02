---
name: herdr-share
description: Build and share rich, multi-artifact implementation plans and analyses with colleagues inside Herdr, and incorporate review comments back into your work.
---

# herdr-share Agent Skill

Use `herdr-share` whenever the user asks to share an implementation plan, architectural analysis, spike findings, or proposed diff with a colleague for async review or live pair review in Herdr.

## Core Workflow: Build a Rich Multi-Artifact Bundle

A bundle is a versioned package containing a primary Markdown narrative plus typed supporting artifacts (Mermaid/SVG diagrams, git diffs, code excerpts, screenshots, or optional HTML demos).

### 1. Initialize a Draft
```sh
herdr-share draft init \
  --title "Short descriptive title" \
  --summary "1-2 sentence TL;DR of goal & approach" \
  [--jira PROJ-123] \
  [--harness claude|codex|omp|agy|copilot] \
  [--terminal "$HERDR_TERMINAL"] \
  --json
```
Save the returned `draft_id`. Repository name, branch, base commit SHA, GitLab base URL, and Jira key (if present in branch/title) are detected automatically.

### 2. Add Typed Artifacts
Prefer native GPUI-renderable formats so colleagues can read everything directly inside Herdr without opening a browser:
- **`markdown`** — Main plan, analysis, tradeoffs, or Q&A digest. Use clear `## Section Headings` (each heading becomes an independently commentable block in Herdr). Reference repo files as `` `path/to/file.rs:10-40` `` — `herdr-share` automatically rewrites them into clickable `repo://` links. Markdown also renders rich inline embeds natively inside Herdr:
  - Inline Mermaid diagrams via fenced ```` ```mermaid ```` blocks
  - Inline bar charts/graphs via fenced ```` ```chart ```` blocks (`title:`, `unit:`, `Label: value` lines or JSON)
  - Inline vector graphics via fenced ```` ```svg ```` blocks
  - Inline images via `![Caption](artifact.png)` or `![Diagram](flow.mmd)` (resolving bundled artifacts, local paths, or `data:image/...` URIs)
- **`mermaid`** — Architecture, sequence, or state diagrams (`.mmd`). Automatically rendered to SVG so it displays crisply inside Herdr.
- **`svg` / `image`** — Diagrams, wireframes, or screenshots (`.svg`, `.png`, `.jpg`, `.webp`).
- **`diff`** — Proposed patch or current working tree diff (`--git-diff` or `--git-staged`).
- **`code`** — Focused source excerpt.
- **`html`** — Only for genuinely interactive visuals (e.g., flamegraphs, interactive prototypes); Herdr opens these safely in a local browser on demand.

```sh
# From an existing file
herdr-share draft add <draft_id> --kind markdown --label "Implementation Plan" --file path/to/plan.md

# Directly from stdin
herdr-share draft add <draft_id> --kind mermaid --label "Request Flow" --name flow.mmd --stdin <<'EOF'
flowchart LR
  Client --> Gateway --> Worker
EOF

# Include current uncommitted git diff automatically
herdr-share draft add <draft_id> --kind diff --label "Current Working Diff" --git-diff
```

### 3. Verify & Publish (or Publish Revision N+1)
```sh
# Check discovered peers if you want to notify someone directly
herdr-share peers --json

# Publish a brand-new bundle (v1)
herdr-share draft publish <draft_id> [--to @colleague] [--json]

# Or publish an updated revision (v2, v3...) after addressing feedback
herdr-share draft publish <draft_id> --update <bundle_id> [--json]
```
Secrets (e.g., `glpat-`, `ghp_`, `sk-`, `AKIA`, private keys) are automatically redacted before upload unless `--no-redact` is explicitly requested by the user.

Always report back to the user with:
- The bundle ID and revision (`hs-... · v1`)
- The `herdr-share://<id>` handle and web preview URL
- Which artifacts were bundled and whether any secrets were redacted.

## Incorporating Colleague Feedback

When the user asks to check or apply review comments on a shared bundle:
```sh
herdr-share fetch <bundle_id> --json
```
Inspect `comments` (especially entries where `resolved == false`), address each concern in the plan/code, resolve addressed comments if appropriate (`herdr-share resolve <bundle_id> <comment_id>`), and publish `rev N+1` (`herdr-share draft publish <new_draft_id> --update <bundle_id>`).

## Exporting Finalized Plans to Enterprise Tools
Once approved, generate ready-to-paste summaries for Jira, GitLab, or Confluence:
```sh
herdr-share export <bundle_id> --format jira|gitlab|confluence|markdown
```
