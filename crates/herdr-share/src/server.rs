use crate::capture::render_mermaid_to_svg;
use crate::model::{
    ArtifactDiff, ArtifactInline, ArtifactInput, ArtifactKind, ArtifactMeta, BundleDetailResponse,
    BundleRecord, BundleStatus, Comment, CreateCommentRequest, PeerFocus, PeerInfo, PingRequest,
    PublishBundleRequest, PublishRevisionRequest, ResolveCommentRequest, ReviewRecord,
    RevisionDiff, RevisionSnapshot, StunResponse, SubmitReviewRequest, WsMessage, compute_text_diff,
    decode_base64, encode_base64, normalize_handle, now_ms, parse_markdown_sections, random_id,
    rewrite_repo_links, scan_and_redact_secrets,
};
use crate::storage::{ServerStore, safe_filename};
use anyhow::{Context, Result, bail};
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind: String,
    pub public_url: Option<String>,
    pub token: Option<String>,
}

struct ConnectedPeer {
    info: PeerInfo,
    tx: mpsc::UnboundedSender<WsMessage>,
    rooms: std::collections::HashSet<String>,
}

pub struct ServerState {
    pub store: ServerStore,
    pub token: Option<String>,
    pub public_url: Option<String>,
    pub started_at_ms: u64,
    peers: DashMap<String, ConnectedPeer>,
}

impl ServerState {
    pub fn new(store: ServerStore, token: Option<String>, public_url: Option<String>) -> Self {
        Self {
            store,
            token: token.filter(|t| !t.trim().is_empty()),
            public_url: public_url.map(|u| u.trim_end_matches('/').to_string()),
            started_at_ms: now_ms(),
            peers: DashMap::new(),
        }
    }

    fn base_url(&self, host_header: Option<&str>) -> String {
        if let Some(pub_url) = &self.public_url {
            return pub_url.clone();
        }
        match host_header {
            Some(h) if !h.trim().is_empty() => format!("http://{}", h.trim()),
            _ => "http://127.0.0.1:8787".to_string(),
        }
    }

    pub fn list_peers(&self) -> Vec<PeerInfo> {
        let mut list: Vec<PeerInfo> = self.peers.iter().map(|e| e.value().info.clone()).collect();
        list.sort_by(|a, b| a.handle.cmp(&b.handle).then_with(|| a.peer_id.cmp(&b.peer_id)));
        list
    }

    fn broadcast_all(&self, msg: &WsMessage) {
        for entry in self.peers.iter() {
            let _ = entry.value().tx.send(msg.clone());
        }
    }

    fn broadcast_room(&self, bundle_id: &str, msg: &WsMessage, exclude_peer: Option<&str>) {
        for entry in self.peers.iter() {
            if exclude_peer == Some(entry.key().as_str()) {
                continue;
            }
            if entry.value().rooms.contains(bundle_id) {
                let _ = entry.value().tx.send(msg.clone());
            }
        }
    }

    fn send_to_handles(&self, handles: &[String], msg: &WsMessage) {
        if handles.is_empty() {
            self.broadcast_all(msg);
            return;
        }
        let targets: std::collections::HashSet<String> =
            handles.iter().map(|h| normalize_handle(h)).collect();
        for entry in self.peers.iter() {
            if targets.contains(&entry.value().info.handle) {
                let _ = entry.value().tx.send(msg.clone());
            }
        }
    }

    fn peers_in_room(&self, bundle_id: &str) -> Vec<PeerInfo> {
        self.peers
            .iter()
            .filter(|e| e.value().rooms.contains(bundle_id))
            .map(|e| e.value().info.clone())
            .collect()
    }

    fn check_auth(&self, headers: &HashMap<String, String>, query: &HashMap<String, String>) -> bool {
        let Some(expected) = &self.token else {
            return true;
        };
        if let Some(auth) = headers.get("authorization") {
            if let Some(bearer) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")) {
                if bearer.trim() == expected {
                    return true;
                }
            }
        }
        if let Some(qtok) = query.get("token") {
            if qtok == expected {
                return true;
            }
        }
        false
    }
}

/// Bind and run the server, returning the bound address + server task handle (handy for tests and CLI).
pub async fn bind_server(
    store: ServerStore,
    cfg: ServerConfig,
) -> Result<(SocketAddr, Arc<ServerState>, TcpListener)> {
    let listener = TcpListener::bind(&cfg.bind)
        .await
        .with_context(|| format!("bind herdr-share server on {}", cfg.bind))?;
    let addr = listener.local_addr()?;
    let state = Arc::new(ServerState::new(store, cfg.token, cfg.public_url));
    Ok((addr, state, listener))
}

pub async fn serve_loop(state: Arc<ServerState>, listener: TcpListener) -> Result<()> {
    loop {
        let (stream, remote_addr) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = handle_connection(stream, remote_addr, state).await {
                eprintln!("[herdr-share] conn {remote_addr} error: {err}");
            }
        });
    }
}

struct PrefixedStream {
    prefix: Vec<u8>,
    pos: usize,
    inner: TcpStream,
}

