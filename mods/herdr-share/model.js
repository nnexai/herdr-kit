// Pure view-model helpers for mods/herdr-share (tested directly with node --test).

export function cleanBundleId(raw) {
  const s = String(raw || '').trim();
  if (!s) return '';
  if (s.startsWith('herdr-share://')) {
    return s.slice('herdr-share://'.length).replace(/^\/+/, '').split('/')[0] || '';
  }
  const idx = s.lastIndexOf('/view/');
  if (idx >= 0) {
    return s.slice(idx + 6).split('?')[0].replace(/\/+$/, '');
  }
  return s;
}

export function formatBytes(bytes) {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return '0 B';
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

export function formatAge(tsMs, now = Date.now()) {
  const diff = Math.max(0, Math.floor((now - Number(tsMs || 0)) / 1000));
  if (diff < 15) return 'now';
  if (diff < 60) return `${diff}s`;
  if (diff < 3600) return `${Math.floor(diff / 60)}m`;
  if (diff < 86400) return `${Math.floor(diff / 3600)}h`;
  return `${Math.floor(diff / 86400)}d`;
}

export function kindBadge(kind) {
  switch (kind) {
    case 'markdown': return 'MD';
    case 'mermaid': return 'MMD';
    case 'svg': return 'SVG';
    case 'image': return 'IMG';
    case 'diff': return 'DIFF';
    case 'code': return 'CODE';
    case 'html': return 'HTML';
    case 'json': return 'JSON';
    default: return 'TXT';
  }
}

export function statusBadge(status) {
  switch (status) {
    case 'approved': return { label: 'Approved', role: 'done' };
    case 'changes_requested': return { label: 'Changes requested', role: 'blocked' };
    case 'archived': return { label: 'Archived', role: 'muted' };
    default: return { label: 'Open', role: 'accent' };
  }
}

/**
 * Parse a `repo://path/to/file.rs#L12-34` URI into structured parts.
 */
export function parseRepoUri(uri) {
  if (typeof uri !== 'string' || !uri.startsWith('repo://')) return null;
  const rest = uri.slice('repo://'.length);
  const [relPath, hash] = rest.split('#');
  if (!relPath || relPath.includes('..') || relPath.startsWith('/')) return null;
  let startLine = null;
  let endLine = null;
  if (hash) {
    const clean = hash.replace(/^L/i, '');
    const [a, b] = clean.split('-');
    const na = parseInt(a, 10);
    const nb = parseInt(b, 10);
    if (Number.isFinite(na)) startLine = na;
    if (Number.isFinite(nb)) endLine = nb;
  }
  return { relPath, startLine, endLine };
}

/**
 * Build a GitLab permalink for a parsed `repo://` URI when a local checkout isn't available.
 */
export function gitlabPermalink(context, parsed) {
  const base = context?.gitlab_base_url;
  if (!base || !parsed?.relPath) return null;
  const ref = context?.base_sha || context?.branch || 'main';
  const lineFrag = parsed.startLine
    ? `#L${parsed.startLine}${parsed.endLine ? `-${parsed.endLine}` : ''}`
    : '';
  return `${base.replace(/\/+$/, '')}/-/blob/${ref}/${parsed.relPath}${lineFrag}`;
}

/**
 * Parse a unified diff into typed lines for native GPUI rendering.
 */
export function parseDiffLines(diffText, maxLines = 450) {
  const raw = String(diffText || '').replace(/\r\n/g, '\n');
  if (!raw.trim()) return { lines: [], truncated: false, total: 0 };
  const all = raw.split('\n');
  const sliced = all.slice(0, maxLines);
  let oldLn = 0;
  let newLn = 0;
  const lines = sliced.map((text, idx) => {
    let type = 'ctx';
    let num = idx + 1;
    if (text.startsWith('diff --git ') || text.startsWith('index ')) {
      type = 'meta';
    } else if (text.startsWith('+++') || text.startsWith('---')) {
      type = 'file';
    } else if (text.startsWith('@@')) {
      type = 'hunk';
      const m = text.match(/@@ -(\d+)(?:,\d+)? \+(\d+)/);
      if (m) {
        oldLn = parseInt(m[1], 10);
        newLn = parseInt(m[2], 10);
      }
    } else if (text.startsWith('+')) {
      type = 'add';
      num = newLn || idx + 1;
      newLn += 1;
    } else if (text.startsWith('-')) {
      type = 'del';
      num = oldLn || idx + 1;
      oldLn += 1;
    } else {
      num = newLn || idx + 1;
      if (oldLn > 0) oldLn += 1;
      if (newLn > 0) newLn += 1;
    }
    return { idx: idx + 1, lineNum: num, type, text };
  });
  return { lines, truncated: all.length > maxLines, total: all.length };
}

/**
 * Pick the best display artifact when a Mermaid artifact has a companion rendered SVG.
 */
export function artifactDisplayOrder(artifacts) {
  const list = Array.isArray(artifacts) ? artifacts : [];
  // Prefer primary markdown first, then diagrams/diffs/images/html
  const score = a => {
    if (a?.meta?.primary) return 0;
    const k = a?.meta?.kind;
    if (k === 'markdown') return 1;
    if (k === 'svg') return 2;
    if (k === 'diff') return 3;
    if (k === 'image') return 4;
    if (k === 'code') return 5;
    if (k === 'mermaid') return 6;
    if (k === 'html') return 7;
    return 8;
  };
  return [...list].sort((a, b) => score(a) - score(b));
}

/**
 * Filter comments by artifact and resolution state.
 */
export function filterComments(comments, { artifactId = null, onlyUnresolved = false, sectionId = null } = {}) {
  const list = Array.isArray(comments) ? comments : [];
  return list.filter(c => {
    if (onlyUnresolved && c.resolved) return false;
    if (artifactId && c.anchor?.artifact_id && c.anchor.artifact_id !== artifactId) return false;
    if (sectionId && c.anchor?.section_id !== sectionId) return false;
    return true;
  });
}

/**
 * Count root comment threads per section id for a given artifact.
 */
export function sectionCommentCounts(comments, artifactId) {
  const counts = new Map();
  for (const c of comments || []) {
    if (c.parent_id) continue;
    if (artifactId && c.anchor?.artifact_id !== artifactId) continue;
    const sec = c.anchor?.section_id;
    if (!sec) continue;
    const prev = counts.get(sec) || { total: 0, unresolved: 0 };
    prev.total += 1;
    if (!c.resolved) prev.unresolved += 1;
    counts.set(sec, prev);
  }
  return counts;
}

/**
 * Count root comment threads per line number for line-based artifacts (diff, code, json, text).
 */
export function lineCommentCounts(comments, artifactId) {
  const counts = new Map();
  for (const c of comments || []) {
    if (c.parent_id) continue;
    if (artifactId && c.anchor?.artifact_id !== artifactId) continue;
    if (c.anchor?.section_id) continue;
    const ln = c.anchor?.line;
    if (typeof ln !== 'number' || !Number.isFinite(ln)) continue;
    const prev = counts.get(ln) || { total: 0, unresolved: 0 };
    prev.total += 1;
    if (!c.resolved) prev.unresolved += 1;
    counts.set(ln, prev);
  }
  return counts;
}

/**
 * Human-readable anchor label using real Markdown section headings when available.
 */
export function anchorDisplayLabel(anchor, artifact = null) {
  if (anchor?.section_id) {
    const sec = (artifact?.meta?.sections || []).find(s => s.id === anchor.section_id);
    return `§ ${sec?.heading || anchor.section_id}`;
  }
  if (typeof anchor?.line === 'number' && Number.isFinite(anchor.line)) {
    return `L${anchor.line}`;
  }
  return 'File note';
}

/**
 * Build a per-artifact comment outline ("what was commented where") for the left sidebar.
 */
export function artifactCommentSummary(comments, artifacts) {
  const threads = groupThreads(comments || []);
  const byArt = new Map();
  const artMap = new Map((artifacts || []).map(a => [a.meta.id, a]));

  for (const art of artifacts || []) {
    byArt.set(art.meta.id, {
      artifactId: art.meta.id,
      totalThreads: 0,
      openThreads: 0,
      anchorMap: new Map(),
    });
  }

  for (const { root: c } of threads) {
    const artId = c.anchor?.artifact_id;
    if (!artId || !byArt.has(artId)) continue;
    const entry = byArt.get(artId);
    const art = artMap.get(artId);
    const isOpen = !c.resolved;
    entry.totalThreads += 1;
    if (isOpen) entry.openThreads += 1;

    const sectionId = c.anchor?.section_id || null;
    const line = !sectionId && typeof c.anchor?.line === 'number' ? c.anchor.line : null;
    const key = sectionId ? `sec:${sectionId}` : line != null ? `line:${line}` : 'file';
    let anc = entry.anchorMap.get(key);
    if (!anc) {
      const label = anchorDisplayLabel(c.anchor, art);
      const rawQuote = String(c.anchor?.quote || '').replace(/\s+/g, ' ').trim();
      const preview = line != null && rawQuote ? rawQuote.slice(0, 42) : '';
      anc = {
        key,
        artifactId: artId,
        sectionId,
        line,
        fileOnly: !sectionId && line == null,
        label,
        preview,
        totalCount: 0,
        openCount: 0,
      };
      entry.anchorMap.set(key, anc);
    }
    anc.totalCount += 1;
    if (isOpen) anc.openCount += 1;
  }

  const result = new Map();
  for (const [artId, entry] of byArt.entries()) {
    const art = artMap.get(artId);
    const secIndex = new Map((art?.meta?.sections || []).map((s, idx) => [s.id, idx]));
    const anchors = [...entry.anchorMap.values()].sort((a, b) => {
      if (a.fileOnly !== b.fileOnly) return a.fileOnly ? -1 : 1;
      if (a.sectionId && b.sectionId) {
        return (secIndex.get(a.sectionId) ?? 999) - (secIndex.get(b.sectionId) ?? 999);
      }
      if (a.line != null && b.line != null) return a.line - b.line;
      return a.label.localeCompare(b.label);
    });
    result.set(artId, {
      artifactId: artId,
      totalThreads: entry.totalThreads,
      openThreads: entry.openThreads,
      anchors,
    });
  }
  return result;
}

/**
 * Group threads by artifact in display order so the right rail clearly maps discussions to files.
 */
export function groupThreadsByArtifact(threads, artifacts) {
  const ordered = artifactDisplayOrder(artifacts || []);
  const groups = [];
  const byArtId = new Map();
  for (const art of ordered) {
    const g = {
      artifactId: art.meta.id,
      artifact: art,
      label: art.meta.label,
      kind: art.meta.kind,
      threads: [],
    };
    byArtId.set(art.meta.id, g);
    groups.push(g);
  }
  const general = {
    artifactId: null,
    artifact: null,
    label: 'General',
    kind: null,
    threads: [],
  };
  for (const th of threads || []) {
    const artId = th.root?.anchor?.artifact_id;
    const g = artId ? byArtId.get(artId) : null;
    if (g) g.threads.push(th);
    else general.threads.push(th);
  }
  const out = groups.filter(g => g.threads.length > 0);
  if (general.threads.length > 0) out.push(general);
  return out;
}

/**
 * Check whether a grouped thread matches an active anchor filter/highlight.
 */
export function threadMatchesAnchor(thread, filter) {
  if (!filter || !thread?.root) return true;
  const a = thread.root.anchor || {};
  if (filter.artifact_id && a.artifact_id !== filter.artifact_id) return false;
  if (filter.section_id) return a.section_id === filter.section_id;
  if (typeof filter.line === 'number') return !a.section_id && a.line === filter.line;
  if (filter.fileOnly) return !a.section_id && a.line == null;
  return true;
}

/**
 * Build the initial prompt when a reviewer clicks "Fork → My Agent" to probe a colleague's plan.
 */
export function buildForkAgentPrompt(detail) {
  const b = detail?.bundle;
  if (!b) return '';
  const files = (detail.artifacts || [])
    .filter(a => a.local_path)
    .map(a => `- ${a.meta.label} (${a.meta.kind}): ${a.local_path}`)
    .join('\n');
  const unresolved = (b.comments || []).filter(c => !c.resolved);
  const notes = unresolved.length
    ? `\nOpen review threads (${unresolved.length}):\n` +
      unresolved.slice(0, 8).map(c => `- ${c.author}: ${c.body}`).join('\n')
    : '';
  return [
    `I am pair-reviewing a shared implementation plan from ${b.author}: "${b.title}" (${b.id}, rev v${detail.rev}).`,
    b.summary ? `Summary: ${b.summary}` : '',
    b.context?.branch ? `Branch: ${b.context.branch} (${b.context.base_sha || 'HEAD'})` : '',
    files ? `\nMaterialized plan artifacts on disk (read these first):\n${files}` : '',
    notes,
    `\nPlease read the plan artifacts and inspect the local repository so we can stress-test assumptions, spot edge cases, and draft concrete feedback.`,
  ]
    .filter(Boolean)
    .join('\n');
}

/**
 * Build a WebSocket URL from an HTTP(S) server URL + handle/machine/token.
 */
export function buildWsUrl(serverUrl, { handle = '@dev', machine = 'herdr', token = null } = {}) {
  const base = String(serverUrl || '').trim().replace(/\/+$/, '');
  if (!base) return null;
  let wsBase = base;
  if (wsBase.startsWith('https://')) wsBase = 'wss://' + wsBase.slice(8);
  else if (wsBase.startsWith('http://')) wsBase = 'ws://' + wsBase.slice(7);
  else if (!wsBase.startsWith('ws://') && !wsBase.startsWith('wss://')) wsBase = 'ws://' + wsBase;
  const params = [
    `handle=${encodeURIComponent(handle)}`,
    `machine=${encodeURIComponent(machine)}`,
  ];
  if (token) params.push(`token=${encodeURIComponent(token)}`);
  return `${wsBase}/ws?${params.join('&')}`;
}

/**
 * Fit an image or rasterized SVG cleanly inside maxW x maxH while preserving aspect ratio.
 */
export function fitMediaBox(width, height, maxW = 720, maxH = 420) {
  const w = Number(width || 0);
  const h = Number(height || 0);
  if (!Number.isFinite(w) || !Number.isFinite(h) || w <= 0 || h <= 0) {
    return { w: Math.min(maxW, 640), h: Math.min(maxH, 280) };
  }
  const scale = Math.min(1, maxW / w, maxH / h);
  return {
    w: Math.max(80, Math.round(w * scale)),
    h: Math.max(60, Math.round(h * scale)),
  };
}

/**
 * Lightweight Mermaid flowchart parser for native GPUI fallback rendering when no rasterizer is installed.
 */
export function parseMermaidGraph(source) {
  const nodes = [];
  const edges = [];
  const seen = new Set();
  const parseNode = raw => {
    const s = String(raw || '').trim().replace(/;$/, '');
    for (const [open, close] of [['[', ']'], ['(', ')'], ['{', '}']]) {
      const a = s.indexOf(open);
      const b = s.lastIndexOf(close);
      if (a >= 0 && b > a) {
        const id = s.slice(0, a).trim();
        const label = s.slice(a + 1, b).trim().replace(/^["[\](){}]+|["[\](){}]+$/g, '').trim();
        return { id: id || label, label: label || id };
      }
    }
    return { id: s, label: s };
  };
  for (const rawLine of String(source || '').split('\n')) {
    const line = rawLine.trim();
    if (!line || /^(%%|flowchart|graph|sequenceDiagram|subgraph|end\b)/.test(line)) continue;
    const arrow = ['-->', '->>', '-.->', '==>', '->'].find(a => line.includes(a));
    if (!arrow) continue;
    const idx = line.indexOf(arrow);
    const left = line.slice(0, idx);
    let right = line.slice(idx + arrow.length).trim();
    let label = '';
    if (right.startsWith('|')) {
      const endBar = right.indexOf('|', 1);
      if (endBar > 0) {
        label = right.slice(1, endBar).trim();
        right = right.slice(endBar + 1).trim();
      }
    } else if (right.includes(':')) {
      const colon = right.indexOf(':');
      label = right.slice(colon + 1).trim();
      right = right.slice(0, colon).trim();
    }
    const l = parseNode(left);
    const r = parseNode(right);
    if (l.id && !seen.has(l.id)) { seen.add(l.id); nodes.push(l); }
    if (r.id && !seen.has(r.id)) { seen.add(r.id); nodes.push(r); }
    if (l.id && r.id) edges.push({ from: l.id, to: r.id, fromLabel: l.label, toLabel: r.label, label });
  }
  return { nodes, edges };
}

/**
 * Deduplicate connected peers by handle (e.g. one person with multiple Herdr tabs open).
 */
export function uniquePeers(peers) {
  const byHandle = new Map();
  for (const p of peers || []) {
    if (!p?.handle) continue;
    const prev = byHandle.get(p.handle);
    if (!prev || (!prev.focus && p.focus)) {
      byHandle.set(p.handle, p);
    }
  }
  return [...byHandle.values()];
}

/**
 * Remove the leading markdown heading line (`# ...`) from a section body because
 * we render uniform, fixed-height section headers natively (preventing giant H1s
 * and zero-jump hover actions).
 */
export function stripLeadingHeading(body) {
  const lines = String(body || '').replace(/\r\n/g, '\n').split('\n');
  if (lines.length && /^\s*#{1,4}\s+/.test(lines[0])) {
    lines.shift();
    while (lines.length && !lines[0].trim()) lines.shift();
  }
  return lines.join('\n').trimEnd();
}

/**
 * Group flat comments into root threads with ordered nested replies (via `parent_id`).
 */
export function groupThreads(comments) {
  const list = Array.isArray(comments) ? comments : [];
  const byId = new Map();
  const roots = [];
  for (const c of list) {
    byId.set(c.id, { root: c, replies: [] });
  }
  for (const c of list) {
    if (c.parent_id && byId.has(c.parent_id)) {
      byId.get(c.parent_id).replies.push(c);
    } else {
      roots.push(byId.get(c.id));
    }
  }
  return roots;
}

/**
 * Rank live Herdr agents for the "Send → Agent" picker:
 * 1) bundle's original source_terminal, 2) agents in active space, 3) idle/done before working.
 */
export function rankTargetAgents(agentsList, { activeSpaceId = null, sourceTerminal = null } = {}) {
  const list = Array.isArray(agentsList) ? agentsList : [];
  const score = a => {
    let s = 0;
    if (sourceTerminal && a.address === sourceTerminal) s -= 100;
    if (activeSpaceId && a.space === activeSpaceId) s -= 20;
    if (a.status === 'idle' || a.status === 'done') s -= 5;
    return s;
  };
  return [...list].sort((a, b) => score(a) - score(b));
}

/**
 * Resolve argv for "Fork agent" using an explicit `preferredAgent` (e.g. "omp", "agy", "claude")
 * matched against `herdr.knownAgents()`, falling back to direct command tokens if configured.
 */
export function resolveForkAgentArgv(preferredAgent, knownAgentsList) {
  const list = (Array.isArray(knownAgentsList) ? knownAgentsList : [])
    .filter(a => a && Array.isArray(a.run) && a.run.length);
  const pref = String(preferredAgent || '').trim();
  if (pref) {
    const low = pref.toLowerCase();
    const matched = list.find(a =>
      String(a.key || '').toLowerCase() === low
      || String(a.name || '').toLowerCase() === low
      || String(a.run[0] || '').toLowerCase() === low
      || String(a.name || '').toLowerCase().includes(low)
    );
    if (matched) return { argv: matched.run, label: matched.name || matched.key || pref };
    const tokens = pref.split(/\s+/).filter(Boolean);
    if (tokens.length) return { argv: tokens, label: tokens[0] };
  }
  const installed = list.find(a => a.installed) || list[0];
  if (installed) return { argv: installed.run, label: installed.name || installed.key || installed.run[0] };
  return { argv: null, label: 'default agent' };
}

/**
 * Deterministic 32-bit FNV-1a hex hash for content-addressed inline Markdown media keys.
 */
export function shortHash(input) {
  let h = 0x811c9dc5;
  const s = String(input || '');
  for (let i = 0; i < s.length; i += 1) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 0x01000193) >>> 0;
  }
  return `${h.toString(16).padStart(8, '0')}-${s.length.toString(16)}`;
}

