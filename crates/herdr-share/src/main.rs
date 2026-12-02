use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use herdr_share::capture::{
    capture_git_diff, capture_terminal_snapshot, detect_repo_context, discover_artifacts,
    export_bundle_text, format_feedback_prompt, rasterize_svg_to_png, render_mermaid_to_svg,
    send_prompt_to_terminal, serve_html_preview,
};
use herdr_share::client::{ShareClient, ws_recv, ws_send};
use herdr_share::model::{
    AnchorType, ArtifactInput, ArtifactKind, BundleDetailResponse, BundleSummary, ClientConfig,
    Comment, CommentAnchor, CreateCommentRequest, DraftArtifact, DraftBundle, PeerInfo,
    PingRequest, PublishBundleRequest, PublishRevisionRequest, ResolveCommentRequest, ReviewState,
    StunResponse, SubmitReviewRequest, WsMessage, encode_base64, normalize_handle, now_ms,
    random_id,
};
use herdr_share::server::{ServerConfig, bind_server, serve_loop};
use herdr_share::skill::{SKILL_MD, install_skill};
use herdr_share::storage::{LocalStore, ServerStore, safe_filename};
use kit_core::paths::{SymlinkMessage, data_root, find_executable, home, path_dirs, write_atomic};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::Command;

#[derive(Parser)]
#[command(
    name = "herdr-share",
    about = "Multi-artifact plan sharing, live pair review, and relay server for Herdr",
    version
)]
struct Cli {
    /// Override data root (defaults to herdr-kit data directory).
    #[arg(long, global = true, env = "HERDR_KIT_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Override relay server URL (e.g. http://127.0.0.1:8787).
    #[arg(long, global = true, env = "HERDR_SHARE_SERVER")]
    server: Option<String>,

    /// Override your @handle.
    #[arg(long, global = true, env = "HERDR_SHARE_HANDLE")]
    handle: Option<String>,

    /// Override optional bearer token.
    #[arg(long, global = true, env = "HERDR_SHARE_TOKEN")]
    token: Option<String>,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    /// Print the Agent Skill (SKILL.md) for teaching agents how to build & share bundles.
    #[arg(long)]
    skill: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the central relay, rendezvous, presence & versioned bundle server.
    Server {
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: String,
        #[arg(long)]
        public_url: Option<String>,
        #[arg(long)]
        store_dir: Option<PathBuf>,
    },
    /// View or update local client configuration (server URL, handle, token, preferred agent).
    Config {
        #[arg(long)]
        set_server: Option<String>,
        #[arg(long)]
        set_handle: Option<String>,
        #[arg(long)]
        set_token: Option<String>,
        #[arg(long)]
        clear_token: bool,
        #[arg(long)]
        set_agent: Option<String>,
        #[arg(long)]
        clear_agent: bool,
    },
    /// Progressively build a multi-artifact bundle (ideal for agents via SKILL.md).
    Draft {
        #[command(subcommand)]
        action: DraftAction,
    },
    /// Discover candidate plans, diffs, diagrams, and harness artifacts in a folder.
    Capture {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        terminal: Option<String>,
        #[arg(long)]
        harness: Option<String>,
    },
    /// One-shot publish a bundle from files, git diff, and/or terminal snapshot.
    Publish {
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        summary: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        jira: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        terminal: Option<String>,
        #[arg(long = "file")]
        files: Vec<PathBuf>,
        #[arg(long)]
        git_diff: bool,
        #[arg(long)]
        include_terminal: bool,
        #[arg(long = "to")]
        recipients: Vec<String>,
        #[arg(long)]
        update: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        no_redact: bool,
    },
    /// List shared bundles from the server.
    List {
        #[arg(long)]
        inbox: bool,
        #[arg(long)]
        mine: bool,
    },
    /// Fetch a bundle and materialize its artifacts into the local cache.
    Fetch {
        bundle_id: String,
        #[arg(long)]
        rev: Option<u32>,
    },
    /// Open a shared bundle directly in a native Herdr tab (via herdr-app).
    Open {
        bundle_id: String,
        #[arg(long)]
        mod_name: Option<String>,
    },
    /// Add a review comment anchored to an artifact, section, or line.
    Comment {
        bundle_id: String,
        #[arg(long)]
        body: String,
        #[arg(long)]
        artifact: Option<String>,
        #[arg(long)]
        section: Option<String>,
        #[arg(long)]
        line: Option<usize>,
        #[arg(long)]
        quote: Option<String>,
        #[arg(long)]
        parent: Option<String>,
    },
    /// Resolve or reopen a review comment.
    Resolve {
        bundle_id: String,
        comment_id: String,
        #[arg(long)]
        reopen: bool,
    },
    /// Submit a review decision (approve, changes_requested, commented).
    Review {
        bundle_id: String,
        #[arg(long)]
        decision: String,
        #[arg(long)]
        note: Option<String>,
    },
    /// Ping one or more colleagues' Herdr statusbars to look at a bundle.
    Ping {
        bundle_id: String,
        #[arg(long = "to")]
        recipients: Vec<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// List online peers connected to the relay server.
    Peers,
    /// Query server health & reflexive network address.
    Health,
    /// Format unresolved comments and inject them into a Herdr agent terminal via `hc send`.
    SendToAgent {
        bundle_id: String,
        #[arg(long)]
        terminal: Option<String>,
        #[arg(long)]
        all_comments: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Export a bundle summary formatted for Jira, GitLab, Confluence, or Markdown.
    Export {
        bundle_id: String,
        #[arg(long, default_value = "markdown")]
        format: String,
    },
    /// Serve a local HTML artifact safely on 127.0.0.1 and open it in the browser.
    PreviewHtml {
        file: PathBuf,
        #[arg(long, default_value_t = 90)]
        timeout_secs: u64,
        #[arg(long)]
        no_open: bool,
    },
    /// Rasterize an SVG diagram to a crisp PNG for native GPUI `image()` rendering.
    RasterizeSvg {
        input: PathBuf,
        output: PathBuf,
        #[arg(long, default_value_t = 2)]
        zoom: u32,
    },
    /// Render a Mermaid diagram directly to a crisp PNG for inline Markdown GPUI rendering.
    RasterizeMermaid {
        input: PathBuf,
        output: PathBuf,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, default_value_t = 2)]
        zoom: u32,
    },
    /// Stream real-time WebSocket events (peers, invites, focus, comments) as JSON lines.
    Watch {
        #[arg(long)]
        room: Option<String>,
    },
    /// Seed a realistic multi-artifact demo bundle on the relay server so you can try the UI right away.
    Demo {
        #[arg(long = "to")]
        recipients: Vec<String>,
    },
    /// Install `mods/herdr-share` into Herdr's app home wired to this binary.
    InstallMod {
        #[arg(long)]
        app_home: Option<PathBuf>,
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long)]
        mod_name: Option<String>,
    },
    /// Clone an existing Herdr layout with a `herdr-share` statusbar entry and optionally switch to it.
    InstallLayout {
        #[arg(long)]
        app_home: Option<PathBuf>,
        #[arg(long, default_value = "herdr-kit")]
        from: String,
        #[arg(long, default_value = "herdr-kit-share")]
        name: String,
        #[arg(long, default_value = "herdr-share")]
        mod_name: String,
        #[arg(long)]
        no_switch: bool,
    },
    /// Install the herdr-share Agent Skill (SKILL.md) for Claude/Agy/Codex/OMP.
    InstallSkill {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Print the Agent Skill (SKILL.md).
    Skill,
}