impl AsyncRead for PrefixedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let avail = &self.prefix[self.pos..];
            let n = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn handle_connection(
    mut stream: TcpStream,
    remote_addr: SocketAddr,
    state: Arc<ServerState>,
) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let header_end = loop {
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_HEADER_BYTES {
            write_http(&mut stream, 431, "application/json", br#"{"error":"headers too large"}"#)
                .await?;
            return Ok(());
        }
    };

    let mut headers_arr = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers_arr);
    match req.parse(&buf[..header_end]) {
        Ok(httparse::Status::Complete(_)) => {}
        _ => {
            write_http(&mut stream, 400, "application/json", br#"{"error":"malformed http"}"#)
                .await?;
            return Ok(());
        }
    }

    let method = req.method.unwrap_or("GET").to_uppercase();
    let raw_target = req.path.unwrap_or("/");
    let (path, query) = split_target(raw_target);
    let mut headers = HashMap::new();
    for h in req.headers {
        headers.insert(
            h.name.to_ascii_lowercase(),
            String::from_utf8_lossy(h.value).trim().to_string(),
        );
    }

    // Check WebSocket upgrade
    let is_ws = headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if is_ws && path == "/ws" {
        if !state.check_auth(&headers, &query) {
            write_http(&mut stream, 401, "application/json", br#"{"error":"unauthorized"}"#)
                .await?;
            return Ok(());
        }
        let prefixed = PrefixedStream {
            prefix: buf,
            pos: 0,
            inner: stream,
        };
        return handle_websocket(prefixed, remote_addr, query, state).await;
    }

    // Read full HTTP body if Content-Length is present
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_len > MAX_BODY_BYTES {
        write_http(&mut stream, 413, "application/json", br#"{"error":"payload too large"}"#)
            .await?;
        return Ok(());
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let mut chunk = vec![0u8; (content_len - body.len()).min(65536)];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);

    let http_req = HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    };

    let (status, content_type, resp_body) = route_http(http_req, remote_addr, state).await;
    write_http(&mut stream, status, content_type, &resp_body).await?;
    Ok(())
}

async fn write_http(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Headers: Content-Type, Authorization\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

fn json_resp<T: serde::Serialize>(status: u16, val: &T) -> (u16, &'static str, Vec<u8>) {
    match serde_json::to_vec(val) {
        Ok(bytes) => (status, "application/json; charset=utf-8", bytes),
        Err(e) => (
            500,
            "application/json; charset=utf-8",
            serde_json::json!({"error": e.to_string()}).to_string().into_bytes(),
        ),
    }
}

fn err_resp(status: u16, msg: impl Into<String>) -> (u16, &'static str, Vec<u8>) {
    json_resp(status, &serde_json::json!({ "error": msg.into() }))
}

async fn route_http(
    req: HttpRequest,
    remote_addr: SocketAddr,
    state: Arc<ServerState>,
) -> (u16, &'static str, Vec<u8>) {
    if req.method == "OPTIONS" {
        return (204, "text/plain", Vec::new());
    }

    // Public health & web UI landing
    if req.method == "GET" && req.path == "/api/v1/health" {
        let bundle_count = state.store.load_all_bundles().map(|b| b.len()).unwrap_or(0);
        return json_resp(
            200,
            &serde_json::json!({
                "status": "ok",
                "service": "herdr-share",
                "version": env!("CARGO_PKG_VERSION"),
                "peers_online": state.peers.len(),
                "bundles": bundle_count,
                "uptime_ms": now_ms().saturating_sub(state.started_at_ms),
            }),
        );
    }

    let base_url = state.base_url(req.headers.get("host").map(|s| s.as_str()));

    // Web fallback views (when token is disabled or passed as ?token=)
    if req.method == "GET" && req.path == "/" {
        if !state.check_auth(&req.headers, &req.query) {
            return err_resp(401, "unauthorized");
        }
        let bundles = state.store.load_all_bundles().unwrap_or_default();
        let peers = state.list_peers();
        let html = render_web_index(&bundles, &peers, &base_url);
        return (200, "text/html; charset=utf-8", html.into_bytes());
    }

    if req.method == "GET" && req.path.starts_with("/view/") {
        if !state.check_auth(&req.headers, &req.query) {
            return err_resp(401, "unauthorized");
        }
        let id = req.path.trim_start_matches("/view/").trim_matches('/');
        let rev = req.query.get("rev").and_then(|s| s.parse::<u32>().ok());
        match build_bundle_detail(&state, id, rev, &base_url) {
            Ok(Some(detail)) => {
                let html = render_web_bundle(&detail);
                return (200, "text/html; charset=utf-8", html.into_bytes());
            }
            Ok(None) => return err_resp(404, "bundle not found"),
            Err(e) => return err_resp(400, e.to_string()),
        }
    }

    // All /api/v1/* endpoints below enforce optional bearer token
    if !state.check_auth(&req.headers, &req.query) {
        return err_resp(401, "unauthorized");
    }

    if req.method == "GET" && req.path == "/api/v1/stun" {
        let observed = req
            .headers
            .get("x-forwarded-for")
            .cloned()
            .unwrap_or_else(|| remote_addr.to_string());
        return json_resp(
            200,
            &StunResponse {
                observed_addr: observed,
                server_time_ms: now_ms(),
                peers_online: state.peers.len(),
                relay_ws_path: "/ws".to_string(),
            },
        );
    }

    if req.method == "GET" && req.path == "/api/v1/peers" {
        return json_resp(200, &serde_json::json!({ "peers": state.list_peers() }));
    }

    // List bundles
    if req.method == "GET" && req.path == "/api/v1/bundles" {
        let Ok(mut all) = state.store.load_all_bundles() else {
            return err_resp(500, "failed to load bundles");
        };
        if let Some(for_handle) = req.query.get("for").filter(|s| !s.is_empty()) {
            let norm = normalize_handle(for_handle);
            all.retain(|b| b.recipients.is_empty() || b.recipients.contains(&norm) || b.author == norm);
        }
        if let Some(author) = req.query.get("author").filter(|s| !s.is_empty()) {
            let norm = normalize_handle(author);
            all.retain(|b| b.author == norm);
        }
        let summaries: Vec<_> = all.iter().map(|b| b.summary_item()).collect();
        return json_resp(200, &serde_json::json!({ "bundles": summaries }));
    }

    // Publish new bundle
    if req.method == "POST" && req.path == "/api/v1/bundles" {
        let payload: PublishBundleRequest = match serde_json::from_slice(&req.body) {
            Ok(p) => p,
            Err(e) => return err_resp(400, format!("invalid publish payload: {e}")),
        };
        match create_new_bundle(&state, payload, &base_url) {
            Ok(detail) => return json_resp(201, &detail),
            Err(e) => return err_resp(400, e.to_string()),
        }
    }

    // /api/v1/bundles/:id...
    if let Some(rest) = req.path.strip_prefix("/api/v1/bundles/") {
        let parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return err_resp(404, "not found");
        }
        let bundle_id = parts[0];

        // GET /api/v1/bundles/:id
        if req.method == "GET" && parts.len() == 1 {
            let rev = req.query.get("rev").and_then(|s| s.parse::<u32>().ok());
            return match build_bundle_detail(&state, bundle_id, rev, &base_url) {
                Ok(Some(detail)) => json_resp(200, &detail),
                Ok(None) => err_resp(404, "bundle not found"),
                Err(e) => err_resp(400, e.to_string()),
            };
        }

        // GET /api/v1/bundles/:id/artifacts/:artifact_id
        if req.method == "GET" && parts.len() == 3 && parts[1] == "artifacts" {
            let rev = req.query.get("rev").and_then(|s| s.parse::<u32>().ok());
            let Ok(Some(bundle)) = state.store.load_bundle(bundle_id) else {
                return err_resp(404, "bundle not found");
            };
            let Some(snap) = bundle.revision(rev) else {
                return err_resp(404, "revision not found");
            };
            let Some(meta) = snap.artifacts.iter().find(|a| a.id == parts[2]) else {
                return err_resp(404, "artifact not found");
            };
            return match state.store.get_blob(&meta.sha256) {
                Ok(bytes) => {
                    let mime: &'static str = match meta.kind {
                        ArtifactKind::Svg => "image/svg+xml",
                        ArtifactKind::Html => "text/html; charset=utf-8",
                        ArtifactKind::Json => "application/json; charset=utf-8",
                        ArtifactKind::Image => "application/octet-stream",
                        _ => "text/plain; charset=utf-8",
                    };
                    (200, mime, bytes)
                }
                Err(e) => err_resp(404, e.to_string()),
            };
        }

        // POST /api/v1/bundles/:id/revisions
        if req.method == "POST" && parts.len() == 2 && parts[1] == "revisions" {
            let payload: PublishRevisionRequest = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(e) => return err_resp(400, format!("invalid revision payload: {e}")),
            };
            return match add_bundle_revision(&state, bundle_id, payload, &base_url) {
                Ok(Some(detail)) => json_resp(201, &detail),
                Ok(None) => err_resp(404, "bundle not found"),
                Err(e) => err_resp(400, e.to_string()),
            };
        }

        // POST /api/v1/bundles/:id/comments
        if req.method == "POST" && parts.len() == 2 && parts[1] == "comments" {
            let payload: CreateCommentRequest = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(e) => return err_resp(400, format!("invalid comment payload: {e}")),
            };
            return match add_comment(&state, bundle_id, payload) {
                Ok(Some(comment)) => json_resp(201, &comment),
                Ok(None) => err_resp(404, "bundle not found"),
                Err(e) => err_resp(400, e.to_string()),
            };
        }

        // POST /api/v1/bundles/:id/comments/:comment_id/resolve
        if req.method == "POST"
            && parts.len() == 4
            && parts[1] == "comments"
            && parts[3] == "resolve"
        {
            let payload: ResolveCommentRequest = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(e) => return err_resp(400, format!("invalid resolve payload: {e}")),
            };
            return match resolve_comment(&state, bundle_id, parts[2], payload) {
                Ok(Some(comment)) => json_resp(200, &comment),
                Ok(None) => err_resp(404, "bundle or comment not found"),
                Err(e) => err_resp(400, e.to_string()),
            };
        }

        // POST /api/v1/bundles/:id/review
        if req.method == "POST" && parts.len() == 2 && parts[1] == "review" {
            let payload: SubmitReviewRequest = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(e) => return err_resp(400, format!("invalid review payload: {e}")),
            };
            return match submit_review(&state, bundle_id, payload) {
                Ok(Some((review, status))) => json_resp(
                    200,
                    &serde_json::json!({ "review": review, "status": status }),
                ),
                Ok(None) => err_resp(404, "bundle not found"),
                Err(e) => err_resp(400, e.to_string()),
            };
        }

        // POST /api/v1/bundles/:id/ping
        if req.method == "POST" && parts.len() == 2 && parts[1] == "ping" {
            let payload: PingRequest = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(e) => return err_resp(400, format!("invalid ping payload: {e}")),
            };
            let Ok(Some(bundle)) = state.store.load_bundle(bundle_id) else {
                return err_resp(404, "bundle not found");
            };
            let to: Vec<String> = payload.to.iter().map(|h| normalize_handle(h)).collect();
            let msg = WsMessage::PeerPing {
                bundle_id: bundle.id.clone(),
                title: bundle.title.clone(),
                from: normalize_handle(&payload.from),
                to: to.clone(),
                note: payload.note.clone(),
            };
            state.send_to_handles(&to, &msg);
            return json_resp(200, &serde_json::json!({ "ok": true, "sent_to": to }));
        }

        // GET /api/v1/bundles/:id/export/:fmt
        if req.method == "GET" && parts.len() == 3 && parts[1] == "export" {
            return match build_bundle_detail(&state, bundle_id, None, &base_url) {
                Ok(Some(detail)) => {
                    let rendered = crate::capture::export_bundle_text(&detail, parts[2]);
                    json_resp(
                        200,
                        &serde_json::json!({ "format": parts[2], "text": rendered }),
                    )
                }
                Ok(None) => err_resp(404, "bundle not found"),
                Err(e) => err_resp(400, e.to_string()),
            };
        }
    }

    err_resp(404, "endpoint not found")
}

