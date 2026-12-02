import { div, svg, image } from 'gpui-kit';
import { h_flex, v_flex, Button, HoverCard, Input, Textarea, TextView } from 'gpui-base';
import { theme, settings, agents, spaces } from 'herdr';
import { MOD_NAME } from './runtime.js';
import {
  formatBytes,
  formatAge,
  kindBadge,
  statusBadge,
  parseDiffLines,
  artifactDisplayOrder,
  sectionCommentCounts,
  lineCommentCounts,
  anchorDisplayLabel,
  artifactCommentSummary,
  groupThreadsByArtifact,
  threadMatchesAnchor,
  fitMediaBox,
  parseMermaidGraph,
  uniquePeers,
  stripLeadingHeading,
  groupThreads,
  rankTargetAgents,
  splitMarkdownBlocks,
  resolveInlineImageArtifact,
} from './model.js';

// Strict 4-step typographic scale for cohesive powertool density:
//   TITLE = 15, HEADING = 13.5, PROSE = 13, UI = 12, META = 11
const T_TITLE = 15;
const T_HEADING = 13.5;
const T_PROSE = 13;
const T_UI = 12;
const T_META = 11;

const TRANSPARENT = '#00000000';
const hex6 = color => {
  if (typeof color !== 'string' || !color.startsWith('#')) return null;
  if (color.length === 4) return '#' + [...color.slice(1)].map(c => c + c).join('');
  return color.length >= 7 ? color.slice(0, 7) : null;
};
const tint = (color, alpha) => {
  const base = hex6(color);
  return base ? base + alpha : color;
};
const mix = (a, b, weight) => {
  const ha = hex6(a), hb = hex6(b);
  if (!ha || !hb) return a;
  const ch = (h, i) => parseInt(h.slice(i, i + 2), 16);
  const lerp = i => Math.round(ch(ha, i) * (1 - weight) + ch(hb, i) * weight).toString(16).padStart(2, '0');
  return `#${lerp(1)}${lerp(3)}${lerp(5)}`;
};
const mono = el => el.font_family('JetBrains Mono');

export function palette() {
  const t = theme();
  const light = settings().dark === false;
  const fg = t.foreground || (light ? '#1b1b1e' : '#e6e7ea');
  const bg = t.background || (light ? '#ffffff' : '#141519');
  const chrome = t.chrome || t.surface || (light ? '#f6f7f9' : '#181a1f');
  const popover = t.popover || (light ? '#ffffff' : '#1f2229');
  const rawMuted = t.muted || (light ? '#6b6f76' : '#858a96');
  const secondary = mix(fg, rawMuted, light ? 0.36 : 0.42);
  const muted = mix(rawMuted, fg, 0.08);
  const dim = tint(muted, '70');
  const hairline = t.border || (light ? '#e4e6eb' : '#242730');
  const borderStrong = tint(fg, light ? '1e' : '1a');
  const hover = t.hover || tint(fg, light ? '0a' : '0c');
  const selected = tint(fg, light ? '0f' : '12');
  const recessed = light ? '#f3f4f7' : mix(chrome, bg, 0.55);
  const input = light ? '#ffffff' : mix(bg, chrome, 0.45);
  return {
    ...t,
    foreground: fg,
    background: bg,
    chrome,
    surface: chrome,
    popover,
    secondary,
    muted,
    dim,
    hairline,
    border: hairline,
    borderStrong,
    hover,
    selected,
    recessed,
    input,
    accent: t.accent || '#7aa2f7',
    accent_foreground: t.accent_foreground || '#111318',
    working: light ? '#b57614' : '#deb853',
    blocked: light ? '#c13535' : '#e47272',
    done: light ? '#1f8a4c' : '#6cc791',
    transparent: TRANSPARENT,
  };
}

// Helper to safely run async store actions inside a fresh AsyncContext (GPUI `cx` cannot cross `await` directly).
function spawnAction(cx, fn) {
  if (cx && typeof cx.spawn === 'function') {
    cx.spawn(async acx => { await fn(acx); });
  } else {
    fn(cx);
  }
}

function actionBtn(id, label, onClick, t, opts = {}) {
  const primary = !!opts.primary;
  const subtle = !!opts.subtle;
  const ghost = !primary && !subtle;
  const bg = primary ? t.accent : subtle ? t.recessed : t.transparent;
  const fg = primary ? t.accent_foreground : opts.color || (subtle ? t.foreground : t.secondary);
  return Button.new(id)
    .h(opts.height || 26)
    .px(opts.px ?? (ghost ? 7 : 10))
    .rounded(opts.radius ?? 5)
    .border(subtle ? 1 : 0)
    .border_color(opts.borderColor || t.borderStrong)
    .bg(bg)
    .text_color(fg)
    .text_size(opts.size || T_UI)
    .font_medium()
    .disabled(!!opts.disabled)
    .flex_shrink_0()
    .hover(s => s
      .bg(primary ? t.accent : t.hover)
      .text_color(primary ? t.accent_foreground : opts.hoverColor || t.foreground))
    .accessibility_label(opts.label || label)
    .on_click((_e, cx) => {
      cx.stop_propagation();
      if (opts.async) spawnAction(cx, onClick);
      else onClick(cx);
    })
    .child(label);
}

function statusDot(color, size = 6) {
  return div().size(size).rounded(size).bg(color).flex_shrink_0();
}

function quietTag(text, t, color = null) {
  return mono(div()
    .flex_shrink_0()
    .px(5).py(1).rounded(3)
    .bg(color ? tint(color, '14') : t.recessed)
    .text_size(T_META).font_medium()
    .text_color(color || t.muted)
    .child(text));
}

// =========================================================================
// 1. STATUSBAR WIDGET
// =========================================================================

export function renderStatusBar(view) {
  const t = palette();
  const s = view.store;
  const unread = s.unreadIds.size;
  const peersList = uniquePeers(s.peers);
  const peers = peersList.length;
  const iconColor = !s.online ? t.muted : unread > 0 ? t.accent : s.wsConnected ? t.done : t.muted;

  const trigger = Button.new('herdr-share-bar-btn')
    .h(24).px(7).rounded(4)
    .bg(unread > 0 ? tint(t.accent, '18') : t.transparent)
    .hover(st => st.bg(t.hover))
    .on_click((_e, cx) => view.openHubTab(cx))
    .on_mouse_down('right', (_e, cx) => { cx.stop_propagation(); view.openShareOverlay(cx); })
    .child(h_flex().gap(5).items_center()
      .child(svg(`mods/${MOD_NAME}/share.svg`).size(12.5).text_color(iconColor))
      .child(div().text_size(T_UI).text_color(unread > 0 ? t.foreground : t.muted)
        .child(unread > 0 ? `Share · ${unread}` : peers > 0 ? `Share · ${peers}` : 'Share')));

  const card = v_flex().w(276).p(11).gap(8).rounded(7).border(1)
    .border_color(t.borderStrong).bg(t.popover).shadow_lg();

  card.child(h_flex().items_center().justify_between()
    .child(div().text_size(T_UI).font_semibold().text_color(t.foreground).child('Herdr Share'))
    .child(h_flex().gap(5).items_center()
      .child(statusDot(s.online ? t.done : t.blocked, 6))
      .child(mono(div().text_size(T_META).text_color(t.muted)
        .child(s.online ? (s.wsConnected ? 'live' : 'polling') : 'offline')))));

  if (peersList.length) {
    card.child(div().text_size(T_META).text_color(t.secondary)
      .child(`Online: ${peersList.slice(0, 6).map(p => p.handle).join(', ')}`));
  }

  if (s.bundles.length) {
    const list = v_flex().gap(4).pt(6).border_t(1).border_color(t.hairline);
    for (const b of s.bundles.slice(0, 3)) {
      list.child(h_flex().gap(6).items_center().min_w(0)
        .child(mono(div().flex_shrink_0().text_size(T_META).text_color(t.muted).child(`v${b.latest_rev}`)))
        .child(div().flex_1().min_w(0).truncate().text_size(T_UI).text_color(t.foreground).child(b.title))
        .child(div().flex_shrink_0().text_size(T_META).text_color(t.muted).child(b.author)));
    }
    card.child(list);
  }

  card.child(div().pt(6).border_t(1).border_color(t.hairline).text_size(T_META).text_color(t.muted)
    .child('Click: Review Hub · Right-click: Share plan'));

  const hover = HoverCard.new('herdr-share-hover').anchor('bottom_right').open_delay(320).close_delay(120)
    .trigger(trigger).content(card);

  return h_flex().size_full().px(4).items_center().justify_center()
    .bg(t.chrome).border_t(1).border_color(t.hairline)
    .child(hover);
}

// =========================================================================
// 2. MAIN WORKBENCH
// =========================================================================

