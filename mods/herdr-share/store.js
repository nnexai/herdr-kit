import { exec, checking, notify, playSound, setShared, spaces, focused, knownAgents, run } from 'herdr';
import { WebSocket } from 'websocket';
import { BINARY, DATA_DIR, MOD_NAME } from './runtime.js';
import {
  cleanBundleId,
  buildWsUrl,
  buildForkAgentPrompt,
  parseRepoUri,
  gitlabPermalink,
  artifactDisplayOrder,
  resolveForkAgentArgv,
  splitMarkdownBlocks,
  resolveInlineImageArtifact,
} from './model.js';
import {
  stageArtifactMedia,
  stageInlineMermaid,
  stageInlineSvg,
  stageInlineImageSrc,
  cleanupAllPreviews,
} from './preview.js';

export const SHARED_STATUS_KEY = 'herdr-share.status.v1';

const baseArgs = () => (DATA_DIR ? ['--data-dir', DATA_DIR] : []);

async function runCliJson(args, timeout = 30000) {
  if (checking()) return null;
  const res = await exec(BINARY, [...baseArgs(), ...args, '--json'], { timeout });
  const raw = (res.stdout || '').trim();
  let parsed = null;
  if (raw) {
    try { parsed = JSON.parse(raw); } catch { parsed = null; }
  }
  if (res.code !== 0) {
    const msg = parsed?.error?.message || res.stderr?.trim() || raw || `herdr-share exited ${res.code}`;
    throw new Error(msg);
  }
  return parsed;
}

export class ShareStore {
  constructor() {
    this.config = { server_url: 'http://127.0.0.1:8787', handle: '@dev', token: null, machine: 'herdr', preferred_agent: null };
    this.knownAgentsList = [];
    this.online = false;
    this.wsConnected = false;
    this.ws = null;
    this.selfPeerId = null;
    this.observedAddr = null;
    this.error = '';
    this.notice = '';
    this.noticeUntil = 0;

    this.bundles = [];
    this.peers = [];
    this.unreadIds = new Set();

    this.activeBundleId = null;
    this.activeRev = null;
    this.detail = null; // BundleDetailResponse
    this.activeArtifactId = null;
    this.mediaPaths = new Map(); // artifactId -> { relPath, absPath, width, height, isRaster }
    this.inlineMedia = new Map(); // inlineBlockKey -> { relPath, absPath, width, height, isRaster }
    this.showRevDiff = false;
    this.followAuthor = false;
    this.roomFocusByPeer = new Map(); // peer_id -> { handle, artifact_id, section_id, line }

    this.capture = null;
    this.selectedCandidates = new Set();
    this.selectedRecipients = new Set();

    this.loading = false;
    this.busy = false;
    this.closed = false;
    this.joinedRoom = null;
  }

  flash(message, ms = 4500) {
    this.notice = message;
    this.noticeUntil = Date.now() + ms;
  }

  currentNotice() {
    return this.notice && Date.now() < this.noticeUntil ? this.notice : '';
  }

  publishSharedSummary() {
    setShared(SHARED_STATUS_KEY, {
      schema_version: 1,
      mod: MOD_NAME,
      online: this.online,
      wsConnected: this.wsConnected,
      server_url: this.config.server_url,
      handle: this.config.handle,
      peers_online: this.peers.length,
      bundle_count: this.bundles.length,
      unread_count: this.unreadIds.size,
      recent: this.bundles.slice(0, 5),
      peers: this.peers.slice(0, 8),
    });
  }

  async loadConfig() {
    if (checking()) return;
    try {
      const cfg = await runCliJson(['config']);
      if (cfg && typeof cfg === 'object') this.config = cfg;
    } catch { /* keep defaults */ }
    try {
      const list = await knownAgents();
      if (Array.isArray(list)) this.knownAgentsList = list;
    } catch { /* optional */ }
  }