fn process_artifacts(
    store: &ServerStore,
    inputs: Vec<ArtifactInput>,
    repo_root: Option<&str>,
    redact_secrets: bool,
) -> Result<(Vec<ArtifactMeta>, usize)> {
    if inputs.is_empty() {
        bail!("bundle must contain at least one artifact");
    }
    let mut metas = Vec::new();
    let mut total_redacted = 0usize;

    for (idx, input) in inputs.into_iter().enumerate() {
        let mut raw_bytes = decode_base64(&input.content_base64)?;
        let safe_name = safe_filename(&input.name, &format!("artifact-{idx}.txt"));
        let mut sections = Vec::new();

        if input.kind.is_text() {
            let mut text = String::from_utf8_lossy(&raw_bytes).to_string();
            if redact_secrets {
                let (clean, n) = scan_and_redact_secrets(&text, true);
                text = clean;
                total_redacted += n;
            }
            if matches!(input.kind, ArtifactKind::Markdown) {
                text = rewrite_repo_links(&text, repo_root);
                sections = parse_markdown_sections(&text);
            }
            raw_bytes = text.into_bytes();
        }

        let sha = store.put_blob(&raw_bytes)?;
        let art_id = format!("a{}", idx + 1);
        let mime = input.kind.default_mime(&safe_name);

        let mut rendered_svg_id = None;
        if matches!(input.kind, ArtifactKind::Mermaid) {
            let mmd_text = String::from_utf8_lossy(&raw_bytes);
            let svg_text = render_mermaid_to_svg(&mmd_text, &input.label);
            let svg_bytes = svg_text.into_bytes();
            let svg_sha = store.put_blob(&svg_bytes)?;
            let svg_id = format!("a{}-svg", idx + 1);
            rendered_svg_id = Some(svg_id.clone());
            let svg_name = format!(
                "{}.svg",
                safe_name.trim_end_matches(".mmd").trim_end_matches(".mermaid")
            );
            metas.push(ArtifactMeta {
                id: svg_id,
                name: svg_name,
                label: format!("{} (Diagram)", input.label),
                kind: ArtifactKind::Svg,
                mime: "image/svg+xml".into(),
                sha256: svg_sha,
                bytes: svg_bytes.len(),
                primary: Some(false),
                source_path: input.source_path.clone(),
                rendered_svg_id: None,
                sections: Vec::new(),
            });
        }

        metas.push(ArtifactMeta {
            id: art_id,
            name: safe_name,
            label: if input.label.trim().is_empty() {
                format!("Artifact {}", idx + 1)
            } else {
                input.label.trim().to_string()
            },
            kind: input.kind,
            mime,
            sha256: sha,
            bytes: raw_bytes.len(),
            primary: input.primary.or(Some(idx == 0)),
            source_path: input.source_path,
            rendered_svg_id,
            sections,
        });
    }

    Ok((metas, total_redacted))
}