#[derive(Subcommand)]
enum DraftAction {
    /// Start a new multi-artifact draft bundle.
    Init {
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        summary: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        jira: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        terminal: Option<String>,
    },
    /// Add an artifact to a draft from a file, stdin, or live git diff.
    Add {
        draft_id: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        git_diff: bool,
        #[arg(long)]
        git_staged: bool,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        primary: bool,
    },
    /// Inspect a draft bundle.
    Show { draft_id: String },
    /// List local drafts.
    List,
    /// Publish a draft bundle to the relay server (as v1 or --update <bundle_id> for vN+1).
    Publish {
        draft_id: String,
        #[arg(long = "to")]
        recipients: Vec<String>,
        #[arg(long)]
        update: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        no_redact: bool,
        #[arg(long)]
        keep_draft: bool,
    },
}

fn resolve_config(cli: &Cli, local: &LocalStore) -> Result<ClientConfig> {
    let mut cfg = local.load_config()?;
    if let Some(s) = &cli.server {
        cfg.server_url = s.trim().to_string();
    }
    if let Some(h) = &cli.handle {
        cfg.handle = normalize_handle(h);
    }
    if let Some(t) = &cli.token {
        cfg.token = Some(t.trim().to_string());
    }
    Ok(cfg)
}

fn clean_bundle_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("herdr-share://") {
        return rest.trim_matches('/').split('/').next().unwrap_or(rest).to_string();
    }
    if let Some((_, tail)) = trimmed.rsplit_once("/view/") {
        return tail.split('?').next().unwrap_or(tail).trim_matches('/').to_string();
    }
    trimmed.to_string()
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        let wants_json = std::env::args().any(|a| a == "--json");
        if wants_json {
            println!("{}", kit_core::error::json(&err, "herdr_share_error"));
        } else {
            eprintln!("error: {err:#}");
        }
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    if cli.skill {
        print!("{SKILL_MD}");
        return Ok(());
    }
    let Some(command) = cli.command.as_ref() else {
        println!("Run `herdr-share --help` for commands, or `herdr-share --skill` for the Agent Skill.");
        return Ok(());
    };

    let root = data_root(cli.data_dir.clone())?;
    let local = LocalStore::open(&root)?;

    match command {
        Commands::Skill => {
            print!("{SKILL_MD}");
            Ok(())
        }
        Commands::InstallSkill { dir } => {
            let report = install_skill(dir.as_deref())?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for p in &report.installed_paths {
                    println!("Installed skill: {p}");
                }
            }
            Ok(())
        }
        Commands::Server {
            bind,
            public_url,
            store_dir,
        } => {
            let dir = store_dir
                .clone()
                .unwrap_or_else(|| root.join("share-server"));
            let store = ServerStore::open(dir.clone())?;
            let cfg = ServerConfig {
                bind: bind.clone(),
                public_url: public_url.clone(),
                token: cli.token.clone(),
            };
            let (addr, state, listener) = bind_server(store, cfg).await?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "listening",
                        "addr": addr.to_string(),
                        "store_dir": dir.to_string_lossy(),
                        "web_url": format!("http://{addr}/"),
                        "ws_url": format!("ws://{addr}/ws"),
                    })
                );
            } else {
                eprintln!("herdr-share relay listening on http://{addr}/");
                eprintln!("  WebSocket relay: ws://{addr}/ws");
                eprintln!("  Storage dir:     {}", dir.display());
                if cli.token.is_some() {
                    eprintln!("  Auth:            Bearer token enabled");
                }
            }
            serve_loop(state, listener).await
        }
        Commands::Config {
            set_server,
            set_handle,
            set_token,
            clear_token,
            set_agent,
            clear_agent,
        } => {
            let mut cfg = local.load_config()?;
            let mut changed = false;
            if let Some(s) = set_server {
                cfg.server_url = s.trim().trim_end_matches('/').to_string();
                changed = true;
            }
            if let Some(h) = set_handle {
                cfg.handle = normalize_handle(h);
                changed = true;
            }
            if let Some(t) = set_token {
                cfg.token = Some(t.trim().to_string());
                changed = true;
            }
            if *clear_token {
                cfg.token = None;
                changed = true;
            }
            if let Some(a) = set_agent {
                cfg.preferred_agent = Some(a.trim().to_string()).filter(|s| !s.is_empty());
                changed = true;
            }
            if *clear_agent {
                cfg.preferred_agent = None;
                changed = true;
            }
            if changed {
                local.save_config(&cfg)?;
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&cfg)?);
            } else {
                println!("server: {}", cfg.server_url);
                println!("handle: {}", cfg.handle);
                println!("agent:  {}", cfg.preferred_agent.as_deref().unwrap_or("(auto)"));
                println!("token:  {}", if cfg.token.is_some() { "(set)" } else { "(none)" });
                println!("config: {}", local.config_path().display());
            }
            Ok(())
        }
        Commands::Draft { action } => handle_draft(&cli, &local, action).await,
        Commands::Capture {
            cwd,
            terminal,
            harness,
        } => {
            let dir = cwd
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let report = discover_artifacts(&dir, terminal.as_deref(), harness.as_deref());
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("Suggested title: {}", report.suggested_title);
                if let Some(r) = &report.context.repo_name {
                    println!(
                        "Repo: {r} ({})",
                        report.context.branch.as_deref().unwrap_or("?")
                    );
                }
                for c in &report.candidates {
                    let mark = if c.selected_by_default { "[x]" } else { "[ ]" };
                    println!("  {mark} {} ({:?}, {} bytes, {})", c.label, c.kind, c.bytes, c.source);
                }
            }
            Ok(())
        }
        Commands::Publish {
            title,
            summary,
            cwd,
            jira,
            harness,
            terminal,
            files,
            git_diff,
            include_terminal,
            recipients,
            update,
            note,
            no_redact,
        } => {
            let cfg = resolve_config(&cli, &local)?;
            let dir = cwd
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let context = detect_repo_context(
                &dir,
                jira.as_deref(),
                harness.as_deref(),
                terminal.as_deref(),
            );
            let mut artifacts = Vec::new();
            for (idx, file) in files.iter().enumerate() {
                let bytes = fs::read(file)
                    .with_context(|| format!("read artifact file {}", file.display()))?;
                let name = file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("artifact.txt")
                    .to_string();
                let kind = ArtifactKind::from_extension(&name);
                artifacts.push(ArtifactInput {
                    name: name.clone(),
                    label: name,
                    kind,
                    primary: Some(idx == 0),
                    source_path: Some(file.to_string_lossy().to_string()),
                    content_base64: encode_base64(&bytes),
                });
            }
            if *git_diff {
                if let Some(diff) = capture_git_diff(&dir, false) {
                    artifacts.push(ArtifactInput {
                        name: "working-changes.diff".into(),
                        label: "Working Tree Diff".into(),
                        kind: ArtifactKind::Diff,
                        primary: Some(artifacts.is_empty()),
                        source_path: None,
                        content_base64: encode_base64(diff.as_bytes()),
                    });
                }
            }
            if *include_terminal {
                if let Some(term) = context.source_terminal.as_deref() {
                    artifacts.push(capture_terminal_snapshot(term)?);
                }
            }
            if artifacts.is_empty() {
                bail!("no artifacts selected; pass --file <path> or --git-diff");
            }

            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let mut detail: BundleDetailResponse = if let Some(existing) = update {
                let id = clean_bundle_id(existing);
                let req = PublishRevisionRequest {
                    author: cfg.handle.clone(),
                    title: Some(title.clone()),
                    summary: Some(summary.clone()),
                    note: note.clone(),
                    context: Some(context),
                    artifacts,
                    redact_secrets: !no_redact,
                };
                client
                    .post_json(&format!("/api/v1/bundles/{id}/revisions"), &req)
                    .await?
            } else {
                let req = PublishBundleRequest {
                    title: title.clone(),
                    summary: summary.clone(),
                    author: cfg.handle.clone(),
                    recipients: recipients.clone(),
                    context,
                    note: note.clone(),
                    artifacts,
                    redact_secrets: !no_redact,
                };
                client.post_json("/api/v1/bundles", &req).await?
            };
            local.materialize_bundle(&detail.bundle.id, detail.rev, &mut detail.artifacts)?;
            print_published(&detail, cli.json)
        }
        Commands::List { inbox, mine } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let path = if *mine {
                format!("/api/v1/bundles?author={}", herdr_share::client::url_encode(&cfg.handle))
            } else if *inbox {
                format!("/api/v1/bundles?for={}", herdr_share::client::url_encode(&cfg.handle))
            } else {
                "/api/v1/bundles".to_string()
            };
            #[derive(serde::Deserialize)]
            struct Resp {
                bundles: Vec<BundleSummary>,
            }
            let resp: Resp = client.get_json(&path).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp.bundles)?);
            } else if resp.bundles.is_empty() {
                println!("No bundles found on {}", cfg.server_url);
            } else {
                for b in &resp.bundles {
                    println!(
                        "{}  v{}  {:?}  {}  \"{}\"  ({} artifacts, {} open comments)",
                        b.id, b.latest_rev, b.status, b.author, b.title, b.artifact_count, b.unresolved_count
                    );
                }
            }
            Ok(())
        }
        Commands::Fetch { bundle_id, rev } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let id = clean_bundle_id(bundle_id);
            let path = match rev {
                Some(r) => format!("/api/v1/bundles/{id}?rev={r}"),
                None => format!("/api/v1/bundles/{id}"),
            };
            let mut detail: BundleDetailResponse = client.get_json(&path).await?;
            local.materialize_bundle(&detail.bundle.id, detail.rev, &mut detail.artifacts)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&detail)?);
            } else {
                println!(
                    "{} · v{} · {:?} — {}",
                    detail.bundle.id, detail.rev, detail.bundle.status, detail.bundle.title
                );
                println!("Author: {}  Web: {}", detail.bundle.author, detail.web_url);
                for a in &detail.artifacts {
                    println!(
                        "  - [{}] {} ({:?}) -> {}",
                        a.meta.id,
                        a.meta.label,
                        a.meta.kind,
                        a.local_path.as_deref().unwrap_or("(in-memory)")
                    );
                }
                println!("Comments: {} ({} unresolved)", detail.bundle.comments.len(), detail.bundle.unresolved_count());
            }
            Ok(())
        }
        Commands::Open { bundle_id, mod_name } => {
            let id = clean_bundle_id(bundle_id);
            let herdr_app = find_executable("herdr-app", &path_dirs())
                .context("`herdr-app` not found on PATH")?;
            let mname = mod_name.as_deref().unwrap_or("herdr-share");
            let payload = serde_json::json!({
                "name": format!("Review {id}"),
                "mod": mname,
                "props": {
                    "view": "review",
                    "bundleId": id
                }
            });
            let out = Command::new(herdr_app)
                .args(["do", "tab.new", &payload.to_string()])
                .output()
                .context("invoke herdr-app do tab.new")?;
            if !out.status.success() {
                bail!(
                    "herdr-app do tab.new failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            if cli.json {
                println!("{}", serde_json::json!({ "opened": true, "bundle_id": id, "mod": mname }));
            } else {
                println!("Opened {id} in Herdr ({mname} tab)");
            }
            Ok(())
        }
        Commands::Comment {
            bundle_id,
            body,
            artifact,
            section,
            line,
            quote,
            parent,
        } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let id = clean_bundle_id(bundle_id);
            let anchor_type = if section.is_some() {
                AnchorType::Section
            } else if line.is_some() {
                AnchorType::Line
            } else {
                AnchorType::General
            };
            let req = CreateCommentRequest {
                author: cfg.handle.clone(),
                body: body.clone(),
                rev: None,
                anchor: CommentAnchor {
                    anchor_type,
                    artifact_id: artifact.clone(),
                    section_id: section.clone(),
                    line: *line,
                    quote: quote.clone(),
                },
                parent_id: parent.clone(),
            };
            let comment: Comment = client
                .post_json(&format!("/api/v1/bundles/{id}/comments"), &req)
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&comment)?);
            } else {
                println!("Posted comment {} on {id}", comment.id);
            }
            Ok(())
        }
        Commands::Resolve {
            bundle_id,
            comment_id,
            reopen,
        } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let id = clean_bundle_id(bundle_id);
            let req = ResolveCommentRequest {
                author: cfg.handle.clone(),
                resolved: !reopen,
            };
            let comment: Comment = client
                .post_json(
                    &format!("/api/v1/bundles/{id}/comments/{comment_id}/resolve"),
                    &req,
                )
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&comment)?);
            } else {
                println!(
                    "Comment {} is now {}",
                    comment.id,
                    if comment.resolved { "resolved" } else { "open" }
                );
            }
            Ok(())
        }
        Commands::Review {
            bundle_id,
            decision,
            note,
        } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let id = clean_bundle_id(bundle_id);
            let state = match decision.trim().to_ascii_lowercase().as_str() {
                "approve" | "approved" => ReviewState::Approved,
                "changes" | "changes_requested" | "request_changes" => {
                    ReviewState::ChangesRequested
                }
                "comment" | "commented" => ReviewState::Commented,
                other => bail!("unknown review decision '{other}'; use approve, changes_requested, or commented"),
            };
            let req = SubmitReviewRequest {
                author: cfg.handle.clone(),
                state,
                note: note.clone(),
                rev: None,
            };
            let resp: serde_json::Value = client
                .post_json(&format!("/api/v1/bundles/{id}/review"), &req)
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("Review submitted on {id}: {decision}");
            }
            Ok(())
        }
        Commands::Ping {
            bundle_id,
            recipients,
            note,
        } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let id = clean_bundle_id(bundle_id);
            let req = PingRequest {
                from: cfg.handle.clone(),
                to: recipients.clone(),
                note: note.clone(),
            };
            let resp: serde_json::Value = client
                .post_json(&format!("/api/v1/bundles/{id}/ping"), &req)
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("Pinged colleagues for {id}");
            }
            Ok(())
        }
        Commands::Peers => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            #[derive(serde::Deserialize)]
            struct Resp {
                peers: Vec<PeerInfo>,
            }
            let resp: Resp = client.get_json("/api/v1/peers").await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp.peers)?);
            } else if resp.peers.is_empty() {
                println!("No peers currently online.");
            } else {
                for p in &resp.peers {
                    let focus = p
                        .focus
                        .as_ref()
                        .map(|f| format!("viewing {}", f.bundle_id))
                        .unwrap_or_else(|| "idle".into());
                    println!("● {} ({}) — {} [{}]", p.handle, p.machine, focus, p.observed_addr);
                }
            }
            Ok(())
        }
        Commands::Health => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let health: serde_json::Value = client.get_json("/api/v1/health").await?;
            let stun: StunResponse = client.get_json("/api/v1/stun").await?;
            let combined = serde_json::json!({
                "server": cfg.server_url,
                "handle": cfg.handle,
                "health": health,
                "network": stun,
            });
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&combined)?);
            } else {
                println!("Server OK: {} (observed addr: {}, peers online: {})", cfg.server_url, stun.observed_addr, stun.peers_online);
            }
            Ok(())
        }
        Commands::SendToAgent {
            bundle_id,
            terminal,
            all_comments,
            dry_run,
        } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let id = clean_bundle_id(bundle_id);
            let detail: BundleDetailResponse =
                client.get_json(&format!("/api/v1/bundles/{id}")).await?;
            let prompt = format_feedback_prompt(&detail, !all_comments);
            let target = terminal
                .clone()
                .or_else(|| detail.bundle.context.source_terminal.clone());
            if *dry_run {
                if cli.json {
                    println!("{}", serde_json::json!({ "terminal": target, "prompt": prompt }));
                } else {
                    println!("{prompt}");
                }
                return Ok(());
            }
            let Some(term) = target else {
                bail!("no target terminal specified (pass --terminal <t> or publish with --terminal)");
            };
            send_prompt_to_terminal(&term, &prompt)?;
            if cli.json {
                println!("{}", serde_json::json!({ "sent": true, "terminal": term, "bundle_id": id }));
            } else {
                println!("Sent review feedback from {id} to terminal {term}");
            }
            Ok(())
        }
        Commands::Export { bundle_id, format } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let id = clean_bundle_id(bundle_id);
            let detail: BundleDetailResponse =
                client.get_json(&format!("/api/v1/bundles/{id}")).await?;
            let text = export_bundle_text(&detail, format);
            if cli.json {
                println!("{}", serde_json::json!({ "format": format, "text": text }));
            } else {
                println!("{text}");
            }
            Ok(())
        }
        Commands::PreviewHtml {
            file,
            timeout_secs,
            no_open,
        } => {
            let url = serve_html_preview(file, *timeout_secs, !no_open).await?;
            if cli.json {
                println!("{}", serde_json::json!({ "url": url }));
            } else {
                println!("Served HTML preview at {url}");
            }
            Ok(())
        }
        Commands::RasterizeSvg {
            input,
            output,
            zoom,
        } => {
            let info = rasterize_svg_to_png(input, output, *zoom)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!("Rasterized {} -> {} ({}x{}, {})", input.display(), info.path, info.width, info.height, info.renderer);
            }
            Ok(())
        }
        Commands::RasterizeMermaid {
            input,
            output,
            title,
            zoom,
        } => {
            let src = fs::read_to_string(input)
                .with_context(|| format!("read mermaid input {}", input.display()))?;
            let svg = render_mermaid_to_svg(&src, title.as_deref().unwrap_or("Diagram"));
            let tmp_svg = output.with_extension("mmd-tmp.svg");
            fs::write(&tmp_svg, svg.as_bytes())
                .with_context(|| format!("write temporary svg {}", tmp_svg.display()))?;
            let res = rasterize_svg_to_png(&tmp_svg, output, *zoom);
            let _ = fs::remove_file(&tmp_svg);
            let info = res?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!("Rasterized mermaid {} -> {} ({}x{}, {})", input.display(), info.path, info.width, info.height, info.renderer);
            }
            Ok(())
        }
        Commands::Watch { room } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let machine = cfg.machine.as_deref().unwrap_or("herdr");
            let mut ws = client.connect_ws(&cfg.handle, machine).await?;
            if let Some(r) = room {
                ws_send(&mut ws, &WsMessage::RoomJoin { bundle_id: clean_bundle_id(r) }).await?;
            }
            while let Some(msg) = ws_recv(&mut ws).await? {
                println!("{}", serde_json::to_string(&msg)?);
            }
            Ok(())
        }
        Commands::Demo { recipients } => {
            let cfg = resolve_config(&cli, &local)?;
            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let mut detail = seed_demo_bundle(&client, &cfg, recipients).await?;
            local.materialize_bundle(&detail.bundle.id, detail.rev, &mut detail.artifacts)?;
            print_published(&detail, cli.json)
        }
        Commands::InstallMod {
            app_home,
            source,
            mod_name,
        } => {
            let target_app_home = app_home
                .clone()
                .or_else(|| std::env::var_os("HERDR_APP_HOME").map(PathBuf::from))
                .unwrap_or_else(|| home().unwrap_or_else(|_| PathBuf::from(".")).join(".config/herdr-app"));
            let mname = mod_name.as_deref().unwrap_or("herdr-share");
            let src_dir = source
                .clone()
                .unwrap_or_else(|| {
                    std::env::current_dir()
                        .unwrap_or_else(|_| PathBuf::from("."))
                        .join("mods/herdr-share")
                });
            if !src_dir.is_dir() {
                bail!("mod source directory not found: {}", src_dir.display());
            }
            let exe = std::env::current_exe().context("resolve current herdr-share executable")?;
            let dest_dir = target_app_home.join("mods").join(mname);
            fs::create_dir_all(&dest_dir)?;
            for entry in fs::read_dir(&src_dir)? {
                let entry = entry?;
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let fname = entry.file_name();
                let fname_str = fname.to_string_lossy();
                if fname_str == "gpui-kit.d.ts" || fname_str == "runtime.js" {
                    continue;
                }
                fs::copy(&path, dest_dir.join(&fname))?;
            }
            let runtime_js = format!(
                "export const BINARY = {};\nexport const DATA_DIR = {};\nexport const RELEASE = 'prototype';\nexport const MOD_NAME = {};\n",
                serde_json::to_string(&exe.to_string_lossy().to_string())?,
                serde_json::to_string(&root.to_string_lossy().to_string())?,
                serde_json::to_string(mname)?
            );
            write_atomic(
                &dest_dir.join("runtime.js"),
                runtime_js.as_bytes(),
                SymlinkMessage::WithPath,
            )?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "installed": true,
                        "mod_dir": dest_dir.to_string_lossy(),
                        "binary": exe.to_string_lossy(),
                        "mod_name": mname,
                    })
                );
            } else {
                println!("Installed Herdr mod to {}", dest_dir.display());
                println!("  Binary: {}", exe.display());
                println!("  Open Hub in Herdr: herdr-app do tab.new '{{\"name\":\"Herdr Share\",\"mod\":\"{mname}\",\"props\":{{\"view\":\"hub\"}}}}'");
            }
            Ok(())
        }
        Commands::InstallLayout {
            app_home,
            from,
            name,
            mod_name,
            no_switch,
        } => {
            let target_app_home = app_home
                .clone()
                .or_else(|| std::env::var_os("HERDR_APP_HOME").map(PathBuf::from))
                .unwrap_or_else(|| home().unwrap_or_else(|_| PathBuf::from(".")).join(".config/herdr-app"));
            let layouts_dir = target_app_home.join("layouts");
            let src_path = layouts_dir.join(format!("{from}.json"));
            if !src_path.is_file() {
                bail!("source layout not found: {}", src_path.display());
            }
            let raw = fs::read_to_string(&src_path)?;
            let mut doc: serde_json::Value = serde_json::from_str(&raw)?;
            let share_block = serde_json::json!({
                "id": "share-bar",
                "type": "block",
                "size": { "px": 92 },
                "min": 72,
                "max": 130,
                "resizable": false,
                "content": {
                    "mod": mod_name,
                    "props": { "view": "bar" }
                }
            });
            if !inject_share_bar(&mut doc, share_block) {
                bail!("could not locate `status` row in layout {}", src_path.display());
            }
            let dest_path = layouts_dir.join(format!("{name}.json"));
            let pretty = serde_json::to_vec_pretty(&doc)?;
            write_atomic(&dest_path, &pretty, SymlinkMessage::WithPath)?;

            let mut switched = false;
            if !*no_switch {
                if let Some(herdr_app) = find_executable("herdr-app", &path_dirs()) {
                    let out = Command::new(herdr_app)
                        .args(["do", "layout.switch", "--name", name])
                        .output();
                    if let Ok(res) = out {
                        switched = res.status.success();
                    }
                }
            }
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "installed": true,
                        "layout": name,
                        "path": dest_path.to_string_lossy(),
                        "switched": switched,
                    })
                );
            } else {
                println!("Wrote layout `{name}` to {}", dest_path.display());
                if switched {
                    println!("Switched active Herdr layout to `{name}`.");
                } else {
                    println!("Switch to it with: herdr-app do layout.switch --name {name}");
                }
            }
            Ok(())
        }
    }
}