export function renderHub(view) {
  const t = palette();
  const s = view.store;
  const notice = s.currentNotice();
  const peersList = uniquePeers(s.peers);

  const root = v_flex().size_full().bg(t.background).text_color(t.foreground).overflow_hidden();

  // ---- Slim 38px Top Bar (inline notice/error — ZERO vertical layout shift!) ----
  const top = h_flex().h(38).px(12).gap(8).items_center().bg(t.chrome).border_b(1).border_color(t.hairline).flex_shrink_0();
  top.child(svg(`mods/${MOD_NAME}/share.svg`).size(13.5).text_color(t.muted));
  top.child(div().text_size(T_UI).font_semibold().text_color(t.foreground).child('Share'));
  top.child(div().w(1).h(12).bg(t.hairline));
  top.child(h_flex().gap(5).items_center().flex_shrink_0()
    .child(statusDot(s.online ? (s.wsConnected ? t.done : t.working) : t.blocked, 6))
    .child(mono(div().text_size(T_META).text_color(t.muted)
      .child(s.online ? `${s.config.handle} · ${peersList.length}` : 'offline'))));

  // Center inline status slot (takes flexible middle space, never pushes content down)
  const statusSlot = h_flex().flex_1().min_w(0).px(8).gap(6).items_center().overflow_hidden();
  if (s.error) {
    statusSlot.child(div().flex_1().min_w(0).truncate().text_size(T_META).text_color(t.blocked).child(s.error))
      .child(actionBtn('hs-err-dismiss', '×', cx => { s.error = ''; cx.notify(); }, t, { height: 18, px: 4, size: T_META, color: t.blocked }));
  } else if (notice) {
    statusSlot.child(div().flex_1().min_w(0).truncate().text_size(T_META).text_color(t.done).child(`· ${notice}`));
  }
  top.child(statusSlot);

  top.child(h_flex().w(188).h(24).px(8).items_center().rounded(5).border(1).border_color(t.hairline).bg(t.input)
    .child(Input.new(view.openIdInput).w_full()));
  top.child(actionBtn('hs-open-id', 'Open', cx => view.openByInput(cx), t, { height: 24, px: 7, size: T_UI }));
  top.child(div().w(1).h(12).bg(t.hairline));
  top.child(actionBtn('hs-share-btn', 'Share plan', cx => view.enterComposer(cx), t, { primary: true, height: 24, px: 10, size: T_UI }));
  top.child(actionBtn('hs-refresh', '↻', cx => s.refreshAll(cx), t, { async: true, height: 24, px: 6, label: 'Refresh' }));
  top.child(actionBtn('hs-settings', view.mode === 'settings' ? 'Done' : '⚙', cx => view.toggleSettings(cx), t, { height: 24, px: 6, label: 'Settings' }));
  if (view.overlayId) {
    top.child(actionBtn('hs-close-overlay', '×', () => view.dismiss(), t, { height: 24, px: 6, size: 14, label: 'Close' }));
  }
  root.child(top);

  if (view.mode === 'settings') {
    root.child(renderSettingsPane(view, t));
    return root;
  }
  if (view.mode === 'share') {
    root.child(renderShareComposer(view, t));
    return root;
  }

  const body = h_flex().flex_1().min_h(0).min_w(0).overflow_hidden();
  body.child(renderSidebar(view, t));
  body.child(renderCenterStage(view, t));
  if (s.detail) {
    body.child(renderRightRail(view, t));
  }
  root.child(body);
  return root;
}

// =========================================================================
// 3. LEFT SIDEBAR
// =========================================================================

function renderSidebar(view, t) {
  const s = view.store;
  const side = v_flex().w(248).flex_shrink_0().h_full().bg(t.chrome).border_r(1).border_color(t.hairline).overflow_hidden();

  const tabRow = h_flex().px(10).h(34).gap(12).items_center().border_b(1).border_color(t.hairline).flex_shrink_0();
  const segTab = (id, label, active, onClick) => Button.new(id).h(34).px(2)
    .border_b(2).border_color(active ? t.accent : t.transparent)
    .text_size(T_UI).font_medium()
    .text_color(active ? t.foreground : t.muted)
    .hover(st => st.text_color(t.foreground))
    .on_click((_e, cx) => { cx.stop_propagation(); onClick(cx); })
    .child(label);

  tabRow.child(segTab('side-tab-shares', `Shares (${s.bundles.length})`, view.sidebarTab === 'shares', cx => {
    view.sidebarTab = 'shares';
    cx.notify();
  }));
  if (s.detail) {
    tabRow.child(segTab('side-tab-arts', `Files (${(s.detail.artifacts || []).length})`, view.sidebarTab === 'artifacts', cx => {
      view.sidebarTab = 'artifacts';
      cx.notify();
    }));
  }
  side.child(tabRow);

  const list = v_flex().id('hs-side-scroll').flex_1().min_h(0).overflow_y_scrollbar().py(6).px(6).gap(1);

  if (view.sidebarTab === 'artifacts' && s.detail) {
    const ordered = artifactDisplayOrder(s.detail.artifacts || []);
    const b = s.detail.bundle;
    const currentSnap = (b.revisions || []).find(r => r.rev === s.detail.rev);
    const summaries = artifactCommentSummary(b.comments || [], ordered);

    for (const art of ordered) {
      const active = art.meta.id === s.activeArtifactId && !s.showRevDiff;
      const sum = summaries.get(art.meta.id) || { totalThreads: 0, openThreads: 0, anchors: [] };
      const hasOpen = sum.openThreads > 0;
      const badgeText = hasOpen ? String(sum.openThreads) : sum.totalThreads > 0 ? `✓${sum.totalThreads}` : '';

      list.child(Button.new(`art-item-${art.meta.id}`).w_full().px(8).py(6).rounded(5)
        .bg(active && !view.focusedAnchor?.filterThreads ? t.selected : t.transparent)
        .hover(st => st.bg(active ? t.selected : t.hover))
        .on_click((_e, cx) => view.selectFile(cx, art.meta.id))
        .child(h_flex().w_full().gap(7).items_center().min_w(0)
          .child(mono(div().w(30).flex_shrink_0().text_size(T_META).font_medium()
            .text_color(active ? t.accent : t.muted).child(kindBadge(art.meta.kind))))
          .child(div().flex_1().min_w(0).truncate().text_size(T_UI).font_medium()
            .text_color(active ? t.foreground : t.secondary).child(art.meta.label))
          .when(Boolean(badgeText), el => el.child(mono(div().flex_shrink_0().px(4).rounded(3)
            .bg(hasOpen ? tint(t.working, '1a') : t.recessed)
            .text_size(T_META)
            .text_color(hasOpen ? t.working : t.muted)
            .child(badgeText))))));

      // Nested comment outline directly under each commented file ("what was commented where")
      if (sum.anchors.length) {
        const sub = v_flex().ml(14).pl(8).mb(4).gap(1).border_l(1).border_color(t.hairline);
        for (const anc of sum.anchors) {
          const isFocused = view.focusedAnchor
            && view.focusedAnchor.artifact_id === art.meta.id
            && view.focusedAnchor.section_id === anc.sectionId
            && view.focusedAnchor.line === anc.line
            && Boolean(view.focusedAnchor.fileOnly) === Boolean(anc.fileOnly);
          const ancOpen = anc.openCount > 0;
          const ancText = anc.preview ? `${anc.label} · ${anc.preview}` : anc.label;

          sub.child(Button.new(`side-anc-${art.meta.id}-${anc.key}`).w_full().px(6).py(4).rounded(4)
            .bg(isFocused ? t.selected : t.transparent)
            .hover(st => st.bg(isFocused ? t.selected : t.hover))
            .on_click((_e, cx) => view.jumpToAnchor(cx, {
              artifact_id: art.meta.id,
              section_id: anc.sectionId,
              line: anc.line,
              fileOnly: anc.fileOnly,
              filterThreads: true,
            }))
            .child(h_flex().w_full().gap(6).items_center().min_w(0)
              .child(statusDot(ancOpen ? t.working : t.muted, 5))
              .child(div().flex_1().min_w(0).truncate().text_size(T_META)
                .text_color(isFocused ? t.foreground : t.muted)
                .child(ancText))
              .child(mono(div().flex_shrink_0().text_size(T_META)
                .text_color(ancOpen ? t.working : t.dim)
                .child(String(ancOpen ? anc.openCount : anc.totalCount))))));
        }
        list.child(sub);
      }
    }

    if (currentSnap?.diff_from_prev) {
      list.child(div().h(1).my(6).mx(4).bg(t.hairline));
      list.child(Button.new('side-rev-diff').w_full().px(8).py(6).rounded(5)
        .bg(s.showRevDiff ? t.selected : t.transparent)
        .hover(st => st.bg(s.showRevDiff ? t.selected : t.hover))
        .on_click((_e, cx) => { s.showRevDiff = !s.showRevDiff; cx.notify(); })
        .child(h_flex().w_full().gap(7).items_center()
          .child(mono(div().w(30).flex_shrink_0().text_size(T_META).font_medium().text_color(t.working).child('Δ')))
          .child(div().flex_1().text_size(T_UI).text_color(s.showRevDiff ? t.foreground : t.secondary)
            .child(`Changes v${currentSnap.diff_from_prev.from_rev}→v${s.detail.rev}`))));
    }
  } else {
    if (!s.bundles.length) {
      list.child(v_flex().p(12).gap(8)
        .child(div().text_size(T_UI).line_height(1.45).text_color(t.muted)
          .child(s.online ? 'No shared plans yet.' : 'Relay offline — start `herdr-share server` or check Settings.'))
        .child(actionBtn('hs-seed-demo', 'Seed demo plan', cx => s.seedDemo(cx), t, { async: true, subtle: true, height: 26, disabled: s.busy || !s.online }).self_start()));
    }
    for (const b of s.bundles) {
      const active = b.id === s.activeBundleId;
      const unread = s.unreadIds.has(b.id);
      const st = statusBadge(b.status);
      list.child(Button.new(`bundle-row-${b.id}`).w_full().px(8).py(7).rounded(5)
        .bg(active ? t.selected : t.transparent)
        .hover(x => x.bg(active ? t.selected : t.hover))
        .on_click((_e, cx) => { view.sidebarTab = 'artifacts'; spawnAction(cx, acx => s.openBundle(acx, b.id)); })
        .child(v_flex().w_full().gap(3)
          .child(h_flex().gap(6).items_center().min_w(0)
            .child(statusDot(unread ? t.accent : (t[st.role] || t.muted), 6))
            .child(div().flex_1().min_w(0).truncate().text_size(T_UI).font_medium()
              .text_color(active ? t.foreground : t.secondary).child(b.title)))
          .child(h_flex().pl(12).gap(6).items_center()
            .child(mono(div().text_size(T_META).text_color(t.muted).child(`${b.author} · v${b.latest_rev}`)))
            .child(div().flex_1())
            .when(b.unresolved_count > 0, el => el.child(mono(div().text_size(T_META).text_color(t.working).child(`${b.unresolved_count}`))))
            .child(mono(div().text_size(T_META).text_color(t.muted).child(formatAge(b.updated_at_ms)))))));
    }
  }
  side.child(list);

  const peersList = uniquePeers(s.peers);
  const peerBox = v_flex().px(12).py(9).gap(4).border_t(1).border_color(t.hairline).flex_shrink_0();
  peerBox.child(div().text_size(T_META).font_medium().text_color(t.muted).child(`Online (${peersList.length})`));
  if (!peersList.length) {
    peerBox.child(div().text_size(T_META).text_color(t.muted).child('No peers connected'));
  } else {
    for (const p of peersList.slice(0, 5)) {
      const row = h_flex().gap(6).items_center().justify_between().min_w(0)
        .child(h_flex().gap(6).items_center().min_w(0)
          .child(statusDot(t.done, 5))
          .child(div().min_w(0).truncate().text_size(T_UI).text_color(t.secondary).child(p.handle)));
      if (s.activeBundleId && p.handle !== s.config.handle) {
        row.child(actionBtn(`ping-${p.peer_id}`, 'Ping', cx => s.pingPeer(cx, p.handle), t, { async: true, height: 18, px: 5, size: T_META, color: t.accent }));
      }
      peerBox.child(row);
    }
  }
  side.child(peerBox);
  return side;
}