fn create_new_bundle(
    state: &ServerState,
    payload: PublishBundleRequest,
    base_url: &str,
) -> Result<BundleDetailResponse> {
    let title = payload.title.trim();
    if title.is_empty() {
        bail!("title must not be empty");
    }
    let author = normalize_handle(&payload.author);
    let recipients: Vec<String> = payload
        .recipients
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .map(|s| normalize_handle(&s))
        .collect();
    let (artifacts, redacted) = process_artifacts(
        &state.store,
        payload.artifacts,
        payload.context.repo_root.as_deref(),
        payload.redact_secrets,
    )?;

    let now = now_ms();
    let id = random_id("hs", 6);
    let record = BundleRecord {
        id: id.clone(),
        title: title.to_string(),
        summary: payload.summary.trim().to_string(),
        author,
        recipients: recipients.clone(),
        status: BundleStatus::Open,
        latest_rev: 1,
        created_at_ms: now,
        updated_at_ms: now,
        context: payload.context,
        revisions: vec![RevisionSnapshot {
            rev: 1,
            created_at_ms: now,
            note: payload.note,
            artifacts,
            diff_from_prev: None,
        }],
        comments: Vec::new(),
        reviews: BTreeMap::new(),
        redacted_secrets: redacted,
    };

    state.store.save_bundle(&record)?;
    let share_uri = format!("herdr-share://{id}");
    let msg = WsMessage::BundleShared {
        bundle: record.summary_item(),
        share_uri: share_uri.clone(),
    };
    state.send_to_handles(&recipients, &msg);

    build_bundle_detail(state, &id, Some(1), base_url)?
        .context("bundle disappeared right after save")
}

fn add_bundle_revision(
    state: &ServerState,
    bundle_id: &str,
    payload: PublishRevisionRequest,
    base_url: &str,
) -> Result<Option<BundleDetailResponse>> {
    let Some(mut bundle) = state.store.load_bundle(bundle_id)? else {
        return Ok(None);
    };
    if let Some(t) = payload.title.filter(|s| !s.trim().is_empty()) {
        bundle.title = t.trim().to_string();
    }
    if let Some(s) = payload.summary {
        bundle.summary = s.trim().to_string();
    }
    if let Some(ctx) = payload.context {
        bundle.context = ctx;
    }

    let (new_artifacts, redacted) = process_artifacts(
        &state.store,
        payload.artifacts,
        bundle.context.repo_root.as_deref(),
        payload.redact_secrets,
    )?;

    let prev_rev = bundle.latest_rev;
    let next_rev = prev_rev + 1;
    let diff = bundle.revision(Some(prev_rev)).map(|prev| {
        compute_revision_diff(&state.store, prev_rev, next_rev, &prev.artifacts, &new_artifacts)
    });

    let now = now_ms();
    bundle.latest_rev = next_rev;
    bundle.updated_at_ms = now;
    bundle.redacted_secrets += redacted;
    bundle.revisions.push(RevisionSnapshot {
        rev: next_rev,
        created_at_ms: now,
        note: payload.note.clone(),
        artifacts: new_artifacts,
        diff_from_prev: diff,
    });
    state.store.save_bundle(&bundle)?;

    let msg = WsMessage::BundleUpdated {
        bundle: bundle.summary_item(),
        rev: next_rev,
        note: payload.note,
    };
    state.broadcast_all(&msg);

    build_bundle_detail(state, bundle_id, Some(next_rev), base_url)
}