fn inject_share_bar(node: &mut serde_json::Value, block: serde_json::Value) -> bool {
    if node.get("id").and_then(|v| v.as_str()) == Some("status") {
        if let Some(children) = node.get_mut("children").and_then(|v| v.as_array_mut()) {
            if let Some(existing) = children
                .iter_mut()
                .find(|c| c.get("id").and_then(|v| v.as_str()) == Some("share-bar"))
            {
                *existing = block;
            } else {
                children.push(block);
            }
            return true;
        }
    }
    if let Some(children) = node.get_mut("children").and_then(|v| v.as_array_mut()) {
        for child in children {
            if inject_share_bar(child, block.clone()) {
                return true;
            }
        }
    }
    false
}

async fn handle_draft(cli: &Cli, local: &LocalStore, action: &DraftAction) -> Result<()> {
    match action {
        DraftAction::Init {
            title,
            summary,
            cwd,
            jira,
            harness,
            terminal,
        } => {
            let dir = cwd
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let context = detect_repo_context(
                &dir,
                jira.as_deref(),
                harness.as_deref(),
                terminal.as_deref(),
            );
            let now = now_ms();
            let draft = DraftBundle {
                draft_id: random_id("dr", 6),
                title: title.trim().to_string(),
                summary: summary.trim().to_string(),
                created_at_ms: now,
                updated_at_ms: now,
                context,
                artifacts: Vec::new(),
            };
            local.save_draft(&draft)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&draft)?);
            } else {
                println!("Initialized draft {} — \"{}\"", draft.draft_id, draft.title);
            }
            Ok(())
        }
        DraftAction::Add {
            draft_id,
            kind,
            label,
            name,
            file,
            stdin,
            git_diff,
            git_staged,
            cwd,
            primary,
        } => {
            let mut draft = local.load_draft(draft_id)?;
            let dir = cwd
                .clone()
                .or_else(|| draft.context.repo_root.as_deref().map(PathBuf::from))
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

            let (bytes, inferred_name, source_path, inferred_kind) = if *git_diff || *git_staged {
                let diff = capture_git_diff(&dir, *git_staged)
                    .context("no git diff changes found to capture")?;
                (
                    diff.into_bytes(),
                    if *git_staged { "staged.diff".into() } else { "working.diff".into() },
                    None,
                    ArtifactKind::Diff,
                )
            } else if *stdin {
                let mut buf = Vec::new();
                std::io::stdin().read_to_end(&mut buf)?;
                let k = kind
                    .as_deref()
                    .and_then(ArtifactKind::from_str_opt)
                    .unwrap_or(ArtifactKind::Markdown);
                let n = name
                    .clone()
                    .unwrap_or_else(|| format!("artifact-{}.{}", draft.artifacts.len() + 1, k.default_extension()));
                (buf, n, None, k)
            } else if let Some(path) = file {
                let buf = fs::read(path)
                    .with_context(|| format!("read artifact file {}", path.display()))?;
                let fname = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("artifact.txt")
                    .to_string();
                let k = kind
                    .as_deref()
                    .and_then(ArtifactKind::from_str_opt)
                    .unwrap_or_else(|| ArtifactKind::from_extension(&fname));
                (buf, fname, Some(path.to_string_lossy().to_string()), k)
            } else {
                bail!("provide one of --file <path>, --stdin, --git-diff, or --git-staged");
            };

            let final_kind = kind
                .as_deref()
                .and_then(ArtifactKind::from_str_opt)
                .unwrap_or(inferred_kind);
            let final_name = safe_filename(name.as_deref().unwrap_or(&inferred_name), "artifact.txt");
            let final_label = label.clone().unwrap_or_else(|| final_name.clone());
            let blob_file = local.add_draft_blob(draft_id, &final_name, &bytes)?;

            let art = DraftArtifact {
                id: format!("d{}", draft.artifacts.len() + 1),
                name: final_name,
                label: final_label,
                kind: final_kind,
                primary: *primary || draft.artifacts.is_empty(),
                source_path,
                blob_file,
                bytes: bytes.len(),
            };
            draft.artifacts.push(art.clone());
            draft.updated_at_ms = now_ms();
            local.save_draft(&draft)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&art)?);
            } else {
                println!(
                    "Added {} ({:?}, {} bytes) to draft {}",
                    art.label, art.kind, art.bytes, draft_id
                );
            }
            Ok(())
        }
        DraftAction::Show { draft_id } => {
            let draft = local.load_draft(draft_id)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&draft)?);
            } else {
                println!("Draft {} — \"{}\"", draft.draft_id, draft.title);
                for a in &draft.artifacts {
                    println!("  - {} ({:?}, {} bytes)", a.label, a.kind, a.bytes);
                }
            }
            Ok(())
        }
        DraftAction::List => {
            let drafts = local.list_drafts()?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&drafts)?);
            } else if drafts.is_empty() {
                println!("No local drafts.");
            } else {
                for d in &drafts {
                    println!("{}  \"{}\" ({} artifacts)", d.draft_id, d.title, d.artifacts.len());
                }
            }
            Ok(())
        }
        DraftAction::Publish {
            draft_id,
            recipients,
            update,
            note,
            no_redact,
            keep_draft,
        } => {
            let cfg = resolve_config(cli, local)?;
            let draft = local.load_draft(draft_id)?;
            if draft.artifacts.is_empty() {
                bail!("draft {draft_id} has no artifacts; add at least one with `herdr-share draft add`");
            }
            let mut inputs = Vec::with_capacity(draft.artifacts.len());
            for a in &draft.artifacts {
                let bytes = local.read_draft_blob(draft_id, a)?;
                inputs.push(ArtifactInput {
                    name: a.name.clone(),
                    label: a.label.clone(),
                    kind: a.kind.clone(),
                    primary: Some(a.primary),
                    source_path: a.source_path.clone(),
                    content_base64: encode_base64(&bytes),
                });
            }

            let client = ShareClient::new(&cfg.server_url, cfg.token.clone());
            let mut detail: BundleDetailResponse = if let Some(existing) = update {
                let id = clean_bundle_id(existing);
                let req = PublishRevisionRequest {
                    author: cfg.handle.clone(),
                    title: Some(draft.title.clone()),
                    summary: Some(draft.summary.clone()),
                    note: note.clone(),
                    context: Some(draft.context.clone()),
                    artifacts: inputs,
                    redact_secrets: !no_redact,
                };
                client
                    .post_json(&format!("/api/v1/bundles/{id}/revisions"), &req)
                    .await?
            } else {
                let req = PublishBundleRequest {
                    title: draft.title.clone(),
                    summary: draft.summary.clone(),
                    author: cfg.handle.clone(),
                    recipients: recipients.clone(),
                    context: draft.context.clone(),
                    note: note.clone(),
                    artifacts: inputs,
                    redact_secrets: !no_redact,
                };
                client.post_json("/api/v1/bundles", &req).await?
            };
            local.materialize_bundle(&detail.bundle.id, detail.rev, &mut detail.artifacts)?;
            if !keep_draft {
                let _ = local.delete_draft(draft_id);
            }
            print_published(&detail, cli.json)
        }
    }
}