  async saveConfig(cx, { server_url, handle, token, preferred_agent }) {
    const args = ['config'];
    if (server_url) args.push('--set-server', server_url.trim());
    if (handle) args.push('--set-handle', handle.trim());
    if (token === '') args.push('--clear-token');
    else if (token) args.push('--set-token', token.trim());
    if (preferred_agent === '') args.push('--clear-agent');
    else if (preferred_agent) args.push('--set-agent', preferred_agent.trim());
    const cfg = await runCliJson(args);
    if (cfg) this.config = cfg;
    this.disconnectWs();
    this.flash(`Saved settings (${this.config.handle}${this.config.preferred_agent ? ` · fork: ${this.config.preferred_agent}` : ''})`);
    cx?.notify?.();
    await this.refreshAll(cx);
    this.connectWs(cx);
  }

  async refreshAll(cx) {
    if (checking() || this.closed) return;
    this.loading = true;
    try {
      await this.loadConfig();
      const [bundles, peers] = await Promise.all([
        runCliJson(['list'], 15000),
        runCliJson(['peers'], 10000).catch(() => []),
      ]);
      this.bundles = Array.isArray(bundles) ? bundles : [];
      this.peers = Array.isArray(peers) ? peers : [];
      this.online = true;
      this.error = '';
    } catch (err) {
      this.online = false;
      this.error = String(err?.message || err);
    } finally {
      this.loading = false;
      this.publishSharedSummary();
      cx?.notify?.();
    }
  }

  async openBundle(cx, bundleId, { rev = null, keepArtifact = false, initialArtifact = null } = {}) {
    const clean = cleanBundleId(bundleId);
    if (!clean || checking()) return null;
    this.loading = true;
    this.error = '';
    cx?.notify?.();
    try {
      const args = ['fetch', clean];
      if (rev != null) args.push('--rev', String(rev));
      const detail = await runCliJson(args, 25000);
      if (!detail?.bundle) throw new Error(`Bundle ${clean} not found`);

      this.activeBundleId = detail.bundle.id;
      this.activeRev = detail.rev;
      this.detail = detail;
      this.unreadIds.delete(detail.bundle.id);
      this.showRevDiff = false;

      const ordered = artifactDisplayOrder(detail.artifacts || []);
      const wanted = initialArtifact && ordered.find(a => a.meta.id === initialArtifact || a.meta.kind === initialArtifact);
      if (wanted) {
        this.activeArtifactId = wanted.meta.id;
      } else {
        const stillExists = keepArtifact && ordered.some(a => a.meta.id === this.activeArtifactId);
        if (!stillExists) {
          this.activeArtifactId = ordered[0]?.meta?.id || null;
        }
      }

      // Stage SVG / Image media into preview folder for native GPUI rendering
      this.mediaPaths.clear();
      this.inlineMedia.clear();
      for (const art of detail.artifacts || []) {
        if (art.meta.kind === 'svg' || art.meta.kind === 'image') {
          const rel = await stageArtifactMedia(detail.bundle.id, detail.rev, art);
          if (rel) this.mediaPaths.set(art.meta.id, rel);
        }
      }

      // Pre-stage inline Markdown diagrams (```mermaid```, ```svg```, and local/data images) in parallel
      const activeSpace = spaces().find(sp => sp.active);
      const repoRoot = activeSpace?.folder || detail.bundle.context?.repo_root || null;
      const inlineJobs = [];
      const seenInline = new Set();
      for (const art of detail.artifacts || []) {
        if (art.meta.kind !== 'markdown' || !art.text) continue;
        for (const blk of splitMarkdownBlocks(art.text)) {
          if (blk.type === 'mermaid' && !seenInline.has(blk.key)) {
            seenInline.add(blk.key);
            inlineJobs.push(stageInlineMermaid(blk.key, blk.source).then(m => { if (m) this.inlineMedia.set(blk.key, m); }));
          } else if (blk.type === 'svg' && !seenInline.has(blk.key)) {
            seenInline.add(blk.key);
            inlineJobs.push(stageInlineSvg(blk.key, blk.source).then(m => { if (m) this.inlineMedia.set(blk.key, m); }));
          } else if (blk.type === 'image' && !seenInline.has(blk.key)) {
            seenInline.add(blk.key);
            const matchedArtId = resolveInlineImageArtifact(blk.src, detail.artifacts || []);
            if (matchedArtId && this.mediaPaths.has(matchedArtId)) {
              this.inlineMedia.set(blk.key, { ...this.mediaPaths.get(matchedArtId), artifactId: matchedArtId });
            } else {
              inlineJobs.push(stageInlineImageSrc(blk.key, blk.src, { repoRoot }).then(m => { if (m) this.inlineMedia.set(blk.key, m); }));
            }
          }
        }
      }
      if (inlineJobs.length) {
        await Promise.all(inlineJobs);
      }

      this.joinRoom(detail.bundle.id);
      this.sendFocus(detail.bundle.id, this.activeArtifactId, null, null);
      this.publishSharedSummary();
      return detail;
    } catch (err) {
      this.error = String(err?.message || err);
      return null;
    } finally {
      this.loading = false;
      cx?.notify?.();
    }
  }