// =========================================================================
// 4. CENTER READING CANVAS (Strict 4-step typography, ZERO hover jump)
// =========================================================================

function renderCenterStage(view, t) {
  const s = view.store;
  const center = v_flex().flex_1().min_w(0).h_full().bg(t.background).overflow_hidden();

  if (!s.detail) {
    center.child(v_flex().size_full().items_center().justify_center().gap(10).p(32)
      .child(svg(`mods/${MOD_NAME}/share.svg`).size(28).text_color(t.muted))
      .child(div().text_size(T_TITLE).font_semibold().text_color(t.foreground).child('Share & review plans in Herdr'))
      .child(div().max_w(400).text_center().text_size(T_UI).line_height(1.5).text_color(t.muted)
        .child('Select a plan from the sidebar, open one by ID above, or bundle your current plan, diagrams, and diff.'))
      .child(h_flex().gap(8).pt(6)
        .child(actionBtn('empty-share', 'Share current plan', cx => view.enterComposer(cx), t, { primary: true, height: 28, px: 12 }))
        .child(actionBtn('empty-demo', 'Load demo', cx => s.seedDemo(cx), t, { async: true, subtle: true, height: 28, px: 12, disabled: s.busy || !s.online }))));
    return center;
  }

  const b = s.detail.bundle;
  const st = statusBadge(b.status);
  const currentSnap = (b.revisions || []).find(r => r.rev === s.detail.rev);
  const ordered = artifactDisplayOrder(s.detail.artifacts || []);
  const activeArt = ordered.find(a => a.meta.id === s.activeArtifactId) || ordered[0];

  // ---- Calm Document Header ----
  const header = v_flex().px(24).py(14).gap(5).border_b(1).border_color(t.hairline).flex_shrink_0();

  const metaLine = h_flex().gap(8).items_center().min_w(0);
  metaLine.child(h_flex().gap(6).items_center().min_w(0).flex_1()
    .child(statusDot(t[st.role] || t.muted, 6))
    .child(mono(div().text_size(T_META).text_color(t.muted).truncate()
      .child([b.id, b.author, b.context?.jira_key, b.context?.branch].filter(Boolean).join(' · ')))));

  const controls = h_flex().gap(2).items_center().flex_shrink_0();
  for (const r of b.revisions || []) {
    const active = r.rev === s.detail.rev && !s.showRevDiff;
    controls.child(actionBtn(`rev-btn-${r.rev}`, `v${r.rev}`, cx => s.openBundle(cx, b.id, { rev: r.rev, keepArtifact: true }), t, {
      async: true, height: 22, px: 6, size: T_META, subtle: active, color: active ? t.foreground : t.muted,
    }));
  }
  if (currentSnap?.diff_from_prev) {
    controls.child(actionBtn('rev-diff-toggle', `Δ v${currentSnap.diff_from_prev.from_rev}→${s.detail.rev}`, cx => {
      s.showRevDiff = !s.showRevDiff;
      cx.notify();
    }, t, { height: 22, px: 7, size: T_META, subtle: s.showRevDiff, color: s.showRevDiff ? t.working : t.muted }));
  }
  controls.child(actionBtn('follow-author', s.followAuthor ? '● Following' : 'Follow', cx => {
    s.followAuthor = !s.followAuthor;
    cx.notify();
  }, t, { height: 22, px: 7, size: T_META, subtle: s.followAuthor, color: s.followAuthor ? t.done : t.muted }));
  controls.child(actionBtn('copy-uri', 'Copy URI', cx => {
    s.copyToClipboard(s.detail.share_uri || `herdr-share://${b.id}`);
    s.flash('Copied herdr-share:// URI');
    cx.notify();
  }, t, { height: 22, px: 7, size: T_META, color: t.muted }));
  metaLine.child(controls);
  header.child(metaLine);

  header.child(div().text_size(T_TITLE).font_semibold().text_color(t.foreground).child(b.title));
  if (b.summary) {
    header.child(div().text_size(T_UI).line_height(1.45).text_color(t.secondary).child(b.summary));
  }

  const focusPeers = [...s.roomFocusByPeer.values()].filter(fp => fp.handle !== s.config.handle);
  if (focusPeers.length) {
    const names = focusPeers.map(fp => {
      const art = ordered.find(a => a.meta.id === fp.artifact_id);
      return art ? `${fp.handle} (${art.meta.label})` : fp.handle;
    }).join(' · ');
    header.child(h_flex().gap(6).items_center().pt(2)
      .child(statusDot(t.done, 5))
      .child(div().text_size(T_META).text_color(t.muted).child(`Viewing now: ${names}`)));
  }
  center.child(header);

  const scroll = v_flex().id('hs-stage-scroll').flex_1().min_h(0).overflow_y_scrollbar().px(24).py(18).gap(14)
    .on_size_change((size, cx) => {
      const next = Math.round(size.width || 0);
      if (next > 100 && Math.abs((view.stageWidth || 0) - next) > 8) {
        view.stageWidth = next;
        cx.notify();
      }
    });

  if (s.showRevDiff && currentSnap?.diff_from_prev) {
    scroll.child(renderRevisionDiffView(currentSnap.diff_from_prev, t));
  } else if (activeArt) {
    scroll.child(renderArtifactContent(view, activeArt, t));
  }

  center.child(scroll);
  return center;
}

function renderRevisionDiffView(revDiff, t) {
  const wrap = v_flex().gap(14).min_w(0);
  wrap.child(div().text_size(T_HEADING).font_semibold().text_color(t.foreground)
    .child(`Revision diff · v${revDiff.from_rev} → v${revDiff.to_rev}`));
  for (const ad of revDiff.artifacts || []) {
    const col = ad.status === 'added' ? t.done : ad.status === 'removed' ? t.blocked : ad.status === 'modified' ? t.working : t.muted;
    const block = v_flex().rounded(6).border(1).border_color(t.hairline).overflow_hidden();
    block.child(h_flex().px(10).py(6).gap(8).items_center().bg(t.chrome).border_b(1).border_color(t.hairline)
      .child(quietTag(ad.status, t, col))
      .child(mono(div().text_size(T_UI).text_color(t.foreground).child(ad.name)))
      .when(ad.added_lines > 0 || ad.removed_lines > 0, el =>
        el.child(mono(div().text_size(T_META).text_color(t.done).child(`+${ad.added_lines}`)))
          .child(mono(div().text_size(T_META).text_color(t.blocked).child(`-${ad.removed_lines}`)))));
    if (ad.unified) {
      block.child(renderDiffBlock(ad.unified, null, null, t));
    }
    wrap.child(block);
  }
  return wrap;
}

// Unified top bar shared across EVERY artifact type (MD, SVG, IMG, MMD, DIFF, CODE, JSON, HTML)
function renderArtifactBar(view, artifact, t, { hint = null, extraAction = null } = {}) {
  const s = view.store;
  const meta = artifact.meta;
  const allComments = s.detail?.bundle?.comments || [];
  const summary = artifactCommentSummary(allComments, [artifact]).get(meta.id) || { totalThreads: 0, openThreads: 0 };
  const targetedFile = view.commentAnchor?.artifact_id === meta.id
    && !view.commentAnchor?.section_id
    && view.commentAnchor?.line == null;

  const bar = h_flex().min_h(28).pb(10).gap(8).items_center().justify_between()
    .border_b(1).border_color(t.hairline).min_w(0);

  const left = h_flex().gap(8).items_center().min_w(0).flex_1()
    .child(quietTag(kindBadge(meta.kind), t))
    .child(div().text_size(T_HEADING).font_semibold().text_color(t.foreground).truncate().child(meta.label))
    .child(mono(div().flex_shrink_0().text_size(T_META).text_color(t.muted).child(formatBytes(meta.bytes))));
  if (hint) {
    left.child(div().flex_shrink_0().text_size(T_META).text_color(t.dim).child(`· ${hint}`));
  }
  bar.child(left);

  const right = h_flex().gap(6).items_center().flex_shrink_0();
  if (summary.totalThreads > 0) {
    const hasOpen = summary.openThreads > 0;
    const pillLabel = hasOpen ? `${summary.openThreads} open` : `${summary.totalThreads} resolved`;
    right.child(actionBtn(`art-threads-${meta.id}`, pillLabel, cx => {
      view.threadScope = 'file';
      view.focusedAnchor = null;
      cx.notify();
    }, t, {
      subtle: true,
      height: 22,
      px: 7,
      size: T_META,
      color: hasOpen ? t.working : t.muted,
      borderColor: hasOpen ? tint(t.working, '40') : t.hairline,
    }));
  }
  if (extraAction) right.child(extraAction);
  right.child(actionBtn(`art-comment-${meta.id}`, '+ Comment', cx => {
    view.targetAnchor(cx, { anchor_type: 'general', artifact_id: meta.id, quote: meta.label });
  }, t, {
    subtle: true,
    height: 22,
    px: 8,
    size: T_META,
    color: targetedFile ? t.accent : t.secondary,
    borderColor: targetedFile ? t.accent : t.hairline,
  }));
  bar.child(right);
  return bar;
}

