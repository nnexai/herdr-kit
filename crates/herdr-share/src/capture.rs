use crate::model::{
    ArtifactInput, ArtifactKind, BundleDetailResponse, RepoContext, encode_base64,
    extract_jira_key, gitlab_base_from_remote, render_mermaid_fallback_svg,
};
use anyhow::{Context, Result, bail};
use kit_core::paths::{agy_data_dir, find_executable, home, path_dirs};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredArtifact {
    pub name: String,
    pub label: String,
    pub kind: ArtifactKind,
    pub source: String, // "repo" | "git_diff" | "agy" | "claude" | "terminal"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub bytes: usize,
    pub modified_ms: u64,
    pub selected_by_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureReport {
    pub cwd: String,
    pub context: RepoContext,
    pub suggested_title: String,
    pub candidates: Vec<DiscoveredArtifact>,
}

fn run_git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn run_git_raw(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    if s.trim().is_empty() { None } else { Some(s) }
}

/// Inspect git repository metadata and infer Jira/GitLab context.
pub fn detect_repo_context(
    cwd: &Path,
    jira_override: Option<&str>,
    harness_override: Option<&str>,
    terminal_override: Option<&str>,
) -> RepoContext {
    let repo_root = run_git(cwd, &["rev-parse", "--show-toplevel"]);
    let repo_name = repo_root
        .as_deref()
        .and_then(|r| Path::new(r).file_name())
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
        .or_else(|| cwd.file_name().and_then(|n| n.to_str()).map(|s| s.to_string()));
    let branch = run_git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let base_sha = run_git(cwd, &["rev-parse", "--short=12", "HEAD"]);
    let remote_url = run_git(cwd, &["remote", "get-url", "origin"]);
    let gitlab_base_url = remote_url.as_deref().and_then(gitlab_base_from_remote);
    let jira_key = jira_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| branch.as_deref().and_then(extract_jira_key));

    let source_terminal = terminal_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HERDR_TERMINAL").ok().filter(|s| !s.is_empty()));

    RepoContext {
        repo_name,
        repo_root,
        remote_url,
        gitlab_base_url,
        branch,
        base_sha,
        jira_key,
        harness: harness_override.map(|s| s.to_string()),
        source_terminal,
    }
}