/**
 * Parse a declarative inline `chart` / `graph` / `bar` fenced block into normalized bar rows.
 * Supports either JSON (`{ title, unit, bars: [{ label, value }] }`) or simple `Label: number` lines.
 */
export function parseInlineChart(source) {
  const raw = String(source || '').trim();
  if (!raw) return null;

  let title = '';
  let unit = '';
  const items = [];

  if (raw.startsWith('{')) {
    try {
      const obj = JSON.parse(raw);
      title = String(obj.title || '').trim();
      unit = String(obj.unit || '').trim();
      const rows = Array.isArray(obj.bars) ? obj.bars : Array.isArray(obj.items) ? obj.items : [];
      for (const r of rows) {
        const val = Number(r?.value);
        if (r?.label && Number.isFinite(val)) {
          items.push({ label: String(r.label), value: val, note: r.note ? String(r.note) : '' });
        }
      }
    } catch {
      return null;
    }
  } else {
    for (const rawLine of raw.split('\n')) {
      const line = rawLine.trim();
      if (!line || line.startsWith('#') || line.startsWith('//')) continue;
      const colon = line.indexOf(':');
      if (colon <= 0) continue;
      const k = line.slice(0, colon).trim();
      const v = line.slice(colon + 1).trim();
      const low = k.toLowerCase();
      if (low === 'title') { title = v; continue; }
      if (low === 'unit') { unit = v; continue; }
      const m = v.match(/^(-?\d+(?:\.\d+)?)\s*(.*)$/);
      if (m) {
        const num = parseFloat(m[1]);
        const suffix = (m[2] || '').trim();
        if (Number.isFinite(num)) {
          items.push({ label: k, value: num, note: suffix });
        }
      }
    }
  }

  if (!items.length) return null;
  const maxVal = Math.max(...items.map(it => Math.abs(it.value)), 0.0001);
  return {
    title,
    unit,
    items: items.map(it => ({
      ...it,
      ratio: Math.max(0.03, Math.min(1, Math.abs(it.value) / maxVal)),
      display: it.note ? `${it.value} ${it.note}` : unit ? `${it.value} ${unit}` : String(it.value),
    })),
  };
}