function renderArtifactContent(view, artifact, t) {
  const s = view.store;
  const meta = artifact.meta;
  const allComments = s.detail?.bundle?.comments || [];
  const maxMediaW = Math.max(260, (view.stageWidth || 600) - 68);

  // 1. Markdown — unified bar + uniform native section headings + clickable comment badges (ZERO hover jump!)
  if (meta.kind === 'markdown') {
    const rawSections = meta.sections?.length
      ? meta.sections
      : [{ id: 'document', heading: meta.label, level: 2, start_line: 1, body: artifact.text || '' }];
    const counts = sectionCommentCounts(allComments, meta.id);
    const doc = v_flex().max_w(780).w_full().gap(0).min_w(0);

    doc.child(div().mb(6).child(renderArtifactBar(view, artifact, t)));

    // Filter out a redundant empty H1 section that only repeats the document title
    const sections = rawSections.filter((sec, i) => {
      if (i === 0 && sec.level === 1 && !stripLeadingHeading(sec.body)) return false;
      return true;
    });

    sections.forEach((sec, idx) => {
      const c = counts.get(sec.id) || { total: 0, unresolved: 0 };
      const targeted = (view.commentAnchor?.section_id === sec.id && view.commentAnchor?.artifact_id === meta.id)
        || (view.focusedAnchor?.section_id === sec.id && view.focusedAnchor?.artifact_id === meta.id);
      const hovered = view.hoveredSection === sec.id;
      const cleanBody = stripLeadingHeading(sec.body || '');
      const showHeading = sec.level > 0 && sec.heading;

      if (idx > 0) {
        doc.child(div().h(1).my(4).bg(tint(t.hairline, '80')));
      }

      const row = v_flex()
        .id(`md-sec-${sec.id}`)
        .pl(12).pr(6).py(10).gap(6)
        .border_l(2).border_color(targeted ? t.accent : c.unresolved > 0 ? tint(t.working, '80') : t.transparent)
        .rounded_r(5)
        .bg(targeted ? tint(t.accent, '0c') : hovered ? tint(t.foreground, '04') : t.transparent)
        .on_hover((isHov, cx) => {
          const next = isHov ? sec.id : (view.hoveredSection === sec.id ? null : view.hoveredSection);
          if (next !== view.hoveredSection) { view.hoveredSection = next; cx.notify(); }
        });

      // Fixed-height 24px header row — ALWAYS present, NEVER shifts layout on hover!
      const headerRow = h_flex().h(24).gap(8).items_center().justify_between().min_w(0);
      headerRow.child(div().flex_1().min_w(0).truncate()
        .text_size(sec.level >= 3 ? T_PROSE : T_HEADING)
        .font_semibold()
        .text_color(t.foreground)
        .child(showHeading ? sec.heading : 'Overview'));

      const rightControls = h_flex().gap(6).items_center().flex_shrink_0();
      if (c.total > 0) {
        rightControls.child(actionBtn(`sec-badge-${sec.id}`, c.unresolved > 0 ? `${c.unresolved} open` : `${c.total}`, cx => {
          view.jumpToAnchor(cx, { artifact_id: meta.id, section_id: sec.id, filterThreads: true });
        }, t, {
          subtle: true,
          height: 20,
          px: 6,
          size: T_META,
          color: c.unresolved > 0 ? t.working : t.muted,
          borderColor: c.unresolved > 0 ? tint(t.working, '40') : t.hairline,
        }));
      }
      rightControls.child(actionBtn(`sec-comment-${sec.id}`, '+ Comment', cx => {
        view.targetAnchor(cx, {
          anchor_type: 'section',
          artifact_id: meta.id,
          section_id: sec.id,
          line: sec.start_line,
          quote: sec.heading,
        });
      }, t, {
        height: 22,
        px: 6,
        size: T_META,
        color: targeted ? t.accent : (hovered ? t.secondary : t.dim),
      }));
      headerRow.child(rightControls);
      row.child(headerRow);

      if (cleanBody) {
        const blocks = splitMarkdownBlocks(cleanBody);
        const maxInlineW = Math.max(240, Math.min(720, maxMediaW - 24));
        blocks.forEach((blk, bIdx) => {
          if (blk.type === 'markdown') {
            row.child(TextView.markdown(`md-${s.activeBundleId}-${meta.id}-${sec.id}-${bIdx}`, blk.text)
              .selectable(true)
              .scrollable(false)
              .text_size(T_PROSE)
              .line_height(1.6)
              .on_link_click((url, cx) => spawnAction(cx, acx => s.openRepoLink(acx, url))));
          } else if (blk.type === 'mermaid') {
            const media = s.inlineMedia.get(blk.key);
            const srcKey = `${sec.id}-${bIdx}-${blk.key}`;
            const showSrc = view.expandedInlineSources.has(srcKey);
            const card = v_flex().my(4).rounded(7).border(1).border_color(t.hairline).bg(t.chrome).overflow_hidden();
            card.child(h_flex().h(26).px(10).gap(8).items_center().justify_between().border_b(1).border_color(t.hairline)
              .child(h_flex().gap(6).items_center()
                .child(quietTag('MMD', t))
                .child(div().text_size(T_META).text_color(t.muted).child('Mermaid diagram')))
              .child(actionBtn(`inl-mmd-src-${srcKey}`, showSrc ? 'Hide source' : 'Source', cx => {
                if (view.expandedInlineSources.has(srcKey)) view.expandedInlineSources.delete(srcKey);
                else view.expandedInlineSources.add(srcKey);
                cx.notify();
              }, t, { height: 20, px: 6, size: T_META, color: t.muted })));
            if (media?.relPath && media.isRaster) {
              const fit = fitMediaBox(media.width, media.height, maxInlineW - 20, 380);
              card.child(h_flex().w_full().justify_center().p(10)
                .child(image(media.relPath).w(fit.w).h(fit.h)));
            } else {
              card.child(div().p(8).child(renderNativeMermaidFallback(blk.source, t)));
            }
            if (showSrc) {
              card.child(div().border_t(1).border_color(t.hairline)
                .child(renderCodeBlock(blk.source, null, null, t)));
            }
            row.child(card);
          } else if (blk.type === 'svg') {
            const media = s.inlineMedia.get(blk.key);
            const srcKey = `${sec.id}-${bIdx}-${blk.key}`;
            const showSrc = view.expandedInlineSources.has(srcKey);
            const card = v_flex().my(4).rounded(7).border(1).border_color(t.hairline).bg(t.chrome).overflow_hidden();
            card.child(h_flex().h(26).px(10).gap(8).items_center().justify_between().border_b(1).border_color(t.hairline)
              .child(h_flex().gap(6).items_center()
                .child(quietTag('SVG', t))
                .child(div().text_size(T_META).text_color(t.muted).child('Inline graphic')))
              .child(actionBtn(`inl-svg-src-${srcKey}`, showSrc ? 'Hide source' : 'Source', cx => {
                if (view.expandedInlineSources.has(srcKey)) view.expandedInlineSources.delete(srcKey);
                else view.expandedInlineSources.add(srcKey);
                cx.notify();
              }, t, { height: 20, px: 6, size: T_META, color: t.muted })));
            if (media?.relPath && media.isRaster) {
              const fit = fitMediaBox(media.width, media.height, maxInlineW - 20, 360);
              card.child(h_flex().w_full().justify_center().p(10)
                .child(image(media.relPath).w(fit.w).h(fit.h)));
            } else {
              card.child(div().p(10).text_size(T_META).text_color(t.muted).child('Inline SVG rasterizer unavailable.'));
            }
            if (showSrc) {
              card.child(div().border_t(1).border_color(t.hairline)
                .child(renderCodeBlock(blk.source, null, null, t)));
            }
            row.child(card);
          } else if (blk.type === 'chart' && blk.chart) {
            row.child(renderInlineChart(blk.chart, t, maxInlineW));
          } else if (blk.type === 'image') {
            const matchedArtId = resolveInlineImageArtifact(blk.src, s.detail?.artifacts || []);
            const media = (matchedArtId && s.mediaPaths.get(matchedArtId)) || s.inlineMedia.get(blk.key) || null;
            const card = v_flex().my(4).rounded(7).border(1).border_color(t.hairline).bg(t.chrome).overflow_hidden();
            if (media?.relPath && media.isRaster) {
              const fit = fitMediaBox(media.width, media.height, maxInlineW - 20, 420);
              card.child(h_flex().w_full().justify_center().p(10)
                .child(image(media.relPath).w(fit.w).h(fit.h)));
              const caption = blk.title || blk.alt || blk.src;
              if (caption || matchedArtId) {
                const capRow = h_flex().px(10).py(6).gap(8).items_center().justify_between().border_t(1).border_color(t.hairline)
                  .child(div().flex_1().min_w(0).truncate().text_size(T_META).text_color(t.muted).child(caption || ''));
                if (matchedArtId) {
                  capRow.child(actionBtn(`inl-img-open-${sec.id}-${bIdx}`, 'Open artifact ↗', cx => {
                    view.selectFile(cx, matchedArtId);
                  }, t, { height: 20, px: 6, size: T_META, color: t.accent }));
                }
                card.child(capRow);
              }
            } else {
              card.child(h_flex().px(10).py(8).gap(8).items_center().justify_between()
                .child(h_flex().gap(6).items_center().min_w(0).flex_1()
                  .child(quietTag('IMG', t))
                  .child(div().flex_1().min_w(0).truncate().text_size(T_UI).text_color(t.secondary)
                    .child(blk.alt || blk.src)))
                .when(/^https?:\/\//i.test(blk.src), el => el.child(actionBtn(`inl-img-ext-${sec.id}-${bIdx}`, 'Open URL ↗', cx => {
                  spawnAction(cx, acx => s.openRepoLink(acx, blk.src));
                }, t, { height: 20, px: 6, size: T_META, color: t.accent }))));
            }
            row.child(card);
          }
        });
      }

      doc.child(row);
    });
    return doc;
  }

  // 2. SVG — 2× Retina PNG via GPUI image()
  if (meta.kind === 'svg') {
    const media = s.mediaPaths.get(meta.id);
    const wrap = v_flex().gap(10).min_w(0);
    wrap.child(renderArtifactBar(view, artifact, t));

    if (media?.relPath && media.isRaster) {
      const fit = fitMediaBox(media.width, media.height, maxMediaW, 460);
      wrap.child(h_flex().w_full().justify_center().py(10)
        .child(div().w(fit.w).h(fit.h).rounded(8).overflow_hidden().border(1).border_color(t.hairline)
          .child(image(media.relPath).w(fit.w).h(fit.h))));
    } else {
      wrap.child(div().p(12).rounded(6).border(1).border_color(t.hairline).bg(t.chrome)
        .text_size(T_UI).text_color(t.muted)
        .child('SVG rasterizer (resvg / rsvg-convert / magick) unavailable on PATH.'));
    }
    return wrap;
  }

  // 3. Image
  if (meta.kind === 'image') {
    const media = s.mediaPaths.get(meta.id);
    const wrap = v_flex().gap(10).min_w(0);
    wrap.child(renderArtifactBar(view, artifact, t));
    if (media?.relPath) {
      const fit = fitMediaBox(media.width, media.height, maxMediaW, 480);
      wrap.child(h_flex().w_full().justify_center().py(8)
        .child(div().w(fit.w).h(fit.h).rounded(8).overflow_hidden().border(1).border_color(t.hairline)
          .child(image(media.relPath).w(fit.w).h(fit.h))));
    }
    return wrap;
  }

  // 4. Diff — unified bar + clickable commentable lines with inline badges
  if (meta.kind === 'diff') {
    const wrap = v_flex().gap(10).min_w(0);
    wrap.child(renderArtifactBar(view, artifact, t, { hint: 'Click any line to comment' }));
    wrap.child(div().rounded(6).border(1).border_color(t.hairline).overflow_hidden()
      .child(renderDiffBlock(artifact.text || '', view, meta.id, t, lineCommentCounts(allComments, meta.id))));
    return wrap;
  }

  // 5. HTML — unified bar + loopback browser preview card
  if (meta.kind === 'html') {
    const wrap = v_flex().gap(12).min_w(0);
    wrap.child(renderArtifactBar(view, artifact, t, {
      extraAction: actionBtn(`open-html-bar-${meta.id}`, 'Open in browser', cx => s.openHtmlArtifact(cx, artifact), t, {
        async: true, primary: true, height: 22, px: 9, size: T_META,
      }),
    }));
    wrap.child(v_flex().max_w(560).p(16).gap(8).rounded(8).border(1).border_color(t.hairline).bg(t.chrome)
      .child(div().text_size(T_UI).line_height(1.5).text_color(t.secondary)
        .child('Interactive HTML/CSS opens in your system browser via a short-lived local loopback preview (127.0.0.1).'))
      .child(h_flex().gap(8).pt(2)
        .child(actionBtn(`open-html-${meta.id}`, 'Open in browser', cx => s.openHtmlArtifact(cx, artifact), t, {
          async: true, subtle: true, height: 26, px: 10,
        }))));
    return wrap;
  }

  // 6. Mermaid — unified bar + rendered diagram + optional source
  if (meta.kind === 'mermaid') {
    const wrap = v_flex().gap(10).min_w(0);
    const companionMedia = meta.rendered_svg_id ? s.mediaPaths.get(meta.rendered_svg_id) : null;
    wrap.child(renderArtifactBar(view, artifact, t, {
      extraAction: actionBtn(`mmd-src-toggle-${meta.id}`, view.showMermaidSource ? 'Hide source' : 'Source', cx => {
        view.showMermaidSource = !view.showMermaidSource;
        cx.notify();
      }, t, { subtle: true, height: 22, px: 7, size: T_META, borderColor: t.hairline }),
    }));

    if (companionMedia?.relPath && companionMedia.isRaster) {
      const fit = fitMediaBox(companionMedia.width, companionMedia.height, maxMediaW, 460);
      wrap.child(h_flex().w_full().justify_center().py(8)
        .child(div().w(fit.w).h(fit.h).rounded(8).overflow_hidden().border(1).border_color(t.hairline)
          .child(image(companionMedia.relPath).w(fit.w).h(fit.h))));
    } else {
      wrap.child(renderNativeMermaidFallback(artifact.text || '', t));
    }

    if (view.showMermaidSource) {
      wrap.child(div().rounded(6).border(1).border_color(t.hairline).overflow_hidden()
        .child(renderCodeBlock(artifact.text || '', view, meta.id, t, lineCommentCounts(allComments, meta.id))));
    }
    return wrap;
  }

  // 7. Code / Text / JSON — exact same unified bar + clickable commentable lines with inline badges!
  const wrap = v_flex().gap(10).min_w(0);
  wrap.child(renderArtifactBar(view, artifact, t, { hint: 'Click any line to comment' }));
  wrap.child(div().rounded(6).border(1).border_color(t.hairline).overflow_hidden()
    .child(renderCodeBlock(artifact.text || '', view, meta.id, t, lineCommentCounts(allComments, meta.id))));
  return wrap;
}

