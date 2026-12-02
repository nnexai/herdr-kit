use data_encoding::BASE64;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn random_id(prefix: &str, len: usize) -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut rng = rand::rng();
    let suffix: String = (0..len)
        .map(|_| {
            let idx = rng.random_range(0..ALPHABET.len());
            ALPHABET[idx] as char
        })
        .collect();
    if prefix.is_empty() {
        suffix
    } else {
        format!("{prefix}-{suffix}")
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn normalize_handle(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "@anonymous".to_string();
    }
    let clean: String = trimmed
        .trim_start_matches('@')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(40)
        .collect();
    if clean.is_empty() {
        "@anonymous".to_string()
    } else {
        format!("@{clean}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Markdown,
    Mermaid,
    Svg,
    Image,
    Diff,
    Code,
    Html,
    Json,
    Text,
}

impl ArtifactKind {
    pub fn from_extension(name: &str) -> Self {
        let ext = name
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "md" | "markdown" => Self::Markdown,
            "mmd" | "mermaid" => Self::Mermaid,
            "svg" => Self::Svg,
            "png" | "jpg" | "jpeg" | "webp" | "gif" => Self::Image,
            "diff" | "patch" => Self::Diff,
            "html" | "htm" => Self::Html,
            "json" => Self::Json,
            "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "java" | "kt" | "c" | "cpp"
            | "h" | "sh" | "sql" | "toml" | "yaml" | "yml" | "css" => Self::Code,
            _ => Self::Text,
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "md" | "markdown" | "plan" => Some(Self::Markdown),
            "mmd" | "mermaid" | "diagram" => Some(Self::Mermaid),
            "svg" => Some(Self::Svg),
            "img" | "image" | "png" | "jpg" | "webp" => Some(Self::Image),
            "diff" | "patch" => Some(Self::Diff),
            "code" | "src" | "source" => Some(Self::Code),
            "html" | "htm" => Some(Self::Html),
            "json" => Some(Self::Json),
            "txt" | "text" | "log" => Some(Self::Text),
            _ => None,
        }
    }

    pub fn default_mime(&self, name: &str) -> String {
        match self {
            Self::Markdown => "text/markdown; charset=utf-8".into(),
            Self::Mermaid => "text/x-mermaid; charset=utf-8".into(),
            Self::Svg => "image/svg+xml".into(),
            Self::Image => match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
                "jpg" | "jpeg" => "image/jpeg".into(),
                "webp" => "image/webp".into(),
                "gif" => "image/gif".into(),
                _ => "image/png".into(),
            },
            Self::Diff => "text/x-diff; charset=utf-8".into(),
            Self::Code => "text/plain; charset=utf-8".into(),
            Self::Html => "text/html; charset=utf-8".into(),
            Self::Json => "application/json; charset=utf-8".into(),
            Self::Text => "text/plain; charset=utf-8".into(),
        }
    }

    pub fn is_text(&self) -> bool {
        !matches!(self, Self::Image)
    }

    pub fn default_extension(&self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Mermaid => "mmd",
            Self::Svg => "svg",
            Self::Image => "png",
            Self::Diff => "diff",
            Self::Code => "txt",
            Self::Html => "html",
            Self::Json => "json",
            Self::Text => "txt",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RepoContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gitlab_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jira_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_terminal: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MarkdownSection {
    pub id: String,
    pub heading: String,
    pub level: u8,
    pub start_line: usize,
    pub end_line: usize,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactMeta {
    pub id: String,
    pub name: String,
    pub label: String,
    pub kind: ArtifactKind,
    pub mime: String,
    pub sha256: String,
    pub bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_svg_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<MarkdownSection>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactInput {
    pub name: String,
    pub label: String,
    pub kind: ArtifactKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub content_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactInline {
    pub meta: ArtifactMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AnchorType {
    General,
    Section,
    Line,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommentAnchor {
    pub anchor_type: AnchorType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Comment {
    pub id: String,
    pub rev: u32,
    pub author: String,
    pub body: String,
    pub anchor: CommentAnchor,
    pub created_at_ms: u64,
    pub resolved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewRecord {
    pub author: String,
    pub rev: u32,
    pub state: ReviewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactDiff {
    pub name: String,
    pub status: String, // "added" | "removed" | "modified" | "unchanged"
    pub added_lines: usize,
    pub removed_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RevisionDiff {
    pub from_rev: u32,
    pub to_rev: u32,
    pub artifacts: Vec<ArtifactDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RevisionSnapshot {
    pub rev: u32,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub artifacts: Vec<ArtifactMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_from_prev: Option<RevisionDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BundleStatus {
    Open,
    Approved,
    ChangesRequested,
    Archived,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleRecord {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub author: String,
    #[serde(default)]
    pub recipients: Vec<String>,
    pub status: BundleStatus,
    pub latest_rev: u32,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub context: RepoContext,
    pub revisions: Vec<RevisionSnapshot>,
    #[serde(default)]
    pub comments: Vec<Comment>,
    #[serde(default)]
    pub reviews: BTreeMap<String, ReviewRecord>,
    #[serde(default)]
    pub redacted_secrets: usize,
}

impl BundleRecord {
    pub fn revision(&self, rev: Option<u32>) -> Option<&RevisionSnapshot> {
        let target = rev.unwrap_or(self.latest_rev);
        self.revisions.iter().find(|r| r.rev == target)
    }

    pub fn unresolved_count(&self) -> usize {
        self.comments.iter().filter(|c| !c.resolved).count()
    }

    pub fn summary_item(&self) -> BundleSummary {
        let artifact_count = self
            .revision(None)
            .map(|r| r.artifacts.len())
            .unwrap_or(0);
        BundleSummary {
            id: self.id.clone(),
            title: self.title.clone(),
            summary: self.summary.clone(),
            author: self.author.clone(),
            recipients: self.recipients.clone(),
            status: self.status.clone(),
            latest_rev: self.latest_rev,
            artifact_count,
            comment_count: self.comments.len(),
            unresolved_count: self.unresolved_count(),
            jira_key: self.context.jira_key.clone(),
            repo_name: self.context.repo_name.clone(),
            branch: self.context.branch.clone(),
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
    }

    pub fn recompute_status(&mut self) {
        if self.status == BundleStatus::Archived {
            return;
        }
        let mut any_changes = false;
        let mut any_approved = false;
        for rev in self.reviews.values() {
            match rev.state {
                ReviewState::ChangesRequested => any_changes = true,
                ReviewState::Approved => any_approved = true,
                ReviewState::Commented => {}
            }
        }
        self.status = if any_changes {
            BundleStatus::ChangesRequested
        } else if any_approved {
            BundleStatus::Approved
        } else {
            BundleStatus::Open
        };
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleSummary {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub author: String,
    pub recipients: Vec<String>,
    pub status: BundleStatus,
    pub latest_rev: u32,
    pub artifact_count: usize,
    pub comment_count: usize,
    pub unresolved_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jira_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublishBundleRequest {
    pub title: String,
    #[serde(default)]
    pub summary: String,
    pub author: String,
    #[serde(default)]
    pub recipients: Vec<String>,
    #[serde(default)]
    pub context: RepoContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub artifacts: Vec<ArtifactInput>,
    #[serde(default)]
    pub redact_secrets: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublishRevisionRequest {
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<RepoContext>,
    pub artifacts: Vec<ArtifactInput>,
    #[serde(default)]
    pub redact_secrets: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreateCommentRequest {
    pub author: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u32>,
    pub anchor: CommentAnchor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolveCommentRequest {
    pub author: String,
    pub resolved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubmitReviewRequest {
    pub author: String,
    pub state: ReviewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PingRequest {
    pub from: String,
    pub to: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerFocus {
    pub bundle_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerInfo {
    pub peer_id: String,
    pub handle: String,
    pub machine: String,
    pub observed_addr: String,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    pub connected_at_ms: u64,
    pub last_seen_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<PeerFocus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StunResponse {
    pub observed_addr: String,
    pub server_time_ms: u64,
    pub peers_online: usize,
    pub relay_ws_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleDetailResponse {
    pub bundle: BundleRecord,
    pub rev: u32,
    pub artifacts: Vec<ArtifactInline>,
    pub peers_in_room: Vec<PeerInfo>,
    pub share_uri: String,
    pub web_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientConfig {
    pub server_url: String,
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_agent: Option<String>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "dev".to_string());
        let host = std::env::var("HOSTNAME")
            .ok()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "local".to_string());
        Self {
            server_url: std::env::var("HERDR_SHARE_SERVER")
                .unwrap_or_else(|_| "http://127.0.0.1:8787".to_string()),
            handle: normalize_handle(
                &std::env::var("HERDR_SHARE_HANDLE").unwrap_or(user),
            ),
            token: std::env::var("HERDR_SHARE_TOKEN").ok().filter(|t| !t.is_empty()),
            machine: Some(host),
            preferred_agent: std::env::var("HERDR_SHARE_AGENT")
                .ok()
                .filter(|a| !a.trim().is_empty()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DraftArtifact {
    pub id: String,
    pub name: String,
    pub label: String,
    pub kind: ArtifactKind,
    pub primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub blob_file: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DraftBundle {
    pub draft_id: String,
    pub title: String,
    pub summary: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub context: RepoContext,
    pub artifacts: Vec<DraftArtifact>,
}

/// WebSocket envelope shared between server and clients (Herdr mods & CLI).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsMessage {
    /// Sent by server upon connection with observed STUN-like address and current peers.
    Welcome {
        peer_id: String,
        handle: String,
        observed_addr: String,
        server_time_ms: u64,
        peers: Vec<PeerInfo>,
    },
    /// Client announces direct P2P candidate addresses (LAN/Tailscale/WireGuard/reflexive).
    Announce {
        direct_addrs: Vec<String>,
    },
    /// Client joins a bundle review room for live pair-review sync.
    RoomJoin {
        bundle_id: String,
    },
    RoomLeave {
        bundle_id: String,
    },
    /// Live cursor/section focus inside a bundle room ("Follow Author").
    PresenceFocus {
        bundle_id: String,
        #[serde(default)]
        peer_id: Option<String>,
        #[serde(default)]
        handle: Option<String>,
        #[serde(default)]
        artifact_id: Option<String>,
        #[serde(default)]
        section_id: Option<String>,
        #[serde(default)]
        line: Option<usize>,
    },
    /// Live agent thinking/revision digest streamed into a pair-review room.
    AgentStream {
        bundle_id: String,
        #[serde(default)]
        handle: Option<String>,
        stage: String,
        text: String,
        ts_ms: u64,
    },
    /// STUN / WebRTC / Direct-P2P signaling relay between two peers.
    Signal {
        to: String,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        from_peer_id: Option<String>,
        kind: String, // "offer" | "answer" | "ice" | "direct_probe"
        payload: serde_json::Value,
    },
    /// Server pushes updated online peers directory.
    PeersUpdated {
        peers: Vec<PeerInfo>,
    },
    /// Server pushes newly shared bundle (targeted or broadcast).
    BundleShared {
        bundle: BundleSummary,
        share_uri: String,
    },
    /// Server pushes new revision of an existing bundle.
    BundleUpdated {
        bundle: BundleSummary,
        rev: u32,
        #[serde(default)]
        note: Option<String>,
    },
    /// Server pushes a new or resolved comment in real time.
    CommentAdded {
        bundle_id: String,
        comment: Comment,
    },
    CommentResolved {
        bundle_id: String,
        comment_id: String,
        resolved: bool,
        by: String,
    },
    ReviewUpdated {
        bundle_id: String,
        review: ReviewRecord,
        status: BundleStatus,
    },
    /// Direct nudge to specific peer(s) to open a bundle.
    PeerPing {
        bundle_id: String,
        title: String,
        from: String,
        to: Vec<String>,
        #[serde(default)]
        note: Option<String>,
    },
    Ping,
    Pong {
        server_time_ms: u64,
    },
    Error {
        message: String,
    },
}

/// Extract a Jira ticket key like PROJ-123 from branch names or titles.
pub fn extract_jira_key(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_uppercase() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_uppercase() || bytes[i].is_ascii_digit()) {
                i += 1;
            }
            let prefix_len = i - start;
            if prefix_len >= 2
                && prefix_len <= 10
                && i < bytes.len()
                && bytes[i] == b'-'
                && (start == 0 || !bytes[start - 1].is_ascii_alphanumeric())
            {
                let dash = i;
                i += 1;
                let num_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let num_len = i - num_start;
                let boundary_ok = i == bytes.len() || !bytes[i].is_ascii_alphanumeric();
                if num_len >= 1 && num_len <= 7 && boundary_ok {
                    // Require at least 2 leading letters in prefix
                    let prefix = &text[start..dash];
                    if prefix.chars().take(2).all(|c| c.is_ascii_uppercase()) {
                        return Some(text[start..i].to_string());
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Derive an HTTPS browse base URL from a git remote (GitLab/GitHub SSH or HTTPS).
pub fn gitlab_base_from_remote(remote: &str) -> Option<String> {
    let trimmed = remote.trim().trim_end_matches(".git").trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        return Some(format!("https://{host}/{path}"));
    }
    if let Some(rest) = trimmed.strip_prefix("ssh://") {
        let rest = rest.split_once('@').map(|(_, r)| r).unwrap_or(rest);
        let (host_port, path) = rest.split_once('/')?;
        let host = host_port.split(':').next().unwrap_or(host_port);
        return Some(format!("https://{host}/{path}"));
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        // Strip embedded credentials if any
        if let Some((scheme, after)) = trimmed.split_once("://") {
            let clean_after = match after.split_once('/') {
                Some((host_part, path)) => {
                    let host = host_part.rsplit('@').next().unwrap_or(host_part);
                    format!("{host}/{path}")
                }
                None => after.rsplit('@').next().unwrap_or(after).to_string(),
            };
            return Some(format!("{scheme}://{clean_after}"));
        }
    }
    None
}

/// Split markdown into commentable heading sections with stable slugs.
pub fn parse_markdown_sections(markdown: &str) -> Vec<MarkdownSection> {
    let lines: Vec<&str> = markdown.lines().collect();
    if lines.is_empty() {
        return vec![];
    }
    let mut sections: Vec<MarkdownSection> = Vec::new();
    let mut used_slugs: HashSet<String> = HashSet::new();
    let mut in_fence = false;

    let mut cur_heading = "Overview".to_string();
    let mut cur_level: u8 = 0;
    let mut cur_start: usize = 1;
    let mut cur_lines: Vec<&str> = Vec::new();

    let mut push_section = |heading: String,
                            level: u8,
                            start: usize,
                            end: usize,
                            body_lines: &[&str]| {
        if body_lines.iter().all(|l| l.trim().is_empty()) && level == 0 {
            return;
        }
        let base_slug = slugify(&heading);
        let mut slug = base_slug.clone();
        let mut n = 2usize;
        while used_slugs.contains(&slug) {
            slug = format!("{base_slug}-{n}");
            n += 1;
        }
        used_slugs.insert(slug.clone());
        sections.push(MarkdownSection {
            id: slug,
            heading,
            level,
            start_line: start,
            end_line: end.max(start),
            body: body_lines.join("\n"),
        });
    };

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        }
        if !in_fence && trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|&c| c == '#').count();
            if (1..=4).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                if !cur_lines.is_empty() || cur_level > 0 {
                    push_section(
                        cur_heading.clone(),
                        cur_level,
                        cur_start,
                        idx,
                        &cur_lines,
                    );
                }
                cur_heading = trimmed[hashes..].trim().to_string();
                cur_level = hashes as u8;
                cur_start = idx + 1;
                cur_lines = vec![*line];
                continue;
            }
        }
        cur_lines.push(*line);
    }

    if !cur_lines.is_empty() || cur_level > 0 {
        push_section(cur_heading, cur_level, cur_start, lines.len(), &cur_lines);
    }
    sections
}

pub fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "section".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

/// Rewrite inline backtick repo paths like `` `crates/foo/src/main.rs:42-60` `` into clickable
/// markdown links `[crates/foo/src/main.rs:42-60](repo://crates/foo/src/main.rs#L42-60)`.
/// Also converts `file://<repo_root>/...` links into `repo://...`.
pub fn rewrite_repo_links(markdown: &str, repo_root: Option<&str>) -> String {
    let mut text = markdown.to_string();
    if let Some(root) = repo_root.filter(|r| !r.is_empty()) {
        let prefix = format!("file://{}/", root.trim_end_matches('/'));
        text = text.replace(&prefix, "repo://");
    }

    let mut out = String::with_capacity(text.len() + 64);
    let mut in_fence = false;
    for (line_idx, line) in text.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        out.push_str(&rewrite_inline_backticks(line));
    }
    out
}

fn rewrite_inline_backticks(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            // Skip if already inside markdown link `[`...`](...)`
            let inside_link_label = out.ends_with('[');
            if let Some(rel_end) = line[i + 1..].find('`') {
                let inner = &line[i + 1..i + 1 + rel_end];
                if !inside_link_label {
                    if let Some((path, line_spec)) = parse_repo_ref(inner) {
                        let uri = match line_spec {
                            Some(spec) => format!("repo://{path}#{spec}"),
                            None => format!("repo://{path}"),
                        };
                        out.push_str(&format!("[`{inner}`]({uri})"));
                        i += rel_end + 2;
                        continue;
                    }
                }
                out.push_str(&line[i..i + rel_end + 2]);
                i += rel_end + 2;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_repo_ref(token: &str) -> Option<(String, Option<String>)> {
    if token.is_empty()
        || token.contains(' ')
        || token.contains("://")
        || token.starts_with('/')
        || token.starts_with('.')
        || !token.contains('/')
    {
        return None;
    }
    let (path, suffix) = if let Some((p, frag)) = token.split_once("#L") {
        (p, Some(format!("L{frag}")))
    } else if let Some((p, lines)) = token.split_once(':') {
        let valid_lines = !lines.is_empty()
            && lines
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-' || c == 'L');
        if valid_lines {
            let clean = lines.trim_start_matches('L');
            (p, Some(format!("L{clean}")))
        } else {
            return None;
        }
    } else {
        (token, None)
    };

    let valid_path = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'));
    let has_ext = path.rsplit('/').next().is_some_and(|f| {
        f.contains('.') && !f.starts_with('.') && !f.ends_with('.')
    });
    if valid_path && has_ext && !path.contains("..") {
        Some((path.to_string(), suffix))
    } else {
        None
    }
}

/// Scan text for common enterprise secrets and optionally replace them with `[REDACTED:<kind>]`.
pub fn scan_and_redact_secrets(input: &str, redact: bool) -> (String, usize) {
    let mut text = input.to_string();
    let mut count = 0usize;

    // 1. Private key blocks
    while let Some(start) = text.find("-----BEGIN ") {
        if let Some(rel_end) = text[start..].find("-----END ") {
            let end_line_rel = text[start + rel_end..]
                .find("-----")
                .and_then(|_| text[start + rel_end + 9..].find("-----").map(|p| p + 14))
                .unwrap_or(rel_end + 14);
            let total_end = (start + rel_end + end_line_rel).min(text.len());
            count += 1;
            if redact {
                text.replace_range(start..total_end, "[REDACTED:PRIVATE_KEY]");
            } else {
                break;
            }
        } else {
            break;
        }
    }

    // 2. Prefix-based tokens
    let prefixes = [
        ("glpat-", "GITLAB_TOKEN"),
        ("ghp_", "GITHUB_TOKEN"),
        ("github_pat_", "GITHUB_TOKEN"),
        ("sk-ant-", "ANTHROPIC_KEY"),
        ("sk-proj-", "OPENAI_KEY"),
        ("xoxb-", "SLACK_TOKEN"),
        ("xoxp-", "SLACK_TOKEN"),
        ("AKIA", "AWS_ACCESS_KEY"),
    ];

    for (prefix, label) in prefixes {
        let mut cursor = 0usize;
        while let Some(rel) = text[cursor..].find(prefix) {
            let start = cursor + rel;
            let mut end = start + prefix.len();
            while end < text.len() {
                let b = text.as_bytes()[end];
                if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') {
                    end += 1;
                } else {
                    break;
                }
            }
            if end - start >= prefix.len() + 8 {
                count += 1;
                if redact {
                    let replacement = format!("[REDACTED:{label}]");
                    text.replace_range(start..end, &replacement);
                    cursor = start + replacement.len();
                    continue;
                }
            }
            cursor = end;
        }
    }

    (text, count)
}

/// Compute a simple, deterministic line-oriented diff between two text artifacts (for v1 -> v2).
pub fn compute_text_diff(old_text: &str, new_text: &str) -> (usize, usize, String) {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    if old_lines == new_lines {
        return (0, 0, String::new());
    }

    // LCS DP bounded cleanly for reasonable doc sizes; fallback to prefix/suffix diff for huge files.
    if old_lines.len() * new_lines.len() > 250_000 {
        let mut prefix = 0;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix + prefix < old_lines.len()
            && suffix + prefix < new_lines.len()
            && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let removed = old_lines.len() - prefix - suffix;
        let added = new_lines.len() - prefix - suffix;
        let mut out = format!("@@ -{},{} +{},{} @@\n", prefix + 1, removed, prefix + 1, added);
        for line in &old_lines[prefix..old_lines.len() - suffix] {
            out.push('-');
            out.push_str(line);
            out.push('\n');
        }
        for line in &new_lines[prefix..new_lines.len() - suffix] {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
        return (added, removed, out);
    }

    let n = old_lines.len();
    let m = new_lines.len();
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            if old_lines[i] == new_lines[j] {
                dp[i][j] = dp[i + 1][j + 1] + 1;
            } else {
                dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Op<'a> {
        Same(&'a str),
        Del(&'a str),
        Add(&'a str),
    }

    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    let (mut added, mut removed) = (0, 0);
    while i < n && j < m {
        if old_lines[i] == new_lines[j] {
            ops.push(Op::Same(old_lines[i]));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(Op::Del(old_lines[i]));
            removed += 1;
            i += 1;
        } else {
            ops.push(Op::Add(new_lines[j]));
            added += 1;
            j += 1;
        }
    }
    while i < n {
        ops.push(Op::Del(old_lines[i]));
        removed += 1;
        i += 1;
    }
    while j < m {
        ops.push(Op::Add(new_lines[j]));
        added += 1;
        j += 1;
    }

    // Emit unified hunks with 2 lines of context
    let mut out = String::new();
    let mut idx = 0;
    let mut old_ln = 1usize;
    let mut new_ln = 1usize;
    while idx < ops.len() {
        if matches!(ops[idx], Op::Same(_)) {
            old_ln += 1;
            new_ln += 1;
            idx += 1;
            continue;
        }
        let start = idx.saturating_sub(2);
        let mut end = idx;
        let mut trailing_same = 0;
        while end < ops.len() {
            if matches!(ops[end], Op::Same(_)) {
                trailing_same += 1;
                if trailing_same > 4 {
                    end -= 2;
                    break;
                }
            } else {
                trailing_same = 0;
            }
            end += 1;
        }
        let hunk_old_start = old_ln.saturating_sub(idx - start);
        let hunk_new_start = new_ln.saturating_sub(idx - start);
        let mut hunk_old_len = 0;
        let mut hunk_new_len = 0;
        let mut body = String::new();
        for op in &ops[start..end] {
            match op {
                Op::Same(l) => {
                    hunk_old_len += 1;
                    hunk_new_len += 1;
                    body.push(' ');
                    body.push_str(l);
                    body.push('\n');
                }
                Op::Del(l) => {
                    hunk_old_len += 1;
                    body.push('-');
                    body.push_str(l);
                    body.push('\n');
                }
                Op::Add(l) => {
                    hunk_new_len += 1;
                    body.push('+');
                    body.push_str(l);
                    body.push('\n');
                }
            }
        }
        out.push_str(&format!(
            "@@ -{hunk_old_start},{hunk_old_len} +{hunk_new_start},{hunk_new_len} @@\n"
        ));
        out.push_str(&body);

        for op in &ops[idx..end] {
            match op {
                Op::Same(_) => {
                    old_ln += 1;
                    new_ln += 1;
                }
                Op::Del(_) => old_ln += 1,
                Op::Add(_) => new_ln += 1,
            }
        }
        idx = end;
    }

    (added, removed, out)
}

/// Render a lightweight native SVG flowchart from Mermaid source when `mmdc` is not available,
/// so Mermaid artifacts always render visually inside Herdr's GPUI `svg()` element!
pub fn render_mermaid_fallback_svg(mermaid: &str, title: &str) -> String {
    let mut nodes: Vec<(String, String)> = Vec::new();
    let mut edges: Vec<(String, String, Option<String>)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let parse_node = |raw: &str| -> (String, String) {
        let s = raw.trim().trim_end_matches(';');
        for (open, close) in [('[', ']'), ('(', ')'), ('{', '}')] {
            if let Some(a) = s.find(open) {
                if let Some(b) = s.rfind(close) {
                    if b > a {
                        let id = s[..a].trim().to_string();
                        let label = s[a + 1..b]
                            .trim()
                            .trim_matches(|c| matches!(c, '"' | '[' | ']' | '(' | ')' | '{' | '}'))
                            .trim()
                            .to_string();
                        let final_id = if id.is_empty() { label.clone() } else { id };
                        return (final_id, label);
                    }
                }
            }
        }
        (s.to_string(), s.to_string())
    };

    for line in mermaid.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("%%")
            || trimmed.starts_with("flowchart")
            || trimmed.starts_with("graph")
            || trimmed.starts_with("sequenceDiagram")
            || trimmed.starts_with("subgraph")
            || trimmed == "end"
        {
            continue;
        }
        let arrow = ["-->", "->>", "->", "-.->", "==>"]
            .iter()
            .copied()
            .find(|a| trimmed.contains(a));
        if let Some(arr) = arrow {
            if let Some((left, right)) = trimmed.split_once(arr) {
                let (edge_label, right_clean) = if let Some(rest) = right.trim().strip_prefix('|') {
                    if let Some((lbl, after)) = rest.split_once('|') {
                        (Some(lbl.trim().to_string()), after.trim())
                    } else {
                        (None, right.trim())
                    }
                } else if let Some((r, msg)) = right.split_once(':') {
                    (Some(msg.trim().to_string()), r.trim())
                } else {
                    (None, right.trim())
                };
                let (lid, llabel) = parse_node(left);
                let (rid, rlabel) = parse_node(right_clean);
                if !lid.is_empty() && seen.insert(lid.clone()) {
                    nodes.push((lid.clone(), llabel));
                }
                if !rid.is_empty() && seen.insert(rid.clone()) {
                    nodes.push((rid.clone(), rlabel));
                }
                if !lid.is_empty() && !rid.is_empty() {
                    edges.push((lid, rid, edge_label));
                }
            }
        }
    }

    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };

    if nodes.is_empty() {
        // Clean code-card SVG fallback for arbitrary mermaid syntax
        let lines: Vec<&str> = mermaid.lines().take(18).collect();
        let h = 68 + lines.len() * 20;
        let mut svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="680" height="{h}" viewBox="0 0 680 {h}">
  <rect x="1" y="1" width="678" height="{}" rx="10" fill="#1b1d22" stroke="#363a45" stroke-width="1.5"/>
  <text x="20" y="30" fill="#8ab4f8" font-family="sans-serif" font-size="13" font-weight="600">{}</text>
"##,
            h - 2,
            esc(title)
        );
        for (i, l) in lines.iter().enumerate() {
            let y = 56 + i * 20;
            svg.push_str(&format!(
                r##"  <text x="20" y="{y}" fill="#d8dce6" font-family="monospace" font-size="12">{}</text>
"##,
                esc(l)
            ));
        }
        svg.push_str("</svg>\n");
        return svg;
    }

    let cols = nodes.len().clamp(1, 3);
    let rows = nodes.len().div_ceil(cols);
    let box_w = 192usize;
    let box_h = 54usize;
    let gap_x = 96usize;
    let gap_y = 74usize;
    let pad_x = 30usize;
    let pad_y = 58usize;
    let width = (pad_x * 2 + cols * box_w + (cols.saturating_sub(1)) * gap_x).max(520);
    let height = pad_y + rows * box_h + (rows.saturating_sub(1)) * gap_y + 36;

    let mut pos: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (idx, (id, _)) in nodes.iter().enumerate() {
        let r = idx / cols;
        let c = idx % cols;
        let x = pad_x + c * (box_w + gap_x);
        let y = pad_y + r * (box_h + gap_y);
        pos.insert(id.clone(), (x, y));
    }

    let mut svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">
  <defs>
    <marker id="arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M 0 1 L 10 5 L 0 9 z" fill="#7aa2f7"/>
    </marker>
  </defs>
  <rect x="1" y="1" width="{}" height="{}" rx="10" fill="#181a1f" stroke="#313540" stroke-width="1.5"/>
  <text x="24" y="32" fill="#9aa4b8" font-family="DejaVu Sans, sans-serif" font-size="13" font-weight="600">{}</text>
"##,
        width - 2,
        height - 2,
        esc(title)
    );

    for (from, to, lbl) in &edges {
        if let (Some(&(fx, fy)), Some(&(tx, ty))) = (pos.get(from), pos.get(to)) {
            let (x1, y1, x2, y2) = if fy == ty && tx > fx {
                (fx + box_w, fy + box_h / 2, tx, ty + box_h / 2)
            } else if fy == ty && fx > tx {
                (fx, fy + box_h / 2, tx + box_w, ty + box_h / 2)
            } else if ty > fy {
                (fx + box_w / 2, fy + box_h, tx + box_w / 2, ty)
            } else {
                (fx + box_w / 2, fy, tx + box_w / 2, ty + box_h)
            };
            svg.push_str(&format!(
                r##"  <line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="#7aa2f7" stroke-width="1.8" marker-end="url(#arrow)"/>
"##
            ));
            if let Some(lbl) = lbl.as_ref().filter(|s| !s.is_empty()) {
                let short_lbl: String = lbl.chars().take(20).collect();
                let mx = (x1 + x2) / 2;
                let my = (y1 + y2) / 2;
                let pill_w = (short_lbl.len() * 7 + 16).max(46);
                let pill_x = mx.saturating_sub(pill_w / 2);
                let pill_y = my.saturating_sub(11);
                svg.push_str(&format!(
                    r##"  <rect x="{pill_x}" y="{pill_y}" width="{pill_w}" height="20" rx="5" fill="#181a1f" stroke="#363d4d" stroke-width="1"/>
  <text x="{mx}" y="{}" text-anchor="middle" fill="#a9b1d6" font-family="DejaVu Sans, sans-serif" font-size="10.5">{}</text>
"##,
                    my + 3,
                    esc(&short_lbl)
                ));
            }
        }
    }

    for (id, label) in &nodes {
        let (x, y) = pos[id];
        let short: String = label.chars().take(24).collect();
        svg.push_str(&format!(
            r##"  <rect x="{x}" y="{y}" width="{box_w}" height="{box_h}" rx="8" fill="#232732" stroke="#4c566a" stroke-width="1.4"/>
  <text x="{}" y="{}" text-anchor="middle" fill="#eceff4" font-family="DejaVu Sans, sans-serif" font-size="13" font-weight="500">{}</text>
"##,
            x + box_w / 2,
            y + box_h / 2 + 5,
            esc(&short)
        ));
    }

    svg.push_str("</svg>\n");
    svg
}

pub fn decode_base64(input: &str) -> anyhow::Result<Vec<u8>> {
    BASE64
        .decode(input.as_bytes())
        .map_err(|e| anyhow::anyhow!("invalid base64 artifact payload: {e}"))
}

pub fn encode_base64(bytes: &[u8]) -> String {
    BASE64.encode(bytes)
}