/// Capture uncommitted git diff (working tree or staged).
pub fn capture_git_diff(cwd: &Path, staged: bool) -> Option<String> {
    if staged {
        run_git_raw(cwd, &["diff", "--cached"])
    } else {
        let unstaged = run_git_raw(cwd, &["diff"]);
        let staged_diff = run_git_raw(cwd, &["diff", "--cached"]);
        match (staged_diff, unstaged) {
            (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

fn mtime_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Discover candidate plan/analysis/diff/diagram artifacts across the current repo and common harnesses.
pub fn discover_artifacts(
    cwd: &Path,
    terminal: Option<&str>,
    harness: Option<&str>,
) -> CaptureReport {
    let context = detect_repo_context(cwd, None, harness, terminal);
    let mut candidates = Vec::new();
    let repo_dir = context
        .repo_root
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.to_path_buf());

    // 1. Live git diff
    if let Some(diff) = capture_git_diff(&repo_dir, false) {
        candidates.push(DiscoveredArtifact {
            name: "working-changes.diff".into(),
            label: "Working Tree Diff".into(),
            kind: ArtifactKind::Diff,
            source: "git_diff".into(),
            path: None,
            bytes: diff.len(),
            modified_ms: crate::model::now_ms(),
            selected_by_default: diff.len() <= 250_000,
        });
    }

    // 2. Modified/untracked markdown, diagrams, images in repo
    if let Some(status) = run_git_raw(&repo_dir, &["status", "--porcelain"]) {
        for line in status.lines().take(40) {
            if line.len() < 4 {
                continue;
            }
            let rel = line[3..].trim().trim_matches('"');
            let full = repo_dir.join(rel);
            if !full.is_file() {
                continue;
            }
            let kind = ArtifactKind::from_extension(rel);
            if matches!(
                kind,
                ArtifactKind::Markdown
                    | ArtifactKind::Mermaid
                    | ArtifactKind::Svg
                    | ArtifactKind::Image
                    | ArtifactKind::Html
            ) {
                let bytes = fs::metadata(&full).map(|m| m.len() as usize).unwrap_or(0);
                if bytes > 0 && bytes <= 8 * 1024 * 1024 {
                    candidates.push(DiscoveredArtifact {
                        name: Path::new(rel)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("artifact")
                            .to_string(),
                        label: rel.to_string(),
                        kind: kind.clone(),
                        source: "repo".into(),
                        path: Some(full.to_string_lossy().to_string()),
                        bytes,
                        modified_ms: mtime_ms(&full),
                        selected_by_default: matches!(
                            kind,
                            ArtifactKind::Markdown | ArtifactKind::Mermaid | ArtifactKind::Svg
                        ),
                    });
                }
            }
        }
    }

    // 3. Common plan files at repo root
    for name in ["PLAN.md", "ANALYSIS.md", "DESIGN.md", "RFC.md"] {
        let p = repo_dir.join(name);
        if p.is_file() {
            let p_str = p.to_string_lossy().to_string();
            if !candidates.iter().any(|c| c.path.as_deref() == Some(&p_str)) {
                let bytes = fs::metadata(&p).map(|m| m.len() as usize).unwrap_or(0);
                if bytes > 0 {
                    candidates.push(DiscoveredArtifact {
                        name: name.to_string(),
                        label: name.to_string(),
                        kind: ArtifactKind::Markdown,
                        source: "repo".into(),
                        path: Some(p_str),
                        bytes,
                        modified_ms: mtime_ms(&p),
                        selected_by_default: true,
                    });
                }
            }
        }
    }

    // 4. Recent Antigravity brain artifacts (last 24h)
    let cutoff = crate::model::now_ms().saturating_sub(24 * 3600 * 1000);
    if let Ok(agy_dir) = agy_data_dir() {
        let brain = agy_dir.join("brain");
        if let Ok(entries) = fs::read_dir(&brain) {
            let mut recent_md: Vec<(u64, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let conv_dir = entry.path();
                if !conv_dir.is_dir() {
                    continue;
                }
                if let Ok(files) = fs::read_dir(&conv_dir) {
                    for f in files.flatten() {
                        let p = f.path();
                        if p.is_file()
                            && p.extension().and_then(|e| e.to_str()) == Some("md")
                        {
                            let mt = mtime_ms(&p);
                            if mt >= cutoff {
                                recent_md.push((mt, p));
                            }
                        }
                    }
                }
            }
            recent_md.sort_by(|a, b| b.0.cmp(&a.0));
            for (mt, p) in recent_md.into_iter().take(4) {
                let fname = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("plan.md")
                    .to_string();
                let bytes = fs::metadata(&p).map(|m| m.len() as usize).unwrap_or(0);
                if bytes > 0 {
                    candidates.push(DiscoveredArtifact {
                        name: fname.clone(),
                        label: format!("Agy: {fname}"),
                        kind: ArtifactKind::Markdown,
                        source: "agy".into(),
                        path: Some(p.to_string_lossy().to_string()),
                        bytes,
                        modified_ms: mt,
                        selected_by_default: false,
                    });
                }
            }
        }
    }

    // 5. Recent Claude Code plans (~/.claude/plans/*.md)
    if let Ok(h) = home() {
        let claude_plans = h.join(".claude/plans");
        if let Ok(files) = fs::read_dir(&claude_plans) {
            let mut recent: Vec<(u64, PathBuf)> = files
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
                .map(|p| (mtime_ms(&p), p))
                .filter(|(mt, _)| *mt >= cutoff)
                .collect();
            recent.sort_by(|a, b| b.0.cmp(&a.0));
            for (mt, p) in recent.into_iter().take(3) {
                let fname = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("claude-plan.md")
                    .to_string();
                let bytes = fs::metadata(&p).map(|m| m.len() as usize).unwrap_or(0);
                if bytes > 0 {
                    candidates.push(DiscoveredArtifact {
                        name: fname.clone(),
                        label: format!("Claude: {fname}"),
                        kind: ArtifactKind::Markdown,
                        source: "claude".into(),
                        path: Some(p.to_string_lossy().to_string()),
                        bytes,
                        modified_ms: mt,
                        selected_by_default: false,
                    });
                }
            }
        }
    }

    // Sort newest first, keeping git_diff and repo plans near top
    candidates.sort_by(|a, b| {
        b.selected_by_default
            .cmp(&a.selected_by_default)
            .then_with(|| b.modified_ms.cmp(&a.modified_ms))
    });

    let suggested_title = match (&context.jira_key, &context.branch, &context.repo_name) {
        (Some(jira), Some(branch), _) => format!("{jira}: {branch}"),
        (None, Some(branch), Some(repo)) if branch != "main" && branch != "master" => {
            format!("{repo} — {branch}")
        }
        (_, _, Some(repo)) => format!("{repo} implementation plan"),
        _ => "Implementation Plan".to_string(),
    };

    CaptureReport {
        cwd: cwd.to_string_lossy().to_string(),
        context,
        suggested_title,
        candidates,
    }
}

fn tool_search_dirs() -> Vec<PathBuf> {
    let mut dirs = path_dirs();
    let mut extras: Vec<PathBuf> = vec![
        PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
    ];
    if let Ok(h) = home() {
        extras.push(h.join(".local/bin"));
        extras.push(h.join(".nix-profile/bin"));
        extras.push(h.join(".cargo/bin"));
    }
    for d in extras {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

/// Try to render Mermaid to SVG using `mmdc` if installed; otherwise generate our clean native SVG diagram.
pub fn render_mermaid_to_svg(mermaid_src: &str, title: &str) -> String {
    if let Some(mmdc) = find_executable("mmdc", &tool_search_dirs()) {
        if let Ok(tmp) = tempfile::tempdir() {
            let in_path = tmp.path().join("diagram.mmd");
            let out_path = tmp.path().join("diagram.svg");
            if fs::write(&in_path, mermaid_src).is_ok() {
                let status = Command::new(mmdc)
                    .args([
                        "-i",
                        in_path.to_str().unwrap_or_default(),
                        "-o",
                        out_path.to_str().unwrap_or_default(),
                        "-t",
                        "dark",
                        "-b",
                        "#181a1f",
                    ])
                    .output();
                if let Ok(output) = status {
                    if output.status.success() {
                        if let Ok(svg) = fs::read_to_string(&out_path) {
                            if svg.contains("<svg") {
                                return svg;
                            }
                        }
                    }
                }
            }
        }
    }
    render_mermaid_fallback_svg(mermaid_src, title)
}

/// Read terminal output via `hc read <terminal>` as an optional transcript artifact.
pub fn capture_terminal_snapshot(terminal: &str) -> Result<ArtifactInput> {
    let hc = find_executable("hc", &path_dirs())
        .context("`hc` (herdr-core) not found on PATH")?;
    let out = Command::new(hc)
        .args(["read", terminal])
        .output()
        .context("run `hc read`")?;
    if !out.status.success() {
        bail!(
            "`hc read {terminal}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // Keep last ~400 lines to keep transcript crisp
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(400);
    let body = format!(
        "# Terminal Transcript (`{terminal}`)\n\n```text\n{}\n```\n",
        lines[start..].join("\n")
    );
    Ok(ArtifactInput {
        name: format!("terminal-{terminal}.md"),
        label: format!("Terminal Snapshot ({terminal})"),
        kind: ArtifactKind::Markdown,
        primary: Some(false),
        source_path: None,
        content_base64: encode_base64(body.as_bytes()),
    })
}

/// Format unresolved comments on a bundle into a clean agent prompt and send it via `hc send`.
pub fn format_feedback_prompt(detail: &BundleDetailResponse, unresolved_only: bool) -> String {
    let comments: Vec<_> = detail
        .bundle
        .comments
        .iter()
        .filter(|c| !unresolved_only || !c.resolved)
        .collect();
    let mut out = format!(
        "Colleague review feedback on shared plan \"{}\" ({}, rev v{}):\n\n",
        detail.bundle.title, detail.bundle.id, detail.rev
    );
    if comments.is_empty() {
        out.push_str("No unresolved comments found.\n");
        return out;
    }
    for (idx, c) in comments.iter().enumerate() {
        let art_name = c
            .anchor
            .artifact_id
            .as_deref()
            .and_then(|aid| detail.artifacts.iter().find(|a| a.meta.id == aid))
            .map(|a| a.meta.label.as_str())
            .unwrap_or("General");
        let loc = match (&c.anchor.section_id, c.anchor.line) {
            (Some(sec), Some(line)) => format!("{art_name} § {sec} (L{line})"),
            (Some(sec), None) => format!("{art_name} § {sec}"),
            (None, Some(line)) => format!("{art_name} (L{line})"),
            (None, None) => art_name.to_string(),
        };
        out.push_str(&format!("{}. {} on [{}]:\n", idx + 1, c.author, loc));
        if let Some(q) = &c.anchor.quote {
            if !q.trim().is_empty() {
                out.push_str(&format!("   > {}\n", q.trim()));
            }
        }
        out.push_str(&format!("   {}\n\n", c.body.trim()));
    }
    out.push_str(&format!(
        "Please address these review items, update the plan/artifacts, and let me know when ready to publish rev v{} via `herdr-share draft publish <draft_id> --update {}`.",
        detail.bundle.latest_rev + 1,
        detail.bundle.id
    ));
    out
}

pub fn send_prompt_to_terminal(terminal: &str, prompt: &str) -> Result<()> {
    let hc = find_executable("hc", &path_dirs())
        .context("`hc` (herdr-core) not found on PATH")?;
    let out = Command::new(hc)
        .args(["send", terminal, prompt])
        .output()
        .context("run `hc send`")?;
    if !out.status.success() {
        bail!(
            "`hc send {terminal}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Format a bundle summary for Jira, GitLab, Confluence, or generic Markdown.
pub fn export_bundle_text(detail: &BundleDetailResponse, format: &str) -> String {
    let b = &detail.bundle;
    let approved: Vec<&str> = b
        .reviews
        .values()
        .filter(|r| matches!(r.state, crate::model::ReviewState::Approved))
        .map(|r| r.author.as_str())
        .collect();
    let changes: Vec<&str> = b
        .reviews
        .values()
        .filter(|r| matches!(r.state, crate::model::ReviewState::ChangesRequested))
        .map(|r| r.author.as_str())
        .collect();

    match format.to_ascii_lowercase().as_str() {
        "jira" => {
            let mut s = format!("h2. {} (v{})\n", b.title, detail.rev);
            if !b.summary.is_empty() {
                s.push_str(&format!("{}\n\n", b.summary));
            }
            s.push_str(&format!(
                "*Author:* {} | *Status:* {:?} | *Herdr Link:* {{{{{}}}}}\n",
                b.author, b.status, detail.share_uri
            ));
            s.push_str(&format!("*Web Preview:* [{}|{}]\n", b.id, detail.web_url));
            if let Some(branch) = &b.context.branch {
                s.push_str(&format!("*Branch:* {{{{{branch}}}}} "));
            }
            if let Some(sha) = &b.context.base_sha {
                s.push_str(&format!("({{{{{sha}}}}})"));
            }
            s.push_str("\n\nh3. Artifacts\n");
            for a in &detail.artifacts {
                s.push_str(&format!("* *{}* ({:?}, {} bytes)\n", a.meta.label, a.meta.kind, a.meta.bytes));
            }
            if !approved.is_empty() {
                s.push_str(&format!("\n*Approved by:* {}\n", approved.join(", ")));
            }
            if !changes.is_empty() {
                s.push_str(&format!("*Changes requested by:* {}\n", changes.join(", ")));
            }
            s
        }
        "confluence" => {
            let mut s = format!("# {} (v{})\n\n", b.title, detail.rev);
            s.push_str(&format!(
                "> **Author:** {} · **Status:** {:?} · **Jira:** {} · **Web:** [{}]({})\n\n",
                b.author,
                b.status,
                b.context.jira_key.as_deref().unwrap_or("—"),
                b.id,
                detail.web_url
            ));
            if !b.summary.is_empty() {
                s.push_str(&format!("## Executive Summary\n\n{}\n\n", b.summary));
            }
            for a in &detail.artifacts {
                if matches!(a.meta.kind, ArtifactKind::Markdown) {
                    if let Some(text) = &a.text {
                        s.push_str(text);
                        s.push_str("\n\n---\n\n");
                    }
                }
            }
            if !b.comments.is_empty() {
                s.push_str("## Review Notes\n\n");
                for c in &b.comments {
                    let mark = if c.resolved { "Resolved" } else { "Open" };
                    s.push_str(&format!("- **[{}] {}:** {}\n", mark, c.author, c.body.trim()));
                }
            }
            s
        }
        _ => {
            // gitlab / markdown
            let mut s = format!("## {} (`{}` · v{})\n\n", b.title, b.id, detail.rev);
            if !b.summary.is_empty() {
                s.push_str(&format!("{}\n\n", b.summary));
            }
            s.push_str(&format!(
                "- **Author:** {}\n- **Open in Herdr:** `herdr-share open {}`\n- **Web preview:** {}\n",
                b.author, b.id, detail.web_url
            ));
            if let Some(jira) = &b.context.jira_key {
                s.push_str(&format!("- **Jira:** `{jira}`\n"));
            }
            if let Some(branch) = &b.context.branch {
                s.push_str(&format!(
                    "- **Branch:** `{branch}` ({})\n",
                    b.context.base_sha.as_deref().unwrap_or("HEAD")
                ));
            }
            s.push_str("\n### Artifacts\n");
            for a in &detail.artifacts {
                s.push_str(&format!("- **{}** (`{}` · {:?})\n", a.meta.label, a.meta.name, a.meta.kind));
            }
            if !approved.is_empty() {
                s.push_str(&format!("\n**Approved by:** {}\n", approved.join(", ")));
            }
            if !b.comments.is_empty() {
                s.push_str(&format!(
                    "\n**Comments:** {} total ({} unresolved)\n",
                    b.comments.len(),
                    b.unresolved_count()
                ));
            }
            s
        }
    }
}

/// Serve a single local HTML artifact on 127.0.0.1:0, launch the system browser, and auto-exit.
pub async fn serve_html_preview(file: &Path, timeout_secs: u64, open_browser: bool) -> Result<String> {
    let bytes = fs::read(file).with_context(|| format!("read HTML file {}", file.display()))?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let url = format!("http://{addr}/");

    if open_browser {
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let _ = Command::new(opener).arg(&url).spawn();
    }

    let deadline = SystemTime::now() + Duration::from_secs(timeout_secs.max(5));
    loop {
        let remaining = deadline
            .duration_since(SystemTime::now())
            .unwrap_or(Duration::from_millis(0));
        if remaining.is_zero() {
            break;
        }
        let accepted = tokio::time::timeout(remaining, listener.accept()).await;
        let Ok(Ok((mut stream, _))) = accepted else {
            break;
        };
        let body = bytes.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = stream.write_all(&body).await;
            let _ = stream.shutdown().await;
        });
    }
    Ok(url)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RasterizedImageInfo {
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub renderer: String,
}

/// Read width & height from a PNG IHDR header (bytes 16..24).
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[..8] != SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((w, h))
}

fn resolve_system_font(generic: &str, fallback: &str, dirs: &[PathBuf]) -> String {
    if let Some(fc_match) = find_executable("fc-match", dirs) {
        if let Ok(out) = Command::new(fc_match)
            .args(["-f", "%{family[0]}", generic])
            .output()
        {
            if out.status.success() {
                let family = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !family.is_empty() {
                    return family;
                }
            }
        }
    }
    fallback.to_string()
}

/// Rasterize an SVG file to a crisp 2x Retina PNG for native GPUI `image()` rendering.
/// Tries `resvg` first (with reliable sans/mono fallback font families), then `rsvg-convert`, then `magick`.
pub fn rasterize_svg_to_png(svg_path: &Path, png_path: &Path, zoom: u32) -> Result<RasterizedImageInfo> {
    let dirs = tool_search_dirs();
    let zoom_str = zoom.clamp(1, 4).to_string();

    if let Some(resvg) = find_executable("resvg", &dirs) {
        let sans = resolve_system_font("sans-serif", "DejaVu Sans", &dirs);
        let mono = resolve_system_font("monospace", "Liberation Mono", &dirs);
        let out = Command::new(&resvg)
            .args([
                "-z",
                &zoom_str,
                "--sans-serif-family",
                &sans,
                "--monospace-family",
                &mono,
                "--font-family",
                &sans,
                svg_path.to_str().unwrap_or_default(),
                png_path.to_str().unwrap_or_default(),
            ])
            .output()
            .context("run resvg")?;
        if out.status.success() && png_path.is_file() {
            let bytes = fs::read(png_path)?;
            let (w, h) = png_dimensions(&bytes).unwrap_or((800, 400));
            return Ok(RasterizedImageInfo {
                path: png_path.to_string_lossy().to_string(),
                width: w / zoom.max(1),
                height: h / zoom.max(1),
                renderer: "resvg".into(),
            });
        }
    }

    if let Some(rsvg) = find_executable("rsvg-convert", &dirs) {
        let out = Command::new(&rsvg)
            .args([
                "-z",
                &zoom_str,
                "-o",
                png_path.to_str().unwrap_or_default(),
                svg_path.to_str().unwrap_or_default(),
            ])
            .output()
            .context("run rsvg-convert")?;
        if out.status.success() && png_path.is_file() {
            let bytes = fs::read(png_path)?;
            let (w, h) = png_dimensions(&bytes).unwrap_or((800, 400));
            return Ok(RasterizedImageInfo {
                path: png_path.to_string_lossy().to_string(),
                width: w / zoom.max(1),
                height: h / zoom.max(1),
                renderer: "rsvg-convert".into(),
            });
        }
    }

    if let Some(magick) = find_executable("magick", &dirs) {
        let out = Command::new(&magick)
            .args([
                "-density",
                "192",
                "-background",
                "none",
                svg_path.to_str().unwrap_or_default(),
                png_path.to_str().unwrap_or_default(),
            ])
            .output()
            .context("run magick")?;
        if out.status.success() && png_path.is_file() {
            let bytes = fs::read(png_path)?;
            let (w, h) = png_dimensions(&bytes).unwrap_or((800, 400));
            return Ok(RasterizedImageInfo {
                path: png_path.to_string_lossy().to_string(),
                width: w / 2,
                height: h / 2,
                renderer: "magick".into(),
            });
        }
    }

    bail!("no SVG rasterizer found on PATH (install `resvg`, `rsvg-convert`, or ImageMagick `magick`)")
}