function renderCodeBlock(text, view, artifactId, t, lineCounts = null) {
  const allLines = String(text || '').replace(/\r\n/g, '\n').split('\n');
  const lines = allLines.slice(0, 400);
  const box = v_flex().py(6).px(2).gap(0).bg(t.chrome);

  lines.forEach((line, idx) => {
    const lineNum = idx + 1;
    const lc = lineCounts?.get(lineNum) || null;
    const targeted = view && artifactId && (
      (view.commentAnchor?.artifact_id === artifactId && !view.commentAnchor?.section_id && view.commentAnchor?.line === lineNum)
      || (view.focusedAnchor?.artifact_id === artifactId && !view.focusedAnchor?.section_id && view.focusedAnchor?.line === lineNum)
    );
    const leftBorder = targeted ? t.accent
      : lc?.unresolved > 0 ? t.working
      : lc?.total > 0 ? t.borderStrong
      : t.transparent;
    const rowBg = targeted ? tint(t.accent, '12')
      : lc?.unresolved > 0 ? tint(t.working, '0a')
      : t.transparent;

    const lineEl = h_flex().w_full().gap(10).px(8).py(1.5).bg(rowBg)
      .border_l(2).border_color(leftBorder).items_center().min_w(0)
      .child(mono(div().w(30).flex_shrink_0().text_right().text_size(T_META)
        .text_color(targeted ? t.accent : t.muted).child(String(lineNum))))
      .child(mono(div().flex_1().min_w(0).text_size(T_UI).line_height(1.5)
        .text_color(t.foreground).child(line || ' ')));

    if (lc && lc.total > 0 && view && artifactId) {
      lineEl.child(actionBtn(`code-badge-${artifactId}-${lineNum}`, lc.unresolved > 0 ? `${lc.unresolved} open` : `${lc.total}`, cx => {
        view.jumpToAnchor(cx, { artifact_id: artifactId, line: lineNum, filterThreads: true });
      }, t, {
        subtle: true,
        height: 18,
        px: 5,
        size: T_META,
        color: lc.unresolved > 0 ? t.working : t.muted,
        borderColor: lc.unresolved > 0 ? tint(t.working, '40') : t.hairline,
      }));
    }

    if (view && artifactId) {
      box.child(Button.new(`code-ln-${artifactId}-${lineNum}`).w_full().justify_start()
        .hover(st => st.bg(t.hover))
        .on_click((_e, cx) => view.targetAnchor(cx, {
          anchor_type: 'line',
          artifact_id: artifactId,
          line: lineNum,
          quote: line.trim().slice(0, 100),
        }))
        .child(lineEl));
    } else {
      box.child(lineEl);
    }
  });

  if (allLines.length > 400) {
    box.child(div().pt(6).px(10).text_size(T_META).text_color(t.muted)
      .child(`Showing first 400 of ${allLines.length} lines`));
  }
  return box;
}

function renderInlineChart(chart, t, maxW = 680) {
  const barColors = [t.accent, t.done, t.working, t.secondary];
  const trackW = Math.max(120, Math.min(340, Math.round(maxW * 0.48)));
  const card = v_flex().my(4).p(12).gap(8).rounded(7).border(1).border_color(t.hairline).bg(t.chrome);
  if (chart.title) {
    card.child(h_flex().gap(6).items_center().justify_between()
      .child(h_flex().gap(6).items_center()
        .child(quietTag('CHART', t))
        .child(div().text_size(T_UI).font_semibold().text_color(t.foreground).child(chart.title)))
      .when(Boolean(chart.unit), el => el.child(mono(div().text_size(T_META).text_color(t.muted).child(chart.unit)))));
  }
  const rows = v_flex().gap(6);
  chart.items.forEach((it, idx) => {
    const col = barColors[idx % barColors.length];
    const fillW = Math.max(8, Math.round(trackW * it.ratio));
    rows.child(h_flex().gap(10).items_center().min_w(0)
      .child(div().w(168).flex_shrink_0().truncate().text_size(T_UI).text_color(t.secondary).child(it.label))
      .child(h_flex().w(trackW).h(14).rounded(4).bg(t.recessed).overflow_hidden().flex_shrink_0()
        .child(div().w(fillW).h(14).rounded(4).bg(col)))
      .child(mono(div().flex_1().min_w(0).text_right().text_size(T_META).font_medium().text_color(t.foreground).child(it.display))));
  });
  card.child(rows);
  return card;
}

