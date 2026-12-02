import { View, div } from 'gpui-kit';
import { InputState, TextareaState } from 'gpui-base';
import { props, run, openOverlay, closeOverlay, nextCommand, checking } from 'herdr';
import { MOD_NAME } from './runtime.js';
import { ShareStore } from './store.js';
import { renderStatusBar, renderHub } from './render.js';
import { cleanupStalePreviews } from './preview.js';

export default class HerdrShareView extends View {
  init(_p, cx) {
    const p = props() || {};
    this.viewKind = p.view || (p.overlay ? 'hub' : 'hub');
    this.isBar = this.viewKind === 'bar' || this.viewKind === 'source';
    this.overlayId = p.overlay || null;
    this.closed = false;

    this.store = new ShareStore();
    this.mode = this.viewKind === 'share' ? 'share' : 'hub'; // 'hub' | 'share' | 'settings'
    this.sidebarTab = p.bundleId ? 'artifacts' : 'shares';
    this.onlyUnresolved = false;
    this.threadScope = 'all'; // 'all' | 'file'
    this.focusedAnchor = null; // { artifact_id, section_id, line, fileOnly, filterThreads }
    this.commentAnchor = null;
    this.replyTo = null; // { id, author, anchor }
    this.agentPickerOpen = false;
    this.stageWidth = 560;
    this.showMermaidSource = false;
    this.expandedInlineSources = new Set();
    this.hoveredSection = null;

    if (!this.isBar) {
      this.openIdInput = InputState.new({ placeholder: 'Bundle ID or URI…', value: '' });
      this.openIdInput.on('change', (_e, cx) => cx.notify());
      this.openIdInput.on('submit', (_e, cx) => this.openByInput(cx));

      this.commentInput = TextareaState.new({ placeholder: 'Add review note…', value: '', rows: 3 });
      this.commentInput.set_auto_grow(2, 6);
      this.commentInput.on('change', (_e, cx) => cx.notify());
      this.commentInput.on('submit', (_e, cx) => this.submitComment(cx));

      this.shareTitle = InputState.new({ placeholder: 'Plan title…', value: '' });
      this.shareSummary = TextareaState.new({ placeholder: 'Short TL;DR for your colleague…', value: '', rows: 2 });
      this.shareJira = InputState.new({ placeholder: 'PROJ-123', value: '' });
      this.shareRecipients = InputState.new({ placeholder: '@alex, @sam', value: '' });
      this.shareUpdateId = InputState.new({ placeholder: 'hs-xxxxxx (optional)', value: '' });
      this.shareExtraFile = InputState.new({ placeholder: '/path/to/plan.md or diagram.mmd', value: '' });
      for (const f of [this.shareTitle, this.shareSummary, this.shareJira, this.shareRecipients, this.shareUpdateId, this.shareExtraFile]) {
        f.on('change', (_e, cx) => cx.notify());
      }

      this.cfgServer = InputState.new({ placeholder: 'http://127.0.0.1:8787', value: '' });
      this.cfgHandle = InputState.new({ placeholder: '@yourname', value: '' });
      this.cfgAgent = InputState.new({ placeholder: 'omp, agy, claude, codex…', value: '' });
      this.cfgToken = InputState.new({ placeholder: '(optional)', value: '' });
      for (const f of [this.cfgServer, this.cfgHandle, this.cfgAgent, this.cfgToken]) {
        f.on('change', (_e, cx) => cx.notify());
      }
    }

    if (!checking()) {
      cx.spawn(async cx => {
        await cleanupStalePreviews();
        await this.store.refreshAll(cx);
        this.store.connectWs(cx);
        if (p.bundleId && !this.isBar) {
          await this.store.openBundle(cx, p.bundleId, { initialArtifact: p.artifact || null });
        } else if (this.mode === 'share' && !this.isBar) {
          await this.enterComposer(cx);
        }
      });

      // Periodic refresh fallback (keeps inbox/peers fresh even if WS isn't open)
      cx.timer.every(10000, cx => {
        if (!this.closed) {
          cx.spawn(async cx => {
            await this.store.refreshAll(cx);
            if (!this.store.wsConnected) this.store.connectWs(cx);
          });
        }
      });

      // Listen for `<mod>.<command>` dispatches from statusbar / shortcuts
      cx.spawn(async cx => {
        while (!this.closed) {
          const cmd = await nextCommand();
          if (this.closed) break;
          if (cmd === 'show' || cmd === 'hub') this.openHubTab(cx);
          else if (cmd === 'share') this.openShareOverlay(cx);
        }
      });
    }
  }