fn compute_revision_diff(
    store: &ServerStore,
    from_rev: u32,
    to_rev: u32,
    old_arts: &[ArtifactMeta],
    new_arts: &[ArtifactMeta],
) -> RevisionDiff {
    let mut diffs = Vec::new();
    let old_by_name: BTreeMap<&str, &ArtifactMeta> =
        old_arts.iter().map(|a| (a.name.as_str(), a)).collect();
    let new_by_name: BTreeMap<&str, &ArtifactMeta> =
        new_arts.iter().map(|a| (a.name.as_str(), a)).collect();

    for (name, new_a) in &new_by_name {
        match old_by_name.get(name) {
            None => diffs.push(ArtifactDiff {
                name: (*name).to_string(),
                status: "added".into(),
                added_lines: 0,
                removed_lines: 0,
                unified: None,
            }),
            Some(old_a) if old_a.sha256 == new_a.sha256 => {
                diffs.push(ArtifactDiff {
                    name: (*name).to_string(),
                    status: "unchanged".into(),
                    added_lines: 0,
                    removed_lines: 0,
                    unified: None,
                });
            }
            Some(old_a) => {
                if old_a.kind.is_text() && new_a.kind.is_text() {
                    let old_t = store
                        .get_blob(&old_a.sha256)
                        .map(|b| String::from_utf8_lossy(&b).to_string())
                        .unwrap_or_default();
                    let new_t = store
                        .get_blob(&new_a.sha256)
                        .map(|b| String::from_utf8_lossy(&b).to_string())
                        .unwrap_or_default();
                    let (added, removed, unified) = compute_text_diff(&old_t, &new_t);
                    diffs.push(ArtifactDiff {
                        name: (*name).to_string(),
                        status: "modified".into(),
                        added_lines: added,
                        removed_lines: removed,
                        unified: if unified.is_empty() { None } else { Some(unified) },
                    });
                } else {
                    diffs.push(ArtifactDiff {
                        name: (*name).to_string(),
                        status: "modified".into(),
                        added_lines: 0,
                        removed_lines: 0,
                        unified: None,
                    });
                }
            }
        }
    }

    for name in old_by_name.keys() {
        if !new_by_name.contains_key(name) {
            diffs.push(ArtifactDiff {
                name: (*name).to_string(),
                status: "removed".into(),
                added_lines: 0,
                removed_lines: 0,
                unified: None,
            });
        }
    }

    RevisionDiff {
        from_rev,
        to_rev,
        artifacts: diffs,
    }
}

fn add_comment(
    state: &ServerState,
    bundle_id: &str,
    payload: CreateCommentRequest,
) -> Result<Option<Comment>> {
    let Some(mut bundle) = state.store.load_bundle(bundle_id)? else {
        return Ok(None);
    };
    let body = payload.body.trim();
    if body.is_empty() {
        bail!("comment body must not be empty");
    }
    let now = now_ms();
    let comment = Comment {
        id: random_id("c", 6),
        rev: payload.rev.unwrap_or(bundle.latest_rev),
        author: normalize_handle(&payload.author),
        body: body.to_string(),
        anchor: payload.anchor,
        created_at_ms: now,
        resolved: false,
        resolved_by: None,
        resolved_at_ms: None,
        parent_id: payload.parent_id,
    };
    bundle.comments.push(comment.clone());
    bundle.updated_at_ms = now;
    state.store.save_bundle(&bundle)?;

    state.broadcast_all(&WsMessage::CommentAdded {
        bundle_id: bundle.id.clone(),
        comment: comment.clone(),
    });
    Ok(Some(comment))
}

fn resolve_comment(
    state: &ServerState,
    bundle_id: &str,
    comment_id: &str,
    payload: ResolveCommentRequest,
) -> Result<Option<Comment>> {
    let Some(mut bundle) = state.store.load_bundle(bundle_id)? else {
        return Ok(None);
    };
    let by = normalize_handle(&payload.author);
    let now = now_ms();
    let Some(c) = bundle.comments.iter_mut().find(|c| c.id == comment_id) else {
        return Ok(None);
    };
    c.resolved = payload.resolved;
    c.resolved_by = if payload.resolved { Some(by.clone()) } else { None };
    c.resolved_at_ms = if payload.resolved { Some(now) } else { None };
    let updated = c.clone();
    bundle.updated_at_ms = now;
    state.store.save_bundle(&bundle)?;

    state.broadcast_all(&WsMessage::CommentResolved {
        bundle_id: bundle.id.clone(),
        comment_id: updated.id.clone(),
        resolved: updated.resolved,
        by,
    });
    Ok(Some(updated))
}