fn print_published(detail: &BundleDetailResponse, as_json: bool) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(detail)?);
    } else {
        println!("Published {} (v{}) — {}", detail.bundle.id, detail.rev, detail.bundle.title);
        println!("  Herdr URI:  {}", detail.share_uri);
        println!("  Open CLI:   herdr-share open {}", detail.bundle.id);
        println!("  Web URL:    {}", detail.web_url);
        println!("  Artifacts:  {}", detail.artifacts.len());
        if detail.bundle.redacted_secrets > 0 {
            println!("  Security:   {} secret(s) automatically redacted", detail.bundle.redacted_secrets);
        }
    }
    Ok(())
}

async fn seed_demo_bundle(
    client: &ShareClient,
    cfg: &ClientConfig,
    recipients: &[String],
) -> Result<BundleDetailResponse> {
    let plan_md = r#"# RFC: Zero-Downtime Session Store Migration to Redis

## Executive Summary
Sticky in-memory sessions in `crates/gateway/src/session.rs:14-62` prevent rolling restarts and force active WebSocket peers to reconnect whenever a gateway node drains.

> **Decision Goal:** Move session state out of process memory into Redis Cluster behind a dual-write adapter with **zero dropped connections**, **< 4 ms p99 lookup latency**, and an instant circuit-breaker rollback path.

- **Scope:** Gateway session read/write path, TTL refresh, and graceful shutdown hooks.
- **Out of Scope:** ~~Rewriting OAuth token minting~~ (tracked separately in `PLAT-480`), cross-region active-active replication.
- **Target Window:** 48-hour dark-read soak in staging, followed by progressive 10% → 50% → 100% production rollout.

## Architecture & Data Flow
1. Introduce a dual-write adapter implementing `SessionStore` in `crates/gateway/src/store.rs:24-88`.
2. During Phase 1 (**Dual-Write / Memory Primary**):
   - Every `put()` and `delete()` writes to local memory *and* asynchronously replicates to Redis.
   - Tombstones are written on explicit logout so a Redis miss never resurrects a revoked session.
3. During Phase 2 (**Redis Primary / Circuit-Breaker Fallback**):
   - Reads hit Redis first with a strict `15 ms` timeout.
   - Only *transport/timeout errors* fall back to local memory — `Ok(None)` is treated as an authoritative miss.
   - If the 60-second error ratio exceeds `0.5%`, the circuit breaker opens and routes reads back to memory automatically.

### Rust Adapter Interface
```rust
#[derive(Debug, Clone)]
pub enum LookupOutcome {
    Hit(Session),
    Miss,          // Authoritative: never fall back to stale memory!
    Revoked,       // Explicit tombstone written on logout
}

#[async_trait::async_trait]
pub trait SessionStore: Send + Sync {
    async fn get(&self, id: &str) -> Result<LookupOutcome, StoreError>;
    async fn put(&self, session: &Session, ttl: Duration) -> Result<(), StoreError>;
    async fn revoke(&self, id: &str) -> Result<(), StoreError>;
}
```

## Wire Format & Key Schema
Session records are stored under `sess:v2:{tenant}:{session_id}` as compact JSON (with optional zstd compression when payload size exceeds `16 KiB`).

```json
{
  "schema": 2,
  "session_id": "s_01J9K7M2P8Q4",
  "principal": "alice@corp.internal",
  "roles": ["engineer", "deployer"],
  "issued_at_ms": 1764096000000,
  "expires_at_ms": 1764182400000,
  "revoked": false
}
```

> *Note:* Keeping the schema version in the key prefix (`sess:v2:`) lets us roll back cleanly without flushing existing Redis keys.

## Performance Benchmarks
Measured with `k6` at **12,000 req/s** across 3 gateway replicas (`c7i.xlarge`) and a 3-shard Redis 7.2 cluster:

| Backend Mode | p50 Latency | p95 Latency | p99 Latency | Gateway CPU | Failover Impact |
| :--- | ---: | ---: | ---: | ---: | :--- |
| In-Memory (Baseline) | 0.18 ms | 0.34 ms | 0.49 ms | 22% | Drops 100% of node peers |
| Redis Same-AZ (Dual-Write) | 0.92 ms | 1.54 ms | 2.10 ms | 25% | **0 dropped peers** |
| Redis Cross-AZ (Worst Case) | 1.75 ms | 2.88 ms | 3.64 ms | 26% | **0 dropped peers** |
| Redis + Zstd (>16 KiB) | 1.05 ms | 1.79 ms | 2.38 ms | 27% | 64% lower Redis RAM |

## Migration & Rollout Plan
Execute the rollout via environment flags in `deploy/gateway/values.yaml:42-68`:

```bash
# Phase 1: Enable dual-write + shadow read comparison metrics
kubectl set env deploy/gateway SESSION_REDIS_DUAL_WRITE=1 SESSION_SHADOW_DIFF=1

# Phase 2: Switch reads to Redis primary (after 48h with 0 shadow mismatches)
kubectl set env deploy/gateway SESSION_REDIS_PRIMARY=1

# Emergency rollback (< 5s, zero restart required via live config reload)
kubectl set env deploy/gateway SESSION_REDIS_PRIMARY=0
```

### Readiness Checklist
- [x] Implement `LookupOutcome::Miss` vs `StoreError` distinction in `crates/gateway/src/store.rs:28`
- [x] Add Prometheus histograms `gateway_session_lookup_ms` and `gateway_session_shadow_mismatch_total`
- [x] Verify circuit-breaker recovery in chaos test (Redis primary kill + election)
- [ ] Confirm 48h staging soak shows `shadow_mismatch_total == 0`
- [ ] Review memory ceiling alert threshold with SRE (`maxmemory-policy volatile-lru`)

## Security & Failure Modes
1. **Revocation Resurrection Bug (Mitigated):** Earlier draft treated `Ok(None)` identically to an I/O error and fell back to memory. Fixed by returning `LookupOutcome::Miss` and writing a 5-minute tombstone on `revoke()`.
2. **TLS & Auth:** All Redis connections require **TLS 1.3** + ACL user `gateway-rw` restricted to `sess:v2:*` key patterns only.
3. **PII Minimization:** No access tokens or raw JWTs are stored in Redis — only session metadata and opaque principal IDs.

---

## Alternatives Considered
- **PostgreSQL `UNLOGGED` sessions table:** Rejected — adds connection pool pressure on primary DB during traffic spikes and lacks native sub-millisecond TTL eviction.
- **Stateless signed JWTs only:** Rejected — immediate session revocation on compromised laptops requires a server-side revocation check anyway.
- **Sticky Envoy consistent hashing:** Rejected — still drops sessions during autoscaling events and node replacements.

## Open Questions for Review
- Should we compress payloads above **16 KiB** with zstd in v1, or defer compression until we observe real average payload sizes in staging?
- Is a **5-minute** revocation tombstone long enough relative to our worst-case clock skew across gateway nodes?
- Do we want a dedicated Grafana dashboard linked directly from the Jira ticket (`PLAT-412`)?
"#;

    let arch_mmd = r#"flowchart LR
  Herdr[Herdr Clients] -->|HTTPS/WS| Gateway[API Gateway]
  Gateway -->|Dual Write| Local[In-Memory Fallback]
  Gateway -->|Primary Read| Redis[(Redis Cluster)]
  Gateway -->|Metrics| Prom[Prometheus Alerts]
"#;

    let diff_text = r#"diff --git a/crates/gateway/src/store.rs b/crates/gateway/src/store.rs
index 4a91f01..9c21d8a 100644
--- a/crates/gateway/src/store.rs
+++ b/crates/gateway/src/store.rs
@@ -24,9 +24,20 @@ pub struct SessionAdapter {
-    pub memory: MemoryStore,
+    pub memory: MemoryStore,
+    pub redis: Option<RedisStore>,
+    pub read_redis_primary: bool,
 }
 
 impl SessionAdapter {
-    pub async fn get(&self, id: &str) -> Option<Session> {
-        self.memory.get(id)
+    pub async fn get(&self, id: &str) -> LookupOutcome {
+        if self.read_redis_primary {
+            if let Some(redis) = &self.redis {
+                match redis.get(id).await {
+                    Ok(outcome) => return outcome, // Miss is authoritative!
+                    Err(err) => metrics::record_redis_fallback(&err),
+                }
+            }
+        }
+        self.memory.get(id).map(LookupOutcome::Hit).unwrap_or(LookupOutcome::Miss)
     }
 }
"#;

    let config_json = r#"{
  "session_store": {
    "redis_url": "rediss://redis-sessions.internal:6380",
    "key_prefix": "sess:v2:",
    "read_timeout_ms": 15,
    "ttl_seconds": 86400,
    "revocation_tombstone_seconds": 300,
    "circuit_breaker": {
      "window_seconds": 60,
      "error_rate_threshold": 0.005,
      "cooldown_seconds": 30
    }
  }
}"#;

    let html_demo = r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Latency Benchmark Preview</title>
<style>body{font-family:system-ui;background:#13151a;color:#e6e9ef;padding:32px}
.bar{height:24px;border-radius:6px;margin:8px 0;background:#7aa2f7;display:flex;align-items:center;padding-left:10px;font-size:13px;color:#111;font-weight:600}
</style></head><body>
<h2>Soak Benchmark — p99 Session Lookup Latency</h2>
<div class="bar" style="width:28%">In-Memory (0.49 ms)</div>
<div class="bar" style="width:52%;background:#73d29b">Redis Same-AZ (2.10 ms)</div>
<div class="bar" style="width:82%;background:#e5be57">Redis Cross-AZ (3.64 ms)</div>
</body></html>"#;

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut ctx = detect_repo_context(&cwd, Some("PLAT-412"), Some("omp"), None);
    if ctx.branch.is_none() {
        ctx.branch = Some("feat/PLAT-412-redis-sessions".into());
    }

    let req = PublishBundleRequest {
        title: "PLAT-412: Zero-Downtime Session Store Migration to Redis".into(),
        summary: "Full RFC with benchmarks, wire schema, rollout checklist, architecture diagram, and circuit-breaker diff.".into(),
        author: cfg.handle.clone(),
        recipients: recipients.to_vec(),
        context: ctx,
        note: Some("Full RFC + Mermaid diagram + LookupOutcome diff + config + HTML benchmark".into()),
        artifacts: vec![
            ArtifactInput {
                name: "plan.md".into(),
                label: "Implementation RFC".into(),
                kind: ArtifactKind::Markdown,
                primary: Some(true),
                source_path: None,
                content_base64: encode_base64(plan_md.as_bytes()),
            },
            ArtifactInput {
                name: "architecture.mmd".into(),
                label: "Session Dual-Write Flow".into(),
                kind: ArtifactKind::Mermaid,
                primary: Some(false),
                source_path: None,
                content_base64: encode_base64(arch_mmd.as_bytes()),
            },
            ArtifactInput {
                name: "session-adapter.diff".into(),
                label: "Proposed Store Diff".into(),
                kind: ArtifactKind::Diff,
                primary: Some(false),
                source_path: None,
                content_base64: encode_base64(diff_text.as_bytes()),
            },
            ArtifactInput {
                name: "session-config.json".into(),
                label: "Circuit Breaker Config".into(),
                kind: ArtifactKind::Json,
                primary: Some(false),
                source_path: None,
                content_base64: encode_base64(config_json.as_bytes()),
            },
            ArtifactInput {
                name: "latency-benchmark.html".into(),
                label: "Latency Benchmark (HTML)".into(),
                kind: ArtifactKind::Html,
                primary: Some(false),
                source_path: None,
                content_base64: encode_base64(html_demo.as_bytes()),
            },
        ],
        redact_secrets: true,
    };

    let detail: BundleDetailResponse = client.post_json("/api/v1/bundles", &req).await?;
    let plan_art_id = detail
        .artifacts
        .iter()
        .find(|a| a.meta.name == "plan.md")
        .map(|a| a.meta.id.clone());
    let diff_art_id = detail
        .artifacts
        .iter()
        .find(|a| a.meta.name == "session-adapter.diff")
        .map(|a| a.meta.id.clone());
    let json_art_id = detail
        .artifacts
        .iter()
        .find(|a| a.meta.name == "session-config.json")
        .map(|a| a.meta.id.clone());

    // Seed a realistic cross-artifact review (Markdown thread + Diff line + JSON line)
    let root_comment: Comment = client
        .post_json(
            &format!("/api/v1/bundles/{}/comments", detail.bundle.id),
            &CreateCommentRequest {
                author: "@alex".into(),
                body: "Nice fix separating LookupOutcome::Miss from StoreError! On compression: skip zstd in v1 unless staging p95 payload size actually exceeds 16 KiB.".into(),
                rev: Some(1),
                anchor: CommentAnchor {
                    anchor_type: AnchorType::Section,
                    artifact_id: plan_art_id.clone(),
                    section_id: Some("open-questions-for-review".into()),
                    line: None,
                    quote: Some("Should we compress payloads above 16 KiB with zstd in v1?".into()),
                },
                parent_id: None,
            },
        )
        .await?;

    let _: Comment = client
        .post_json(
            &format!("/api/v1/bundles/{}/comments", detail.bundle.id),
            &CreateCommentRequest {
                author: "@sam".into(),
                body: "Agreed — let's log a payload-size histogram during the 48h soak first and only turn on zstd if needed.".into(),
                rev: Some(1),
                anchor: CommentAnchor {
                    anchor_type: AnchorType::Section,
                    artifact_id: plan_art_id,
                    section_id: Some("open-questions-for-review".into()),
                    line: None,
                    quote: None,
                },
                parent_id: Some(root_comment.id),
            },
        )
        .await?;

    if let Some(diff_id) = diff_art_id {
        let _: Comment = client
            .post_json(
                &format!("/api/v1/bundles/{}/comments", detail.bundle.id),
                &CreateCommentRequest {
                    author: "@alex".into(),
                    body: "Great call returning LookupOutcome::Miss directly here instead of falling through to stale memory.".into(),
                    rev: Some(1),
                    anchor: CommentAnchor {
                        anchor_type: AnchorType::Line,
                        artifact_id: Some(diff_id),
                        section_id: None,
                        line: Some(34),
                        quote: Some("+                    Ok(outcome) => return outcome, // Miss is authoritative!".into()),
                    },
                    parent_id: None,
                },
            )
            .await?;
    }

    if let Some(json_id) = json_art_id {
        let _: Comment = client
            .post_json(
                &format!("/api/v1/bundles/{}/comments", detail.bundle.id),
                &CreateCommentRequest {
                    author: "@sam".into(),
                    body: "Should `read_timeout_ms` be 20 ms for cross-AZ failover headroom during the initial 10% canary?".into(),
                    rev: Some(1),
                    anchor: CommentAnchor {
                        anchor_type: AnchorType::Line,
                        artifact_id: Some(json_id),
                        section_id: None,
                        line: Some(5),
                        quote: Some("\"read_timeout_ms\": 15,".into()),
                    },
                    parent_id: None,
                },
            )
            .await?;
    }

    client
        .get_json(&format!("/api/v1/bundles/{}", detail.bundle.id))
        .await
}