  async close() {
    this.closed = true;
    await this.store?.dispose?.();
  }

  dismiss() {
    if (this.overlayId) closeOverlay(this.overlayId);
  }

  openHubTab(_cx) {
    run('tab.new', {
      name: 'Herdr Share',
      mod: MOD_NAME,
      props: { view: 'hub' },
    });
  }

  openShareOverlay(_cx) {
    openOverlay({
      mod: MOD_NAME,
      props: { view: 'share' },
      kind: 'dialog',
      width: 760,
      height: 680,
    });
  }

  openByInput(cx) {
    const val = this.openIdInput.value().trim();
    if (!val) return;
    this.mode = 'hub';
    this.sidebarTab = 'artifacts';
    this.openIdInput.set_value('');
    cx.notify();
    cx.spawn(async cx => {
      await this.store.openBundle(cx, val);
    });
  }

  selectFile(cx, artifactId) {
    if (this.commentAnchor && this.commentAnchor.artifact_id !== artifactId) {
      this.commentAnchor = null;
    }
    if (this.focusedAnchor && this.focusedAnchor.artifact_id !== artifactId) {
      this.focusedAnchor = null;
    }
    this.store.selectArtifact(cx, artifactId);
  }

  jumpToAnchor(cx, { artifact_id, section_id = null, line = null, fileOnly = false, filterThreads = false }) {
    if (artifact_id && (this.store.activeArtifactId !== artifact_id || this.store.showRevDiff)) {
      if (this.commentAnchor && this.commentAnchor.artifact_id !== artifact_id) {
        this.commentAnchor = null;
      }
      this.store.selectArtifact(cx, artifact_id, section_id);
    } else if (artifact_id && this.store.activeBundleId) {
      this.store.sendFocus(this.store.activeBundleId, artifact_id, section_id, line);
    }
    const next = {
      artifact_id: artifact_id || this.store.activeArtifactId,
      section_id: section_id || null,
      line: typeof line === 'number' ? line : null,
      fileOnly: !!fileOnly,
      filterThreads: !!filterThreads,
    };
    // Toggle off if clicking the exact same active filter badge again
    const same = this.focusedAnchor
      && this.focusedAnchor.artifact_id === next.artifact_id
      && this.focusedAnchor.section_id === next.section_id
      && this.focusedAnchor.line === next.line
      && this.focusedAnchor.fileOnly === next.fileOnly
      && this.focusedAnchor.filterThreads === next.filterThreads;
    this.focusedAnchor = same && filterThreads ? null : next;
    cx.notify();
  }

  clearAnchorFocus(cx) {
    this.focusedAnchor = null;
    cx.notify();
  }

  targetAnchor(cx, anchor) {
    this.replyTo = null;
    this.commentAnchor = anchor;
    this.focusedAnchor = {
      artifact_id: anchor.artifact_id || this.store.activeArtifactId,
      section_id: anchor.section_id || null,
      line: typeof anchor.line === 'number' ? anchor.line : null,
      fileOnly: !anchor.section_id && anchor.line == null,
      filterThreads: false,
    };
    this.commentInput?.focus?.();
    cx.notify();
  }