/**
 * Split a Markdown string into ordered prose and inline rich blocks:
 * - `markdown`: normal prose, tables, lists, regular code blocks
 * - `mermaid`: fenced ```mermaid / ```mmd diagrams
 * - `svg`: fenced ```svg inline vector graphics
 * - `chart`: fenced ```chart / ```graph / ```bar bar charts
 * - `image`: standalone `![alt](src)` image embeds
 */
export function splitMarkdownBlocks(md) {
  const lines = String(md || '').replace(/\r\n/g, '\n').split('\n');
  const blocks = [];
  let proseBuf = [];

  const flushProse = () => {
    const text = proseBuf.join('\n').trim();
    if (text) blocks.push({ type: 'markdown', text });
    proseBuf = [];
  };

  let inFence = false;
  let fenceChar = '`';
  let fenceLen = 3;
  let specialKind = null; // 'mermaid' | 'svg' | 'chart' | null
  let specialLines = [];

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const trimmed = line.trim();

    if (!inFence) {
      const open = trimmed.match(/^(`{3,}|~{3,})\s*([A-Za-z0-9_-]*)/);
      if (open) {
        inFence = true;
        fenceChar = open[1][0];
        fenceLen = open[1].length;
        const lang = (open[2] || '').toLowerCase();
        if (lang === 'mermaid' || lang === 'mmd') {
          flushProse();
          specialKind = 'mermaid';
          specialLines = [];
          continue;
        }
        if (lang === 'svg') {
          flushProse();
          specialKind = 'svg';
          specialLines = [];
          continue;
        }
        if (lang === 'chart' || lang === 'graph' || lang === 'bar') {
          flushProse();
          specialKind = 'chart';
          specialLines = [];
          continue;
        }
        specialKind = null;
        proseBuf.push(line);
        continue;
      }

      // Standalone Markdown image line: ![alt](src "optional title")
      const img = trimmed.match(/^!\[([^\]]*)\]\(\s*(?:<([^>]+)>|([^\s)]+))(?:\s+"([^"]*)")?\s*\)$/);
      if (img) {
        flushProse();
        const alt = (img[1] || '').trim();
        const src = (img[2] || img[3] || '').trim();
        const title = (img[4] || '').trim();
        blocks.push({
          type: 'image',
          alt,
          src,
          title,
          key: `img-${shortHash(src)}`,
        });
        continue;
      }

      proseBuf.push(line);
    } else {
      const closeRe = new RegExp(`^${fenceChar}{${fenceLen},}\\s*$`);
      if (closeRe.test(trimmed)) {
        if (specialKind) {
          const source = specialLines.join('\n').trim();
          if (source) {
            if (specialKind === 'chart') {
              const chart = parseInlineChart(source);
              if (chart) {
                blocks.push({ type: 'chart', source, chart, key: `cht-${shortHash(source)}` });
              } else {
                proseBuf.push('```text', source, '```');
              }
            } else if (specialKind === 'mermaid') {
              blocks.push({ type: 'mermaid', source, key: `mmd-${shortHash(source)}` });
            } else if (specialKind === 'svg') {
              blocks.push({ type: 'svg', source, key: `svg-${shortHash(source)}` });
            }
          }
          specialKind = null;
          specialLines = [];
        } else {
          proseBuf.push(line);
        }
        inFence = false;
        continue;
      }

      if (specialKind) specialLines.push(line);
      else proseBuf.push(line);
    }
  }

  // Handle unclosed special fence gracefully
  if (specialKind && specialLines.length) {
    proseBuf.push(`\`\`\`${specialKind}`, ...specialLines, '```');
  }
  flushProse();
  return blocks;
}

/**
 * Resolve a Markdown inline image `src` (e.g. `architecture.svg`, `./flow.mmd`, `artifact://a2`)
 * against the bundle's artifacts, returning the displayable SVG/Image artifact ID if found.
 */
export function resolveInlineImageArtifact(src, artifacts) {
  const raw = String(src || '').trim();
  if (!raw || /^https?:\/\//i.test(raw) || raw.startsWith('data:')) return null;
  const list = Array.isArray(artifacts) ? artifacts : [];

  let matched = null;
  if (raw.startsWith('artifact://')) {
    const id = raw.slice('artifact://'.length).trim();
    matched = list.find(a => a.meta?.id === id) || null;
  } else {
    const cleaned = raw.replace(/^\.\//, '');
    const base = cleaned.split('/').pop();
    matched = list.find(a => a.meta?.name === cleaned || a.meta?.name === base) || null;
  }
  if (!matched) return null;
  if (matched.meta.kind === 'mermaid' && matched.meta.rendered_svg_id) {
    return matched.meta.rendered_svg_id;
  }
  if (matched.meta.kind === 'svg' || matched.meta.kind === 'image') {
    return matched.meta.id;
  }
  return null;
}