fn submit_review(
    state: &ServerState,
    bundle_id: &str,
    payload: SubmitReviewRequest,
) -> Result<Option<(ReviewRecord, BundleStatus)>> {
    let Some(mut bundle) = state.store.load_bundle(bundle_id)? else {
        return Ok(None);
    };
    let author = normalize_handle(&payload.author);
    let now = now_ms();
    let record = ReviewRecord {
        author: author.clone(),
        rev: payload.rev.unwrap_or(bundle.latest_rev),
        state: payload.state,
        note: payload.note.filter(|s| !s.trim().is_empty()),
        updated_at_ms: now,
    };
    bundle.reviews.insert(author, record.clone());
    bundle.recompute_status();
    bundle.updated_at_ms = now;
    let status = bundle.status.clone();
    state.store.save_bundle(&bundle)?;

    state.broadcast_all(&WsMessage::ReviewUpdated {
        bundle_id: bundle.id.clone(),
        review: record.clone(),
        status: status.clone(),
    });
    Ok(Some((record, status)))
}

fn build_bundle_detail(
    state: &ServerState,
    bundle_id: &str,
    rev: Option<u32>,
    base_url: &str,
) -> Result<Option<BundleDetailResponse>> {
    let Some(bundle) = state.store.load_bundle(bundle_id)? else {
        return Ok(None);
    };
    let Some(snap) = bundle.revision(rev) else {
        return Ok(None);
    };
    let mut artifacts = Vec::with_capacity(snap.artifacts.len());
    for meta in &snap.artifacts {
        let bytes = state.store.get_blob(&meta.sha256).unwrap_or_default();
        let (text, content_base64) = if meta.kind.is_text() {
            (
                Some(String::from_utf8_lossy(&bytes).to_string()),
                Some(encode_base64(&bytes)),
            )
        } else {
            (None, Some(encode_base64(&bytes)))
        };
        artifacts.push(ArtifactInline {
            meta: meta.clone(),
            text,
            content_base64,
            local_path: None,
        });
    }

    let rev_num = snap.rev;
    let peers_in_room = state.peers_in_room(&bundle.id);
    let share_uri = format!("herdr-share://{}", bundle.id);
    let web_url = format!("{base_url}/view/{}", bundle.id);

    Ok(Some(BundleDetailResponse {
        bundle,
        rev: rev_num,
        artifacts,
        peers_in_room,
        share_uri,
        web_url,
    }))
}