  startReply(cx, comment) {
    this.commentAnchor = null;
    const anchor = comment.anchor || { anchor_type: 'general', artifact_id: this.store.activeArtifactId };
    this.replyTo = {
      id: comment.id,
      author: comment.author,
      anchor,
    };
    if (anchor.artifact_id) {
      this.jumpToAnchor(cx, {
        artifact_id: anchor.artifact_id,
        section_id: anchor.section_id || null,
        line: typeof anchor.line === 'number' ? anchor.line : null,
        fileOnly: !anchor.section_id && anchor.line == null,
        filterThreads: false,
      });
    }
    this.commentInput?.focus?.();
    cx.notify();
  }

  submitComment(cx) {
    if (this.store.busy) return;
    const raw = this.commentInput.value();
    const body = raw.trim();
    if (!body) return;
    const prevReply = this.replyTo;
    const prevAnchor = this.commentAnchor;
    const parentId = prevReply?.id || null;
    const anchor = prevReply?.anchor || prevAnchor || {
      anchor_type: 'general',
      artifact_id: this.store.activeArtifactId,
    };
    // Clear synchronously in the active UI frame so GPUI updates the textarea immediately;
    // restore if the server request fails.
    this.commentInput.set_value('');
    this.commentAnchor = null;
    this.replyTo = null;
    cx.notify();

    cx.spawn(async cx => {
      const ok = await this.store.postComment(cx, {
        body,
        artifactId: anchor.artifact_id,
        sectionId: anchor.section_id || null,
        line: anchor.line ?? null,
        quote: anchor.quote || null,
        parentId,
      });
      if (!ok && !this.closed) {
        if (!this.commentInput.value().trim()) {
          this.commentInput.set_value(raw);
        }
        this.replyTo = prevReply;
        this.commentAnchor = prevAnchor;
        cx.notify();
      }
    });
  }

  enterComposer(cx) {
    this.mode = 'share';
    cx.notify();
    cx.spawn(async cx => {
      await this.store.loadCapture(cx);
      if (this.closed) return;
      if (this.store.capture) {
        if (!this.shareTitle.value().trim()) {
          this.shareTitle.set_value(this.store.capture.suggested_title || '');
        }
        if (!this.shareJira.value().trim() && this.store.capture.context?.jira_key) {
          this.shareJira.set_value(this.store.capture.context.jira_key);
        }
      }
      cx.notify();
    });
  }

  submitShare(cx) {
    if (this.store.busy) return;
    const payload = {
      title: this.shareTitle.value(),
      summary: this.shareSummary.value(),
      jira: this.shareJira.value(),
      extraFile: this.shareExtraFile.value(),
      recipientsText: this.shareRecipients.value(),
      updateBundleId: this.shareUpdateId.value(),
    };
    cx.spawn(async cx => {
      const detail = await this.store.publishFromComposer(cx, payload);
      if (detail && !this.closed) {
        this.mode = 'hub';
        this.sidebarTab = 'artifacts';
        cx.notify();
      }
    });
  }

  toggleSettings(cx) {
    if (this.mode === 'settings') {
      this.mode = 'hub';
    } else {
      this.mode = 'settings';
      this.cfgServer.set_value(this.store.config.server_url || 'http://127.0.0.1:8787');
      this.cfgHandle.set_value(this.store.config.handle || '@dev');
      this.cfgAgent.set_value(this.store.config.preferred_agent || '');
      this.cfgToken.set_value(this.store.config.token || '');
    }
    cx.notify();
  }

  saveSettings(cx) {
    const payload = {
      server_url: this.cfgServer.value(),
      handle: this.cfgHandle.value(),
      preferred_agent: this.cfgAgent.value(),
      token: this.cfgToken.value(),
    };
    cx.spawn(async cx => {
      await this.store.saveConfig(cx, payload);
      if (!this.closed) {
        this.mode = 'hub';
        cx.notify();
      }
    });
  }

  render() {
    if (this.viewKind === 'source') return div().w(0).h(0);
    if (this.viewKind === 'bar') return renderStatusBar(this);
    return renderHub(this);
  }
}