  selectArtifact(cx, artifactId, sectionId = null) {
    this.activeArtifactId = artifactId;
    this.showRevDiff = false;
    if (this.activeBundleId) {
      this.sendFocus(this.activeBundleId, artifactId, sectionId, null);
    }
    cx?.notify?.();
  }

  async postComment(cx, { body, artifactId, sectionId, line, quote, parentId = null }) {
    if (!this.activeBundleId || !String(body || '').trim()) return false;
    this.busy = true;
    cx?.notify?.();
    try {
      const args = ['comment', this.activeBundleId, '--body', body.trim()];
      if (artifactId) args.push('--artifact', artifactId);
      if (sectionId) args.push('--section', sectionId);
      if (line != null) args.push('--line', String(line));
      if (quote) args.push('--quote', quote);
      if (parentId) args.push('--parent', parentId);
      await runCliJson(args);
      await this.openBundle(cx, this.activeBundleId, { rev: this.activeRev, keepArtifact: true });
      this.flash(parentId ? 'Reply posted' : 'Comment posted');
      return true;
    } catch (err) {
      this.error = String(err?.message || err);
      return false;
    } finally {
      this.busy = false;
      cx?.notify?.();
    }
  }

  async toggleResolve(cx, comment) {
    if (!this.activeBundleId || !comment?.id) return;
    this.busy = true;
    cx?.notify?.();
    try {
      const args = ['resolve', this.activeBundleId, comment.id];
      if (comment.resolved) args.push('--reopen');
      await runCliJson(args);
      await this.openBundle(cx, this.activeBundleId, { rev: this.activeRev, keepArtifact: true });
    } catch (err) {
      this.error = String(err?.message || err);
    } finally {
      this.busy = false;
      cx?.notify?.();
    }
  }

  async submitReview(cx, decision, note = '') {
    if (!this.activeBundleId) return;
    this.busy = true;
    cx?.notify?.();
    try {
      const args = ['review', this.activeBundleId, '--decision', decision];
      if (note.trim()) args.push('--note', note.trim());
      await runCliJson(args);
      this.flash(decision === 'approve' ? 'Approved plan' : 'Requested changes');
      await this.openBundle(cx, this.activeBundleId, { rev: this.activeRev, keepArtifact: true });
      await this.refreshAll(cx);
    } catch (err) {
      this.error = String(err?.message || err);
    } finally {
      this.busy = false;
      cx?.notify?.();
    }
  }

  async sendFeedbackToAgent(cx, targetTerminal = null, { allComments = false } = {}) {
    if (!this.activeBundleId) return;
    const foc = focused();
    const term = targetTerminal || this.detail?.bundle?.context?.source_terminal || foc?.terminal || null;
    if (!term) {
      this.error = 'No target agent terminal selected.';
      cx?.notify?.();
      return;
    }
    this.busy = true;
    cx?.notify?.();
    try {
      const args = ['send-to-agent', this.activeBundleId, '--terminal', term];
      if (allComments) args.push('--all-comments');
      await runCliJson(args);
      this.flash(`Sent ${allComments ? 'all' : 'open'} feedback → ${term}`);
      run('agent.focus', { terminal: term });
    } catch (err) {
      this.error = String(err?.message || err);
    } finally {
      this.busy = false;
      cx?.notify?.();
    }
  }