function renderNativeMermaidFallback(source, t) {
  const { nodes, edges } = parseMermaidGraph(source);
  if (!edges.length && !nodes.length) {
    return div().p(12).text_size(T_UI).text_color(t.muted).child('Mermaid diagram preview unavailable.');
  }
  const wrap = v_flex().p(14).gap(8).rounded(8).border(1).border_color(t.hairline).bg(t.chrome);
  for (const e of edges) {
    wrap.child(h_flex().gap(8).items_center().flex_wrap()
      .child(div().px(10).py(5).rounded(5).border(1).border_color(t.borderStrong).bg(t.background).text_size(T_UI).text_color(t.foreground).child(e.fromLabel))
      .child(h_flex().gap(4).items_center()
        .child(div().text_size(T_META).text_color(t.muted).child('─'))
        .when(Boolean(e.label), el => el.child(mono(div().px(5).py(1).rounded(3).bg(t.recessed).text_size(T_META).text_color(t.secondary).child(e.label))))
        .child(div().text_size(T_META).text_color(t.accent).child('→')))
      .child(div().px(10).py(5).rounded(5).border(1).border_color(t.borderStrong).bg(t.background).text_size(T_UI).text_color(t.foreground).child(e.toLabel)));
  }
  return wrap;
}

function renderDiffBlock(diffText, view, artifactId, t, lineCounts = null) {
  const parsed = parseDiffLines(diffText, 400);
  const box = v_flex().py(6).px(2).gap(0).bg(t.chrome);
  for (const row of parsed.lines) {
    const isCodeRow = row.type === 'add' || row.type === 'del' || row.type === 'ctx';
    const lc = isCodeRow ? (lineCounts?.get(row.lineNum) || null) : null;
    const targeted = view && artifactId && isCodeRow && (
      (view.commentAnchor?.artifact_id === artifactId && !view.commentAnchor?.section_id && view.commentAnchor?.line === row.lineNum)
      || (view.focusedAnchor?.artifact_id === artifactId && !view.focusedAnchor?.section_id && view.focusedAnchor?.line === row.lineNum)
    );
    const leftBorder = targeted ? t.accent
      : lc?.unresolved > 0 ? t.working
      : lc?.total > 0 ? t.borderStrong
      : t.transparent;
    const rowBg = targeted ? tint(t.accent, '16')
      : row.type === 'add' ? tint(t.done, '12')
      : row.type === 'del' ? tint(t.blocked, '12')
      : row.type === 'hunk' ? tint(t.accent, '10')
      : t.transparent;
    const fg = row.type === 'add' ? t.done
      : row.type === 'del' ? t.blocked
      : row.type === 'hunk' ? t.accent
      : row.type === 'file' || row.type === 'meta' ? t.muted
      : t.foreground;

    const lineEl = h_flex().w_full().gap(10).px(8).py(1.5).bg(rowBg)
      .border_l(2).border_color(leftBorder).items_center().min_w(0)
      .child(mono(div().w(30).flex_shrink_0().text_right().text_size(T_META)
        .text_color(targeted ? t.accent : t.muted).child(String(row.lineNum))))
      .child(mono(div().flex_1().min_w(0).text_size(T_UI).line_height(1.5).text_color(fg).child(row.text || ' ')));

    if (lc && lc.total > 0 && view && artifactId) {
      lineEl.child(actionBtn(`diff-badge-${artifactId}-${row.idx}`, lc.unresolved > 0 ? `${lc.unresolved} open` : `${lc.total}`, cx => {
        view.jumpToAnchor(cx, { artifact_id: artifactId, line: row.lineNum, filterThreads: true });
      }, t, {
        subtle: true,
        height: 18,
        px: 5,
        size: T_META,
        color: lc.unresolved > 0 ? t.working : t.muted,
        borderColor: lc.unresolved > 0 ? tint(t.working, '40') : t.hairline,
      }));
    }

    if (view && artifactId) {
      box.child(Button.new(`diff-ln-${artifactId}-${row.idx}`).w_full().justify_start()
        .hover(st => st.bg(t.hover))
        .on_click((_e, cx) => view.targetAnchor(cx, {
          anchor_type: 'line',
          artifact_id: artifactId,
          line: row.lineNum,
          quote: row.text.trim().slice(0, 100),
        }))
        .child(lineEl));
    } else {
      box.child(lineEl);
    }
  }
  if (parsed.truncated) {
    box.child(div().pt(6).px(10).text_size(T_META).text_color(t.muted)
      .child(`Showing first 400 of ${parsed.total} lines`));
  }
  return box;
}

// =========================================================================
// 5. RIGHT RAIL (Action Bar + Live Agent Target Picker + Threaded Replies)
// =========================================================================