async fn handle_websocket(
    stream: PrefixedStream,
    remote_addr: SocketAddr,
    query: HashMap<String, String>,
    state: Arc<ServerState>,
) -> Result<()> {
    let ws_stream = tokio_tungstenite::accept_async(stream).await?;
    let (mut sink, mut source) = ws_stream.split();

    let peer_id = random_id("p", 6);
    let handle = normalize_handle(query.get("handle").map(|s| s.as_str()).unwrap_or("anon"));
    let machine = query
        .get("machine")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "herdr".to_string());
    let now = now_ms();
    let observed_addr = remote_addr.to_string();

    let (tx, mut rx) = mpsc::unbounded_channel::<WsMessage>();
    let info = PeerInfo {
        peer_id: peer_id.clone(),
        handle: handle.clone(),
        machine,
        observed_addr: observed_addr.clone(),
        direct_addrs: Vec::new(),
        connected_at_ms: now,
        last_seen_ms: now,
        focus: None,
    };

    state.peers.insert(
        peer_id.clone(),
        ConnectedPeer {
            info,
            tx: tx.clone(),
            rooms: std::collections::HashSet::new(),
        },
    );

    let peers_snapshot = state.list_peers();
    let _ = tx.send(WsMessage::Welcome {
        peer_id: peer_id.clone(),
        handle: handle.clone(),
        observed_addr,
        server_time_ms: now,
        peers: peers_snapshot.clone(),
    });
    state.broadcast_all(&WsMessage::PeersUpdated {
        peers: peers_snapshot,
    });

    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let Ok(json) = serde_json::to_string(&msg) {
                if sink.send(Message::Text(json.into())).await.is_err() {
                    break;
                }
            }
        }
    });

    while let Some(frame) = source.next().await {
        let Ok(msg) = frame else { break };
        match msg {
            Message::Text(text) => {
                if let Ok(incoming) = serde_json::from_str::<WsMessage>(text.as_str()) {
                    handle_ws_message(&state, &peer_id, &handle, incoming);
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    state.peers.remove(&peer_id);
    writer.abort();
    state.broadcast_all(&WsMessage::PeersUpdated {
        peers: state.list_peers(),
    });
    Ok(())
}

fn handle_ws_message(state: &ServerState, peer_id: &str, handle: &str, msg: WsMessage) {
    match msg {
        WsMessage::Announce { direct_addrs } => {
            if let Some(mut p) = state.peers.get_mut(peer_id) {
                p.info.direct_addrs = direct_addrs;
                p.info.last_seen_ms = now_ms();
            }
            state.broadcast_all(&WsMessage::PeersUpdated {
                peers: state.list_peers(),
            });
        }
        WsMessage::RoomJoin { bundle_id } => {
            if let Some(mut p) = state.peers.get_mut(peer_id) {
                p.rooms.insert(bundle_id.clone());
                p.info.last_seen_ms = now_ms();
                p.info.focus = Some(PeerFocus {
                    bundle_id: bundle_id.clone(),
                    artifact_id: None,
                    section_id: None,
                    line: None,
                });
            }
            state.broadcast_all(&WsMessage::PeersUpdated {
                peers: state.list_peers(),
            });
        }
        WsMessage::RoomLeave { bundle_id } => {
            if let Some(mut p) = state.peers.get_mut(peer_id) {
                p.rooms.remove(&bundle_id);
                if p.info.focus.as_ref().map(|f| f.bundle_id.as_str()) == Some(bundle_id.as_str()) {
                    p.info.focus = None;
                }
            }
            state.broadcast_all(&WsMessage::PeersUpdated {
                peers: state.list_peers(),
            });
        }
        WsMessage::PresenceFocus {
            bundle_id,
            artifact_id,
            section_id,
            line,
            ..
        } => {
            if let Some(mut p) = state.peers.get_mut(peer_id) {
                p.rooms.insert(bundle_id.clone());
                p.info.last_seen_ms = now_ms();
                p.info.focus = Some(PeerFocus {
                    bundle_id: bundle_id.clone(),
                    artifact_id: artifact_id.clone(),
                    section_id: section_id.clone(),
                    line,
                });
            }
            let relay = WsMessage::PresenceFocus {
                bundle_id: bundle_id.clone(),
                peer_id: Some(peer_id.to_string()),
                handle: Some(handle.to_string()),
                artifact_id,
                section_id,
                line,
            };
            state.broadcast_room(&bundle_id, &relay, Some(peer_id));
        }
        WsMessage::AgentStream {
            bundle_id,
            stage,
            text,
            ts_ms,
            ..
        } => {
            let relay = WsMessage::AgentStream {
                bundle_id: bundle_id.clone(),
                handle: Some(handle.to_string()),
                stage,
                text,
                ts_ms: if ts_ms == 0 { now_ms() } else { ts_ms },
            };
            state.broadcast_room(&bundle_id, &relay, Some(peer_id));
        }
        WsMessage::Signal {
            to,
            kind,
            payload,
            ..
        } => {
            // Relay signaling message either by exact peer_id or by @handle
            let relayed = WsMessage::Signal {
                to: to.clone(),
                from: Some(handle.to_string()),
                from_peer_id: Some(peer_id.to_string()),
                kind,
                payload,
            };
            if let Some(target) = state.peers.get(&to) {
                let _ = target.tx.send(relayed);
            } else {
                let norm = normalize_handle(&to);
                for entry in state.peers.iter() {
                    if entry.value().info.handle == norm && entry.key() != peer_id {
                        let _ = entry.value().tx.send(relayed.clone());
                    }
                }
            }
        }
        WsMessage::Ping => {
            if let Some(mut p) = state.peers.get_mut(peer_id) {
                p.info.last_seen_ms = now_ms();
                let _ = p.tx.send(WsMessage::Pong {
                    server_time_ms: now_ms(),
                });
            }
        }
        _ => {}
    }
}

fn split_target(raw: &str) -> (String, HashMap<String, String>) {
    let mut query = HashMap::new();
    let (path, qs) = match raw.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw, None),
    };
    if let Some(qs) = qs {
        for pair in qs.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            query.insert(url_decode(k), url_decode(v));
        }
    }
    (path.to_string(), query)
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn html_esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_web_index(bundles: &[BundleRecord], peers: &[PeerInfo], base_url: &str) -> String {
    let mut rows = String::new();
    for b in bundles {
        let jira = b
            .context
            .jira_key
            .as_deref()
            .map(|k| format!("<span class='badge'>{k}</span>"))
            .unwrap_or_default();
        rows.push_str(&format!(
            "<a class='card' href='/view/{id}'>\
               <div class='row'><strong>{title}</strong><span class='badge'>{status:?} · v{rev}</span></div>\
               <div class='meta'>{author} {jira} · {arts} artifacts · {open} open comments · <code>herdr-share open {id}</code></div>\
             </a>",
            id = html_esc(&b.id),
            title = html_esc(&b.title),
            status = b.status,
            rev = b.latest_rev,
            author = html_esc(&b.author),
            arts = b.revision(None).map(|r| r.artifacts.len()).unwrap_or(0),
            open = b.unresolved_count(),
        ));
    }
    if rows.is_empty() {
        rows.push_str("<div class='empty'>No shared bundles yet. Run <code>herdr-share demo</code> or share from Herdr.</div>");
    }
    let peer_badges: String = peers
        .iter()
        .map(|p| format!("<span class='peer'>● {} ({})</span>", html_esc(&p.handle), html_esc(&p.machine)))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>herdr-share</title>
<style>
  body {{ font-family: ui-sans-serif, system-ui, sans-serif; background:#13151a; color:#e6e9ef; margin:0; padding:32px; }}
  .wrap {{ max-width:920px; margin:0 auto; }}
  h1 {{ margin:0 0 6px; font-size:22px; }}
  .sub {{ color:#949ba8; font-size:13px; margin-bottom:20px; }}
  .peers {{ margin-bottom:20px; display:flex; gap:8px; flex-wrap:wrap; }}
  .peer {{ background:#1d222c; border:1px solid #2e3440; padding:4px 10px; border-radius:999px; font-size:12px; color:#73d29b; }}
  .card {{ display:block; text-decoration:none; color:inherit; background:#1a1d24; border:1px solid #2a2f3a; border-radius:10px; padding:14px 16px; margin-bottom:10px; }}
  .card:hover {{ border-color:#7aa2f7; background:#1f232c; }}
  .row {{ display:flex; justify-content:space-between; align-items:center; gap:12px; margin-bottom:6px; }}
  .meta {{ color:#9aa4b8; font-size:12px; }}
  .badge {{ background:#252a36; border:1px solid #353c4d; border-radius:6px; padding:2px 8px; font-size:11px; color:#a9b1d6; }}
  code {{ background:#111318; padding:2px 6px; border-radius:4px; color:#8ab4f8; }}
  .empty {{ padding:28px; border:1px dashed #2e3440; border-radius:10px; color:#9aa4b8; text-align:center; }}
</style></head>
<body><div class="wrap">
  <h1>herdr-share Relay</h1>
  <div class="sub">Server: <code>{base}</code> · Web fallback for Herdr multi-artifact plan reviews</div>
  <div class="peers">{peers}</div>
  {rows}
</div></body></html>"##,
        base = html_esc(base_url),
        peers = if peer_badges.is_empty() {
            "<span class='meta'>No live Herdr peers connected right now</span>".to_string()
        } else {
            peer_badges
        },
        rows = rows
    )
}

fn render_web_bundle(detail: &BundleDetailResponse) -> String {
    let b = &detail.bundle;
    let mut tabs = String::new();
    let mut panels = String::new();
    for (idx, a) in detail.artifacts.iter().enumerate() {
        let active = if idx == 0 { "active" } else { "" };
        tabs.push_str(&format!(
            "<button class='tab {active}' onclick='showTab({idx})'>{label} <small>{kind:?}</small></button>",
            label = html_esc(&a.meta.label),
            kind = a.meta.kind
        ));
        let body = match a.meta.kind {
            ArtifactKind::Svg => a.text.clone().unwrap_or_default(),
            ArtifactKind::Image => format!(
                "<img style='max-width:100%;border-radius:8px' src='/api/v1/bundles/{}/artifacts/{}?rev={}'/>",
                html_esc(&b.id),
                html_esc(&a.meta.id),
                detail.rev
            ),
            ArtifactKind::Html => format!(
                "<p class='meta'>HTML artifact ({} bytes). <a style='color:#7aa2f7' target='_blank' href='/api/v1/bundles/{}/artifacts/{}?rev={}'>Open raw HTML</a></p>",
                a.meta.bytes,
                html_esc(&b.id),
                html_esc(&a.meta.id),
                detail.rev
            ),
            _ => format!("<pre class='code'>{}</pre>", html_esc(a.text.as_deref().unwrap_or(""))),
        };
        panels.push_str(&format!(
            "<div class='panel {active}' id='panel-{idx}'>{body}</div>"
        ));
    }

    let mut comments_html = String::new();
    for c in &b.comments {
        let state = if c.resolved { "resolved" } else { "open" };
        let loc = c
            .anchor
            .section_id
            .as_deref()
            .map(|s| format!("§ {s}"))
            .or_else(|| c.anchor.line.map(|l| format!("L{l}")))
            .unwrap_or_else(|| "general".into());
        comments_html.push_str(&format!(
            "<div class='comment {state}'><div class='cmeta'><strong>{}</strong> · {} · {}</div><div>{}</div></div>",
            html_esc(&c.author),
            html_esc(&loc),
            state,
            html_esc(&c.body)
        ));
    }
    if comments_html.is_empty() {
        comments_html.push_str("<div class='meta'>No comments yet.</div>");
    }

    format!(
        r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>{title} · herdr-share</title>
<style>
  body {{ font-family: ui-sans-serif, system-ui, sans-serif; background:#13151a; color:#e6e9ef; margin:0; padding:24px; }}
  .wrap {{ max-width:1180px; margin:0 auto; display:grid; grid-template-columns:1fr 320px; gap:18px; }}
  .top {{ grid-column:1 / -1; background:#1a1d24; border:1px solid #2a2f3a; border-radius:10px; padding:16px; }}
  .main, .rail {{ background:#1a1d24; border:1px solid #2a2f3a; border-radius:10px; padding:16px; min-width:0; }}
  .tabs {{ display:flex; gap:6px; flex-wrap:wrap; margin-bottom:14px; border-bottom:1px solid #2a2f3a; padding-bottom:10px; }}
  .tab {{ background:#222630; color:#cfd5e2; border:1px solid #323846; border-radius:6px; padding:6px 10px; cursor:pointer; font-size:12px; }}
  .tab.active {{ background:#2b3550; border-color:#7aa2f7; color:#fff; }}
  .panel {{ display:none; }} .panel.active {{ display:block; }}
  pre.code {{ background:#111318; padding:14px; border-radius:8px; overflow:auto; font-size:12.5px; line-height:1.5; white-space:pre-wrap; }}
  .meta {{ color:#9aa4b8; font-size:12px; }}
  code {{ background:#111318; padding:2px 6px; border-radius:4px; color:#8ab4f8; }}
  .comment {{ border:1px solid #2a2f3a; border-radius:8px; padding:10px; margin-bottom:8px; background:#151820; font-size:13px; }}
  .comment.resolved {{ opacity:0.6; }}
  .cmeta {{ font-size:11.5px; color:#9aa4b8; margin-bottom:4px; }}
</style></head>
<body><div class="wrap">
  <div class="top">
    <div style="display:flex;justify-content:space-between;align-items:center;gap:12px">
      <h2 style="margin:0">{title}</h2>
      <code>herdr-share open {id}</code>
    </div>
    <p class="meta" style="margin:8px 0 0">{author} · v{rev} · {status:?} {jira} · {summary}</p>
  </div>
  <div class="main">
    <div class="tabs">{tabs}</div>
    {panels}
  </div>
  <div class="rail">
    <h3 style="margin-top:0;font-size:14px">Review Threads ({ccount})</h3>
    {comments}
  </div>
</div>
<script>
function showTab(i) {{
  document.querySelectorAll('.tab').forEach((el, idx) => el.classList.toggle('active', idx === i));
  document.querySelectorAll('.panel').forEach((el, idx) => el.classList.toggle('active', idx === i));
}}
</script>
</body></html>"##,
        title = html_esc(&b.title),
        id = html_esc(&b.id),
        author = html_esc(&b.author),
        rev = detail.rev,
        status = b.status,
        jira = b
            .context
            .jira_key
            .as_deref()
            .map(|k| format!("· {k}"))
            .unwrap_or_default(),
        summary = html_esc(&b.summary),
        tabs = tabs,
        panels = panels,
        ccount = b.comments.len(),
        comments = comments_html,
    )
}
