# herdr-share

Multi-artifact implementation plan sharing, live pair review, central relay/rendezvous server, native Herdr app mod, and harness-agnostic Agent Skill.

## Architecture

- **Central Relay Server (`herdr-share server`)**: Single Rust binary serving REST (`/api/v1/*`), live WebSocket presence/rooms (`/ws`), content-addressed versioned bundle storage, and a built-in dark-mode web fallback viewer (`/view/<id>`).
- **Local CLI & Agent Skill (`herdr-share draft ...` / `herdr-share --skill`)**: Lets any coding agent (Claude, Codex, Copilot, OMP, Antigravity) progressively assemble a multi-artifact bundle (Markdown plans with auto `repo://` links, Mermaid diagrams auto-rendered to SVG, git diffs, screenshots, optional HTML demos) with automatic secret redaction and publish `v1`, `v2`, …
- **Native Herdr Mod (`mods/herdr-share`)**: Opens shared bundles as a native GPUI tab (`Review Hub`), renders Markdown split into commentable sections, displays SVG/Images & color-coded diffs natively, syncs live peer focus (**Follow Author**), injects unresolved comments straight back into your agent terminal (**→ Agent**), and lets reviewers spawn a pre-seeded local agent tab (**Fork → My Agent**).

## Quickstart (Prototype)

```sh
# 1. Build
cargo build --locked --release -p herdr-share

# 2. Start the central relay server (local or on a shared internal VM)
./target/release/herdr-share server --bind 0.0.0.0:8787

# 3. Point your client at the server & set your handle
./target/release/herdr-share config --set-server http://127.0.0.1:8787 --set-handle @you

# 4. Install the native Herdr mod & Agent Skill
./target/release/herdr-share install-mod
./target/release/herdr-share install-skill

# 5. Seed a rich multi-artifact demo bundle and open it natively in Herdr!
./target/release/herdr-share demo
./target/release/herdr-share open <bundle-id>
```

Or open the full Review Hub tab anytime in Herdr:
```sh
herdr-app do tab.new '{"name":"Herdr Share","mod":"herdr-share","props":{"view":"hub"}}'
```