  async forkToMyAgent(cx) {
    if (!this.detail?.bundle) return;
    try {
      const prompt = buildForkAgentPrompt(this.detail);
      const activeSpace = spaces().find(s => s.active);
      const folder = activeSpace?.folder || this.detail.bundle.context?.repo_root || undefined;
      if (!this.knownAgentsList.length) {
        try {
          const list = await knownAgents();
          if (Array.isArray(list)) this.knownAgentsList = list;
        } catch { /* ignore */ }
      }
      const resolved = resolveForkAgentArgv(this.config.preferred_agent, this.knownAgentsList);
      const tabArgs = {
        name: `Probe: ${this.detail.bundle.id}`,
        task: prompt,
      };
      if (folder) tabArgs.folder = folder;
      if (resolved.argv) tabArgs.argv = resolved.argv;
      run('tab.new', tabArgs);
      this.flash(`Spawned ${resolved.label} tab seeded with plan artifacts`);
    } catch (err) {
      this.error = String(err?.message || err);
    }
    cx?.notify?.();
  }

  async exportAndCopy(cx, format) {
    if (!this.activeBundleId) return;
    try {
      const res = await runCliJson(['export', this.activeBundleId, '--format', format]);
      if (res?.text) {
        await this.copyToClipboard(res.text);
        this.flash(`Copied ${format.toUpperCase()} summary to clipboard`);
      }
    } catch (err) {
      this.error = String(err?.message || err);
    }
    cx?.notify?.();
  }

  async openHtmlArtifact(cx, artifact) {
    if (!artifact?.local_path) {
      this.error = 'Artifact is not cached locally yet.';
      cx?.notify?.();
      return;
    }
    this.flash(`Launching local browser preview for ${artifact.meta.label}…`);
    cx?.notify?.();
    // Fire-and-forget short-lived loopback server
    exec(BINARY, [...baseArgs(), 'preview-html', artifact.local_path, '--timeout-secs', '90'], { timeout: 95000 })
      .catch(() => {});
  }

  async openRepoLink(cx, url) {
    const parsed = parseRepoUri(url);
    if (!parsed) {
      // External http(s) link
      if (url.startsWith('http://') || url.startsWith('https://')) {
        const opener = process?.platform === 'darwin' ? 'open' : 'xdg-open';
        exec(opener, [url]).catch(() => {});
      }
      return;
    }
    // Try active space's local checkout first, else fall back to GitLab permalink
    const activeSpace = spaces().find(s => s.active);
    const localRoot = activeSpace?.folder || this.detail?.bundle?.context?.repo_root;
    if (localRoot) {
      const candidate = `${localRoot.replace(/\/+$/, '')}/${parsed.relPath}`;
      try {
        const check = await exec('test', ['-f', candidate]);
        if (check.code === 0) {
          const loc = parsed.startLine ? `${candidate}:${parsed.startLine}` : candidate;
          await this.copyToClipboard(loc);
          this.flash(`Local file copied (${parsed.relPath}${parsed.startLine ? `:${parsed.startLine}` : ''})`);
          cx?.notify?.();
          return;
        }
      } catch { /* fall through */ }
    }
    const gl = gitlabPermalink(this.detail?.bundle?.context, parsed);
    if (gl) {
      const opener = process?.platform === 'darwin' ? 'open' : 'xdg-open';
      exec(opener, [gl]).catch(() => {});
      this.flash(`Opened GitLab permalink: ${parsed.relPath}`);
    } else {
      await this.copyToClipboard(parsed.relPath);
      this.flash(`Copied path: ${parsed.relPath}`);
    }
    cx?.notify?.();
  }

  async loadCapture(cx) {
    if (checking()) return;
    this.loading = true;
    this.error = '';
    cx?.notify?.();
    try {
      const foc = focused();
      const activeSpace = spaces().find(s => s.active);
      const cwd = foc?.cwd || activeSpace?.folder || null;
      const args = ['capture'];
      if (cwd) args.push('--cwd', cwd);
      if (foc?.terminal) args.push('--terminal', foc.terminal);
      const report = await runCliJson(args, 15000);
      this.capture = report;
      this.selectedCandidates = new Set();
      for (const [idx, c] of (report?.candidates || []).entries()) {
        if (c.selected_by_default) this.selectedCandidates.add(idx);
      }
    } catch (err) {
      this.error = String(err?.message || err);
    } finally {
      this.loading = false;
      cx?.notify?.();
    }
  }