function renderRightRail(view, t) {
  const s = view.store;
  const b = s.detail.bundle;
  const allThreads = groupThreads(b.comments || []);
  const openThreadCount = allThreads.filter(({ root }) => !root.resolved).length;
  const forkLabel = s.config.preferred_agent ? `Fork → ${s.config.preferred_agent}` : 'Fork agent';
  const rail = v_flex().w(304).flex_shrink_0().h_full().bg(t.chrome).border_l(1).border_color(t.hairline).overflow_hidden();

  // ---- Compact Action Header ----
  const actions = v_flex().p(10).gap(6).border_b(1).border_color(t.hairline).flex_shrink_0();

  actions.child(h_flex().gap(6)
    .child(actionBtn('act-approve', '✓ Approve', cx => s.submitReview(cx, 'approve'), t, {
      async: true, subtle: true, height: 26, color: t.done, borderColor: t.hairline, disabled: s.busy,
    }).flex_1())
    .child(actionBtn('act-changes', 'Changes', cx => s.submitReview(cx, 'changes_requested'), t, {
      async: true, subtle: true, height: 26, color: t.blocked, borderColor: t.hairline, disabled: s.busy,
    }).flex_1()));

  const totalThreads = allThreads.length;
  actions.child(h_flex().gap(6)
    .child(actionBtn('act-send-agent', `→ Agent${openThreadCount ? ` (${openThreadCount})` : ''} ▾`, cx => {
      view.agentPickerOpen = !view.agentPickerOpen;
      cx.notify();
    }, t, {
      primary: openThreadCount > 0 && !view.agentPickerOpen,
      subtle: openThreadCount === 0 || view.agentPickerOpen,
      height: 26,
      disabled: s.busy || totalThreads === 0,
    }).flex_1())
    .child(actionBtn('act-fork-agent', forkLabel, cx => s.forkToMyAgent(cx), t, {
      async: true, subtle: true, height: 26, color: t.secondary, borderColor: t.hairline,
    }).flex_1()));

  // Inline Live Agent Picker (works even when Herdr Share tab is fullscreen!)
  if (view.agentPickerOpen) {
    const activeSpace = spaces().find(sp => sp.active);
    const liveAgents = rankTargetAgents(agents(), {
      activeSpaceId: activeSpace?.id || null,
      sourceTerminal: b.context?.source_terminal || null,
    });
    const sendAll = openThreadCount === 0;
    const picker = v_flex().p(6).gap(2).rounded(6).border(1).border_color(t.borderStrong).bg(t.background);
    picker.child(h_flex().px(6).py(3).justify_between().items_center()
      .child(div().text_size(T_META).font_medium().text_color(t.muted)
        .child(sendAll ? `Send all ${totalThreads} thread(s) to:` : `Send ${openThreadCount} open thread(s) to:`))
      .child(actionBtn('close-agent-picker', '×', cx => { view.agentPickerOpen = false; cx.notify(); }, t, { height: 18, px: 4, size: T_META, color: t.muted })));

    if (!liveAgents.length) {
      picker.child(div().px(6).py(6).text_size(T_META).text_color(t.muted)
        .child('No running agents found. Start one or click Fork agent.'));
    } else {
      for (const ag of liveAgents.slice(0, 8)) {
        const dotCol = ag.status === 'working' ? t.working : ag.status === 'blocked' ? t.blocked : t.done;
        const progName = ag.program?.name || ag.app || 'Agent';
        const isSource = b.context?.source_terminal && ag.address === b.context.source_terminal;
        picker.child(Button.new(`send-to-${ag.address}`).w_full().px(6).py(5).rounded(4)
          .hover(st => st.bg(t.hover))
          .on_click((_e, cx) => {
            view.agentPickerOpen = false;
            cx.notify();
            spawnAction(cx, acx => s.sendFeedbackToAgent(acx, ag.address, { allComments: sendAll }));
          })
          .child(h_flex().w_full().gap(6).items_center().min_w(0)
            .child(statusDot(dotCol, 6))
            .child(div().flex_1().min_w(0).truncate().text_size(T_UI).text_color(t.foreground)
              .child(`${progName} · ${ag.space_name || 'space'}`))
            .when(isSource, el => el.child(quietTag('origin', t, t.accent)))
            .child(mono(div().flex_shrink_0().text_size(T_META).text_color(t.muted).child(ag.address)))));
      }
    }
    actions.child(picker);
  }

  actions.child(h_flex().gap(4).items_center().pt(1)
    .child(div().text_size(T_META).text_color(t.muted).child('Copy as:'))
    .child(actionBtn('exp-jira', 'Jira', cx => s.exportAndCopy(cx, 'jira'), t, { async: true, height: 20, px: 5, size: T_META, color: t.muted }))
    .child(div().text_size(T_META).text_color(t.hairline).child('·'))
    .child(actionBtn('exp-gitlab', 'GitLab', cx => s.exportAndCopy(cx, 'gitlab'), t, { async: true, height: 20, px: 5, size: T_META, color: t.muted }))
    .child(div().text_size(T_META).text_color(t.hairline).child('·'))
    .child(actionBtn('exp-conf', 'Confluence', cx => s.exportAndCopy(cx, 'confluence'), t, { async: true, height: 20, px: 5, size: T_META, color: t.muted })));

  rail.child(actions);

  // ---- Scope & Filter Bar (All files | This file + Open filter) ----
  const orderedArts = artifactDisplayOrder(s.detail.artifacts || []);
  const artMap = new Map(orderedArts.map(a => [a.meta.id, a]));
  const activeArt = artMap.get(s.activeArtifactId) || orderedArts[0] || null;

  const statusFiltered = view.onlyUnresolved
    ? allThreads.filter(({ root }) => !root.resolved)
    : allThreads;
  const fileThreadsCount = statusFiltered.filter(th => th.root.anchor?.artifact_id === s.activeArtifactId).length;

  const scopeTab = (id, label, active, onClick) => Button.new(id).h(32).px(2)
    .border_b(2).border_color(active ? t.accent : t.transparent)
    .text_size(T_UI).font_medium()
    .text_color(active ? t.foreground : t.muted)
    .hover(st => st.text_color(t.foreground))
    .on_click((_e, cx) => { cx.stop_propagation(); onClick(cx); })
    .child(label);

  const fBar = h_flex().px(12).h(32).items_center().justify_between().border_b(1).border_color(t.hairline).flex_shrink_0();
  fBar.child(h_flex().gap(10).items_center()
    .child(scopeTab('scope-all', `All (${statusFiltered.length})`, view.threadScope === 'all' && !view.focusedAnchor?.filterThreads, cx => {
      view.threadScope = 'all';
      if (view.focusedAnchor?.filterThreads) view.focusedAnchor = null;
      cx.notify();
    }))
    .child(scopeTab('scope-file', `This file (${fileThreadsCount})`, view.threadScope === 'file' && !view.focusedAnchor?.filterThreads, cx => {
      view.threadScope = 'file';
      if (view.focusedAnchor?.filterThreads) view.focusedAnchor = null;
      cx.notify();
    })));
  fBar.child(actionBtn('toggle-unresolved', view.onlyUnresolved ? 'Open only' : 'All status', cx => {
    view.onlyUnresolved = !view.onlyUnresolved;
    cx.notify();
  }, t, { height: 20, px: 6, size: T_META, color: view.onlyUnresolved ? t.working : t.muted }));
  rail.child(fBar);

  // Active anchor focus chip (shown when user clicked a specific section/line badge or sidebar anchor)
  const anchorFiltering = Boolean(view.focusedAnchor?.filterThreads);
  if (anchorFiltering) {
    const fArt = artMap.get(view.focusedAnchor.artifact_id);
    const fLabel = anchorDisplayLabel(view.focusedAnchor, fArt);
    rail.child(h_flex().px(12).h(26).gap(6).items_center().justify_between()
      .bg(tint(t.accent, '10')).border_b(1).border_color(t.hairline).flex_shrink_0()
      .child(mono(div().flex_1().min_w(0).truncate().text_size(T_META).text_color(t.accent)
        .child(`${fArt ? `${fArt.meta.label} · ` : ''}${fLabel}`)))
      .child(actionBtn('clear-anchor-filter', 'Show all ×', cx => view.clearAnchorFocus(cx), t, {
        height: 18, px: 5, size: T_META, color: t.secondary,
      })));
  }

  // Filter threads by active scope or anchor focus
  let visibleThreads = statusFiltered;
  if (anchorFiltering) {
    visibleThreads = statusFiltered.filter(th => threadMatchesAnchor(th, view.focusedAnchor));
  } else if (view.threadScope === 'file' && s.activeArtifactId) {
    visibleThreads = statusFiltered.filter(th => th.root.anchor?.artifact_id === s.activeArtifactId);
  }

  const renderThreadCard = ({ root: c, replies }, idx, total, showFilePrefix) => {
    const art = artMap.get(c.anchor?.artifact_id) || null;
    const anchorLabel = anchorDisplayLabel(c.anchor, art);
    const isReplyingHere = view.replyTo?.id === c.id;
    const matchesFocus = Boolean(view.focusedAnchor && threadMatchesAnchor({ root: c, replies }, view.focusedAnchor));
    const cleanQuote = String(c.anchor?.quote || '').replace(/\s+/g, ' ').trim();
    const headingText = c.anchor?.section_id
      ? (art?.meta?.sections || []).find(sec => sec.id === c.anchor.section_id)?.heading || ''
      : '';
    const showQuote = Boolean(cleanQuote && cleanQuote !== headingText && cleanQuote !== art?.meta?.label);

    const item = v_flex().pl(10).pr(12).py(10).gap(5)
      .border_l(2).border_color(isReplyingHere || matchesFocus ? t.accent : t.transparent)
      .bg(isReplyingHere ? tint(t.accent, '0c') : matchesFocus ? tint(t.accent, '06') : t.transparent)
      .border_b(1).border_color(idx < total - 1 ? t.hairline : t.transparent);

    item.child(h_flex().gap(6).items_center().justify_between()
      .child(h_flex().gap(6).items_center().min_w(0)
        .child(div().text_size(T_UI).font_semibold().text_color(c.resolved ? t.muted : t.foreground).child(c.author))
        .child(mono(div().text_size(T_META).text_color(t.muted).child(`v${c.rev} · ${formatAge(c.created_at_ms)}`))))
      .child(h_flex().gap(2).items_center().flex_shrink_0()
        .child(actionBtn(`reply-${c.id}`, 'Reply', cx => view.startReply(cx, c), t, {
          height: 18, px: 5, size: T_META, color: isReplyingHere ? t.accent : t.muted,
        }))
        .child(actionBtn(`res-${c.id}`, c.resolved ? 'Reopen' : 'Resolve', cx => s.toggleResolve(cx, c), t, {
          async: true, height: 18, px: 5, size: T_META, color: c.resolved ? t.muted : t.done,
        }))));

    // Clickable anchor link — jumps center pane directly to this file + section/line!
    const jumpLabel = showFilePrefix && art ? `${art.meta.label} · ${anchorLabel}` : anchorLabel;
    item.child(Button.new(`jump-th-${c.id}`).self_start().max_w_full().px(5).py(2).rounded(4)
      .bg(t.recessed)
      .hover(st => st.bg(t.hover))
      .on_click((_e, cx) => {
        cx.stop_propagation();
        view.jumpToAnchor(cx, {
          artifact_id: c.anchor?.artifact_id || s.activeArtifactId,
          section_id: c.anchor?.section_id || null,
          line: typeof c.anchor?.line === 'number' && !c.anchor?.section_id ? c.anchor.line : null,
          fileOnly: !c.anchor?.section_id && c.anchor?.line == null,
          filterThreads: false,
        });
      })
      .child(mono(div().truncate().text_size(T_META).text_color(matchesFocus ? t.accent : t.secondary)
        .child(`↗ ${jumpLabel}`))));

    if (showQuote) {
      item.child(div().pl(8).my(1).border_l(2).border_color(t.borderStrong)
        .text_size(T_META).text_color(t.muted).truncate().child(cleanQuote));
    }
    item.child(div().text_size(T_UI).line_height(1.5)
      .text_color(c.resolved ? t.muted : t.secondary).child(c.body));

    // Indented nested replies
    if (replies.length) {
      const repList = v_flex().mt(4).ml(4).pl(10).gap(6).border_l(1).border_color(t.borderStrong);
      for (const rep of replies) {
        repList.child(v_flex().gap(2)
          .child(h_flex().gap(6).items_center()
            .child(div().text_size(T_UI).font_medium().text_color(t.foreground).child(rep.author))
            .child(mono(div().text_size(T_META).text_color(t.muted).child(formatAge(rep.created_at_ms)))))
          .child(div().text_size(T_UI).line_height(1.48).text_color(t.secondary).child(rep.body)));
      }
      item.child(repList);
    }
    return item;
  };

  const list = v_flex().id('hs-comments-scroll').flex_1().min_h(0).overflow_y_scrollbar();
  if (!visibleThreads.length) {
    const emptyMsg = anchorFiltering
      ? 'No threads on this anchor yet. Write a note below.'
      : view.threadScope === 'file'
        ? `No threads on ${activeArt?.meta?.label || 'this file'} yet. Click + Comment or click any line/section.`
        : 'No comments yet. Click + Comment on any file, section, or line.';
    list.child(div().p(14).text_size(T_UI).line_height(1.45).text_color(t.muted).child(emptyMsg));
  } else if (view.threadScope === 'all' && !anchorFiltering) {
    // Group by file so the reviewer immediately sees what belongs where
    const groups = groupThreadsByArtifact(visibleThreads, orderedArts);
    for (const g of groups) {
      const isCurrentFile = g.artifactId && g.artifactId === s.activeArtifactId;
      list.child(Button.new(`th-grp-${g.artifactId || 'general'}`).w_full().px(12).py(6)
        .bg(isCurrentFile ? tint(t.accent, '0c') : t.recessed)
        .border_b(1).border_color(t.hairline)
        .hover(st => st.bg(t.hover))
        .on_click((_e, cx) => {
          if (g.artifactId) view.selectFile(cx, g.artifactId);
        })
        .child(h_flex().w_full().gap(6).items_center().min_w(0)
          .when(Boolean(g.kind), el => el.child(mono(div().flex_shrink_0().text_size(T_META).font_medium()
            .text_color(isCurrentFile ? t.accent : t.muted).child(kindBadge(g.kind)))))
          .child(div().flex_1().min_w(0).truncate().text_size(T_META).font_semibold()
            .text_color(isCurrentFile ? t.foreground : t.secondary).child(g.label))
          .child(mono(div().flex_shrink_0().text_size(T_META).text_color(t.muted).child(String(g.threads.length))))));
      g.threads.forEach((th, idx) => list.child(renderThreadCard(th, idx, g.threads.length, false)));
    }
  } else {
    visibleThreads.forEach((th, idx) => list.child(renderThreadCard(th, idx, visibleThreads.length, false)));
  }
  rail.child(list);

  // ---- Docked Composer (ALWAYS shows fixed 20px target row — unambiguous + zero layout shift!) ----
  const comp = v_flex().p(10).gap(6).border_t(1).border_color(t.hairline).flex_shrink_0();
  const targetRow = h_flex().h(20).gap(6).items_center().justify_between().min_w(0);
  if (view.replyTo) {
    const rArt = artMap.get(view.replyTo.anchor?.artifact_id);
    const rLoc = anchorDisplayLabel(view.replyTo.anchor, rArt);
    targetRow
      .child(mono(div().flex_1().min_w(0).truncate().text_size(T_META).text_color(t.accent)
        .child(`Reply to ${view.replyTo.author} · ${rLoc}`)))
      .child(actionBtn('clear-reply', '×', cx => { view.replyTo = null; cx.notify(); }, t, { height: 18, px: 4, color: t.muted }));
  } else if (view.commentAnchor) {
    const a = view.commentAnchor;
    const aArt = artMap.get(a.artifact_id) || activeArt;
    const aLoc = anchorDisplayLabel(a, aArt);
    targetRow
      .child(mono(div().flex_1().min_w(0).truncate().text_size(T_META).text_color(t.accent)
        .child(`On ${aArt ? `${aArt.meta.label} · ` : ''}${aLoc}`)))
      .child(actionBtn('clear-anchor', '×', cx => { view.commentAnchor = null; cx.notify(); }, t, { height: 18, px: 4, color: t.muted }));
  } else {
    targetRow.child(mono(div().flex_1().min_w(0).truncate().text_size(T_META).text_color(t.muted)
      .child(`On ${activeArt ? `${activeArt.meta.label} · File note` : 'bundle'}`)));
  }
  comp.child(targetRow);

  comp.child(div().p(8).rounded(6).border(1).border_color(t.hairline).bg(t.input)
    .child(Textarea.new(view.commentInput).w_full().text_size(T_UI)));
  comp.child(h_flex().justify_end()
    .child(actionBtn('post-comment', view.replyTo ? 'Reply' : 'Comment', cx => view.submitComment(cx), t, {
      primary: true, height: 26, px: 12, size: T_UI, disabled: s.busy || !view.commentInput.value().trim(),
    })));
  rail.child(comp);

  return rail;
}