  async publishFromComposer(cx, { title, summary, jira, extraFile, recipientsText, updateBundleId }) {
    if (checking()) return null;
    this.busy = true;
    this.error = '';
    cx?.notify?.();
    try {
      const args = ['publish', '--title', title.trim() || this.capture?.suggested_title || 'Shared Plan'];
      if (summary.trim()) args.push('--summary', summary.trim());
      if (jira.trim()) args.push('--jira', jira.trim());
      if (this.capture?.cwd) args.push('--cwd', this.capture.cwd);
      const foc = focused();
      if (foc?.terminal) args.push('--terminal', foc.terminal);

      let includeGitDiff = false;
      for (const idx of this.selectedCandidates) {
        const c = this.capture?.candidates?.[idx];
        if (!c) continue;
        if (c.source === 'git_diff') includeGitDiff = true;
        else if (c.path) args.push('--file', c.path);
      }
      if (includeGitDiff) args.push('--git-diff');
      if (extraFile.trim()) args.push('--file', extraFile.trim());

      const recipients = new Set([...this.selectedRecipients]);
      for (const token of String(recipientsText || '').split(/[\s,]+/)) {
        if (token.trim()) recipients.add(token.trim());
      }
      for (const r of recipients) args.push('--to', r);
      if (updateBundleId && updateBundleId.trim()) {
        args.push('--update', cleanBundleId(updateBundleId));
      }

      const detail = await runCliJson(args, 30000);
      if (detail?.bundle?.id) {
        await this.copyToClipboard(detail.share_uri || `herdr-share://${detail.bundle.id}`);
        this.flash(`Published ${detail.bundle.id} (v${detail.rev}) · URI copied!`);
        await this.refreshAll(cx);
        await this.openBundle(cx, detail.bundle.id);
        return detail;
      }
      return null;
    } catch (err) {
      this.error = String(err?.message || err);
      return null;
    } finally {
      this.busy = false;
      cx?.notify?.();
    }
  }

  async seedDemo(cx) {
    this.busy = true;
    this.error = '';
    cx?.notify?.();
    try {
      const detail = await runCliJson(['demo'], 20000);
      if (detail?.bundle?.id) {
        this.flash(`Created demo bundle ${detail.bundle.id}`);
        await this.refreshAll(cx);
        await this.openBundle(cx, detail.bundle.id);
      }
    } catch (err) {
      this.error = String(err?.message || err);
    } finally {
      this.busy = false;
      cx?.notify?.();
    }
  }

  async pingPeer(cx, handle) {
    if (!this.activeBundleId || !handle) return;
    try {
      await runCliJson(['ping', this.activeBundleId, '--to', handle, '--note', 'Join me for a quick plan review']);
      this.flash(`Pinged ${handle}`);
    } catch (err) {
      this.error = String(err?.message || err);
    }
    cx?.notify?.();
  }

  async copyToClipboard(text) {
    try {
      const cmd = process?.platform === 'darwin'
        ? 'pbcopy'
        : 'if command -v wl-copy >/dev/null; then wl-copy; elif command -v xclip >/dev/null; then xclip -selection clipboard; fi';
      // Pass safely via base64 so quotes/newlines never break shell escaping
      const b64 = Buffer.from(String(text || ''), 'utf8').toString('base64');
      await exec('sh', ['-c', `printf '%s' '${b64}' | base64 -d | (${cmd})`]);
    } catch { /* clipboard unavailable */ }
  }

  // ---- Real-time WebSocket relay (graceful fallback if WS capability is restricted) ----

  connectWs(cx) {
    if (checking() || this.closed || this.ws) return;
    const url = buildWsUrl(this.config.server_url, {
      handle: this.config.handle,
      machine: this.config.machine || 'herdr',
      token: this.config.token,
    });
    if (!url) return;

    cx.spawn(async cx => {
      try {
        const sock = await WebSocket.connect(url);
        if (this.closed) { await sock.close(); return; }
        this.ws = sock;
        this.wsConnected = true;
        this.online = true;
        if (this.activeBundleId) this.joinRoom(this.activeBundleId);
        this.publishSharedSummary();
        cx.notify();

        while (!this.closed && this.ws === sock) {
          const raw = await sock.read();
          if (typeof raw !== 'string') continue;
          let msg = null;
          try { msg = JSON.parse(raw); } catch { continue; }
          await this.handleWsEvent(cx, msg);
        }
      } catch {
        // Silent fallback: polling timer keeps everything fresh even if WS isn't reachable
      } finally {
        this.ws = null;
        this.wsConnected = false;
        this.publishSharedSummary();
        if (!this.closed) cx.notify();
      }
    });
  }

  disconnectWs() {
    const s = this.ws;
    this.ws = null;
    this.wsConnected = false;
    if (s) { s.close().catch(() => {}); }
  }

  sendWs(payload) {
    if (!this.ws) return;
    try {
      this.ws.write(JSON.stringify(payload)).catch(() => {});
    } catch { /* ignore */ }
  }

  joinRoom(bundleId) {
    if (this.joinedRoom && this.joinedRoom !== bundleId) {
      this.sendWs({ type: 'room_leave', bundle_id: this.joinedRoom });
    }
    this.joinedRoom = bundleId;
    this.sendWs({ type: 'room_join', bundle_id: bundleId });
  }

  sendFocus(bundleId, artifactId, sectionId, line) {
    this.sendWs({
      type: 'presence_focus',
      bundle_id: bundleId,
      artifact_id: artifactId || null,
      section_id: sectionId || null,
      line: line ?? null,
    });
  }

  async handleWsEvent(cx, msg) {
    if (!msg?.type) return;
    switch (msg.type) {
      case 'welcome':
        this.selfPeerId = msg.peer_id;
        this.observedAddr = msg.observed_addr;
        this.peers = Array.isArray(msg.peers) ? msg.peers : this.peers;
        break;
      case 'peers_updated':
        this.peers = Array.isArray(msg.peers) ? msg.peers : [];
        break;
      case 'bundle_shared': {
        const b = msg.bundle;
        if (b?.id) {
          this.bundles = [b, ...this.bundles.filter(x => x.id !== b.id)];
          if (b.author !== this.config.handle) {
            this.unreadIds.add(b.id);
            playSound('done');
            notify({
              title: `${b.author} shared a plan`,
              body: b.title,
              level: 'info',
              action: { name: 'tab.new', args: { name: `Review: ${b.id}`, mod: MOD_NAME, props: { view: 'review', bundleId: b.id } } },
            });
          }
        }
        break;
      }
      case 'peer_ping': {
        if (msg.from !== this.config.handle) {
          this.unreadIds.add(msg.bundle_id);
          playSound('done');
          notify({
            title: `${msg.from} pinged you to review`,
            body: msg.note ? `${msg.title} — ${msg.note}` : msg.title,
            level: 'info',
            action: { name: 'tab.new', args: { name: `Review: ${msg.bundle_id}`, mod: MOD_NAME, props: { view: 'review', bundleId: msg.bundle_id } } },
          });
        }
        break;
      }
      case 'bundle_updated': {
        const b = msg.bundle;
        if (b?.id) {
          this.bundles = [b, ...this.bundles.filter(x => x.id !== b.id)];
          if (b.id === this.activeBundleId) {
            this.flash(`Updated to v${msg.rev}`);
            await this.openBundle(cx, b.id, { keepArtifact: true });
          }
        }
        break;
      }
      case 'comment_added':
      case 'comment_resolved':
      case 'review_updated': {
        if (msg.bundle_id === this.activeBundleId) {
          await this.openBundle(cx, msg.bundle_id, { rev: this.activeRev, keepArtifact: true });
        }
        await this.refreshAll(cx);
        break;
      }
      case 'presence_focus': {
        if (msg.peer_id && msg.bundle_id === this.activeBundleId) {
          this.roomFocusByPeer.set(msg.peer_id, {
            handle: msg.handle || '@peer',
            artifact_id: msg.artifact_id || null,
            section_id: msg.section_id || null,
            line: msg.line ?? null,
          });
          // "Follow Author" auto-syncs the active artifact when the bundle author switches tabs!
          if (this.followAuthor && msg.handle === this.detail?.bundle?.author && msg.artifact_id) {
            this.activeArtifactId = msg.artifact_id;
          }
        }
        break;
      }
      default:
        break;
    }
    this.publishSharedSummary();
    cx.notify();
  }

  async dispose() {
    this.closed = true;
    this.disconnectWs();
    await cleanupAllPreviews();
  }
}