// =========================================================================
// 6. SHARE COMPOSER & SETTINGS
// =========================================================================

function renderShareComposer(view, t) {
  const s = view.store;
  const peersList = uniquePeers(s.peers);
  const wrap = v_flex().id('hs-composer-scroll').flex_1().min_h(0).overflow_y_scrollbar().px(28).py(22).gap(14);
  const inner = v_flex().max_w(720).w_full().gap(14);

  inner.child(h_flex().justify_between().items_center()
    .child(div().text_size(T_TITLE).font_semibold().text_color(t.foreground).child('Share plan bundle'))
    .child(actionBtn('comp-cancel', '← Back', cx => { view.mode = 'hub'; cx.notify(); }, t)));

  const field = (label, inputEl) => v_flex().gap(4)
    .child(div().text_size(T_UI).font_medium().text_color(t.secondary).child(label))
    .child(div().px(9).py(6).rounded(6).border(1).border_color(t.hairline).bg(t.input).child(inputEl));

  inner.child(field('Title', Input.new(view.shareTitle).w_full()));
  inner.child(field('Summary', Textarea.new(view.shareSummary).w_full().text_size(T_UI)));

  inner.child(h_flex().gap(12)
    .child(field('Jira key', Input.new(view.shareJira).w_full()).flex_1())
    .child(field('Recipients (@handles)', Input.new(view.shareRecipients).w_full()).flex_1())
    .child(field('Update bundle ID (vN+1)', Input.new(view.shareUpdateId).w_full()).flex_1()));

  if (peersList.length) {
    const quickPeers = h_flex().gap(6).items_center().flex_wrap();
    quickPeers.child(div().text_size(T_META).text_color(t.muted).child('Online:'));
    for (const p of peersList) {
      const picked = s.selectedRecipients.has(p.handle);
      quickPeers.child(actionBtn(`pick-peer-${p.peer_id}`, `${picked ? '✓ ' : ''}${p.handle}`, cx => {
        if (picked) s.selectedRecipients.delete(p.handle);
        else s.selectedRecipients.add(p.handle);
        cx.notify();
      }, t, { subtle: true, height: 22, px: 8, size: T_META, color: picked ? t.accent : t.secondary, borderColor: picked ? t.accent : t.hairline }));
    }
    inner.child(quickPeers);
  }

  const candBox = v_flex().rounded(6).border(1).border_color(t.hairline).bg(t.chrome).overflow_hidden();
  candBox.child(h_flex().px(12).py(8).justify_between().items_center().border_b(1).border_color(t.hairline)
    .child(div().text_size(T_UI).font_medium().text_color(t.foreground).child('Discovered artifacts'))
    .child(actionBtn('rescan-capture', 'Rescan', cx => s.loadCapture(cx), t, { async: true, height: 20, px: 6, size: T_META })));

  const cands = s.capture?.candidates || [];
  if (!cands.length) {
    candBox.child(div().p(12).text_size(T_UI).text_color(t.muted)
      .child('No auto-discovered files in current workspace. Add a path below or let an agent build a bundle with `herdr-share draft`.'));
  }
  cands.forEach((c, idx) => {
    const checked = s.selectedCandidates.has(idx);
    candBox.child(Button.new(`cand-${idx}`).w_full().px(12).py(7)
      .border_b(idx < cands.length - 1 ? 1 : 0).border_color(t.hairline)
      .bg(checked ? t.selected : t.transparent)
      .hover(st => st.bg(checked ? t.selected : t.hover))
      .on_click((_e, cx) => {
        if (checked) s.selectedCandidates.delete(idx);
        else s.selectedCandidates.add(idx);
        cx.notify();
      })
      .child(h_flex().gap(8).items_center().w_full()
        .child(mono(div().w(16).text_size(T_UI).text_color(checked ? t.accent : t.muted).child(checked ? '✓' : '·')))
        .child(mono(div().w(32).text_size(T_META).font_medium().text_color(t.muted).child(kindBadge(c.kind))))
        .child(div().flex_1().min_w(0).truncate().text_size(T_UI).text_color(t.foreground).child(c.label))
        .child(mono(div().text_size(T_META).text_color(t.muted).child(`${c.source} · ${formatBytes(c.bytes)}`)))));
  });
  inner.child(candBox);

  inner.child(field('Additional file path (.md, .mmd, .svg, .png, .diff, .html)', Input.new(view.shareExtraFile).w_full()));

  inner.child(h_flex().gap(8).pt(4)
    .child(actionBtn('comp-publish', s.busy ? 'Publishing…' : 'Publish & copy URI', cx => view.submitShare(cx), t, {
      primary: true, height: 30, px: 14, disabled: s.busy,
    }))
    .child(actionBtn('comp-back', 'Cancel', cx => { view.mode = 'hub'; cx.notify(); }, t, { subtle: true, height: 30, px: 12 })));

  wrap.child(inner);
  return wrap;
}

function renderSettingsPane(view, t) {
  const s = view.store;
  const wrap = v_flex().id('hs-settings-scroll').flex_1().min_h(0).overflow_y_scrollbar().px(28).py(22).gap(14);
  const inner = v_flex().max_w(520).w_full().gap(14);

  inner.child(div().text_size(T_TITLE).font_semibold().text_color(t.foreground).child('Settings'));
  inner.child(div().text_size(T_UI).line_height(1.5).text_color(t.muted)
    .child('Configure your team relay and which coding agent opens when you click Fork agent.'));

  const field = (label, inputEl) => v_flex().gap(4)
    .child(div().text_size(T_UI).font_medium().text_color(t.secondary).child(label))
    .child(div().px(9).py(6).rounded(6).border(1).border_color(t.hairline).bg(t.input).child(inputEl));

  inner.child(field('Relay URL', Input.new(view.cfgServer).w_full()));
  inner.child(field('Handle', Input.new(view.cfgHandle).w_full()));
  inner.child(field('Preferred fork agent (e.g. omp, agy, claude, codex)', Input.new(view.cfgAgent).w_full()));

  // Quick-pick installed agents (always includes omp + Herdr's knownAgents)
  const agentChoices = ['omp'];
  for (const a of s.knownAgentsList || []) {
    if (a?.installed && a.key && !agentChoices.includes(a.key)) agentChoices.push(a.key);
  }
  const agentRow = h_flex().gap(6).items_center().flex_wrap();
  agentRow.child(div().text_size(T_META).text_color(t.muted).child('Quick pick:'));
  for (const key of agentChoices.slice(0, 8)) {
    const active = view.cfgAgent.value().trim().toLowerCase() === key.toLowerCase();
    agentRow.child(actionBtn(`cfg-agent-${key}`, key, cx => {
      view.cfgAgent.set_value(key);
      cx.notify();
    }, t, { subtle: true, height: 22, px: 8, size: T_META, color: active ? t.accent : t.secondary, borderColor: active ? t.accent : t.hairline }));
  }
  inner.child(agentRow);

  inner.child(field('Bearer token (optional)', Input.new(view.cfgToken).w_full()));

  inner.child(h_flex().gap(8).pt(4)
    .child(actionBtn('cfg-save', 'Save & reconnect', cx => view.saveSettings(cx), t, { primary: true, height: 28, px: 14 }))
    .child(actionBtn('cfg-cancel', 'Back', cx => { view.mode = 'hub'; cx.notify(); }, t, { subtle: true, height: 28, px: 12 })));

  inner.child(v_flex().mt(6).p(12).gap(4).rounded(6).border(1).border_color(t.hairline).bg(t.chrome)
    .child(mono(div().text_size(T_META).text_color(t.secondary)
      .child(`Connection: ${s.online ? 'online' : 'offline'} · transport: ${s.wsConnected ? 'websocket' : 'polling'}`)))
    .child(mono(div().text_size(T_META).text_color(t.muted)
      .child('CLI: `herdr-share config --set-agent omp` · Skill: `herdr-share install-skill`'))));

  wrap.child(inner);
  return wrap;
}
