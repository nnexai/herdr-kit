import test from 'node:test';
import assert from 'node:assert/strict';
import {
  cleanBundleId,
  formatBytes,
  kindBadge,
  statusBadge,
  parseRepoUri,
  gitlabPermalink,
  parseDiffLines,
  artifactDisplayOrder,
  filterComments,
  sectionCommentCounts,
  lineCommentCounts,
  anchorDisplayLabel,
  artifactCommentSummary,
  groupThreadsByArtifact,
  threadMatchesAnchor,
  buildForkAgentPrompt,
  buildWsUrl,
  fitMediaBox,
  parseMermaidGraph,
  stripLeadingHeading,
  groupThreads,
  rankTargetAgents,
  resolveForkAgentArgv,
  parseInlineChart,
  splitMarkdownBlocks,
  resolveInlineImageArtifact,
} from '../mods/herdr-share/model.js';

test('cleanBundleId strips herdr-share:// and /view/ URLs', () => {
  assert.equal(cleanBundleId('herdr-share://hs-abc123'), 'hs-abc123');
  assert.equal(cleanBundleId('http://share.corp:8787/view/hs-xyz999?rev=2'), 'hs-xyz999');
  assert.equal(cleanBundleId('  hs-raw001  '), 'hs-raw001');
});

test('parseRepoUri and gitlabPermalink handle line ranges safely', () => {
  const parsed = parseRepoUri('repo://crates/gateway/src/store.rs#L24-40');
  assert.deepEqual(parsed, {
    relPath: 'crates/gateway/src/store.rs',
    startLine: 24,
    endLine: 40,
  });
  assert.equal(parseRepoUri('repo://../etc/passwd'), null);
  const url = gitlabPermalink(
    { gitlab_base_url: 'https://gitlab.corp.internal/platform/gateway/', base_sha: 'abc1234' },
    parsed,
  );
  assert.equal(url, 'https://gitlab.corp.internal/platform/gateway/-/blob/abc1234/crates/gateway/src/store.rs#L24-40');
});

test('parseDiffLines categorizes hunks, additions, deletions, and line numbers', () => {
  const diff = [
    'diff --git a/a.rs b/a.rs',
    '--- a/a.rs',
    '+++ b/a.rs',
    '@@ -10,2 +10,3 @@',
    ' fn keep() {}',
    '-fn old() {}',
    '+fn fresh() {}',
  ].join('\n');
  const { lines, truncated } = parseDiffLines(diff);
  assert.equal(truncated, false);
  assert.equal(lines[0].type, 'meta');
  assert.equal(lines[3].type, 'hunk');
  assert.equal(lines[4].type, 'ctx');
  assert.equal(lines[4].lineNum, 10);
  assert.equal(lines[5].type, 'del');
  assert.equal(lines[5].lineNum, 11);
  assert.equal(lines[6].type, 'add');
  assert.equal(lines[6].lineNum, 11);
});

test('artifactDisplayOrder puts primary markdown first, then diagrams/diffs/html', () => {
  const ordered = artifactDisplayOrder([
    { meta: { id: 'a4', kind: 'html', primary: false } },
    { meta: { id: 'a3', kind: 'diff', primary: false } },
    { meta: { id: 'a2', kind: 'svg', primary: false } },
    { meta: { id: 'a1', kind: 'markdown', primary: true } },
  ]);
  assert.deepEqual(ordered.map(a => a.meta.id), ['a1', 'a2', 'a3', 'a4']);
});

test('sectionCommentCounts and filterComments aggregate correctly', () => {
  const comments = [
    { id: 'c1', resolved: false, anchor: { artifact_id: 'a1', section_id: 'risks' } },
    { id: 'c2', resolved: true, anchor: { artifact_id: 'a1', section_id: 'risks' } },
    { id: 'c3', resolved: false, anchor: { artifact_id: 'a2', section_id: 'diff' } },
  ];
  const counts = sectionCommentCounts(comments, 'a1');
  assert.deepEqual(counts.get('risks'), { total: 2, unresolved: 1 });
  assert.equal(filterComments(comments, { onlyUnresolved: true }).length, 2);
  assert.equal(filterComments(comments, { artifactId: 'a1', onlyUnresolved: true }).length, 1);
});

test('buildForkAgentPrompt and buildWsUrl produce expected values', () => {
  const prompt = buildForkAgentPrompt({
    rev: 2,
    bundle: {
      id: 'hs-demo01',
      title: 'Redis Sessions',
      author: '@alice',
      summary: 'Dual write',
      context: { branch: 'feat/redis', base_sha: 'deadbeef' },
      comments: [{ author: '@bob', body: 'Check TTL', resolved: false }],
    },
    artifacts: [{ meta: { label: 'Plan', kind: 'markdown' }, local_path: '/tmp/plan.md' }],
  });
  assert.match(prompt, /Redis Sessions/);
  assert.match(prompt, /\/tmp\/plan\.md/);
  assert.match(prompt, /Check TTL/);

  assert.equal(
    buildWsUrl('http://127.0.0.1:8787/', { handle: '@alice', machine: 'dev', token: 'tok' }),
    'ws://127.0.0.1:8787/ws?handle=%40alice&machine=dev&token=tok',
  );
  assert.equal(formatBytes(2048), '2.0 KB');
  assert.equal(kindBadge('mermaid'), 'MMD');
  assert.equal(statusBadge('approved').role, 'done');

  assert.deepEqual(fitMediaBox(1480, 740, 740, 440), { w: 740, h: 370 });
  const graph = parseMermaidGraph('flowchart LR\n  A[Client] -->|WS| B[(Redis Cluster)]\n');
  assert.equal(graph.nodes.length, 2);
  assert.equal(graph.nodes[1].label, 'Redis Cluster');
  assert.equal(graph.edges[0].label, 'WS');
});

test('stripLeadingHeading, groupThreads, rankTargetAgents, and resolveForkAgentArgv', () => {
  assert.equal(stripLeadingHeading('## Problem\n\nBody line'), 'Body line');
  assert.equal(stripLeadingHeading('# Only Heading'), '');

  const threads = groupThreads([
    { id: 'c1', body: 'root' },
    { id: 'c2', parent_id: 'c1', body: 'reply 1' },
    { id: 'c3', body: 'second root' },
  ]);
  assert.equal(threads.length, 2);
  assert.equal(threads[0].replies.length, 1);
  assert.equal(threads[0].replies[0].id, 'c2');

  const ranked = rankTargetAgents(
    [
      { address: 't1', space: 'other', status: 'working' },
      { address: 't2', space: 'active', status: 'idle' },
      { address: 't3', space: 'other', status: 'idle' },
    ],
    { activeSpaceId: 'active', sourceTerminal: 't3' },
  );
  assert.deepEqual(ranked.map(a => a.address), ['t3', 't2', 't1']);

  const forkOmp = resolveForkAgentArgv('omp', [
    { key: 'claude', name: 'Claude Code', run: ['claude'], installed: true },
    { key: 'omp', name: 'OMP', run: ['omp'], installed: true },
  ]);
  assert.deepEqual(forkOmp.argv, ['omp']);
  const forkCustom = resolveForkAgentArgv('omp', [
    { key: 'claude', name: 'Claude Code', run: ['claude'], installed: true },
  ]);
  assert.deepEqual(forkCustom.argv, ['omp']);
});

test('lineCommentCounts, anchorDisplayLabel, artifactCommentSummary, groupThreadsByArtifact, and threadMatchesAnchor', () => {
  const artifacts = [
    { meta: { id: 'a1', label: 'Implementation RFC', kind: 'markdown', primary: true, sections: [{ id: 'open-q', heading: 'Open Questions' }] } },
    { meta: { id: 'a2', label: 'Config', kind: 'json', primary: false } },
  ];
  const comments = [
    { id: 'c1', resolved: false, anchor: { artifact_id: 'a1', section_id: 'open-q', line: 42 } },
    { id: 'c2', parent_id: 'c1', resolved: false, anchor: { artifact_id: 'a1', section_id: 'open-q' } },
    { id: 'c3', resolved: false, anchor: { artifact_id: 'a2', line: 5, quote: '"read_timeout_ms": 15,' } },
    { id: 'c4', resolved: true, anchor: { artifact_id: 'a2' } },
  ];

  // Replies do not inflate counts, and section comments with line numbers do not count as line comments
  assert.deepEqual(sectionCommentCounts(comments, 'a1').get('open-q'), { total: 1, unresolved: 1 });
  assert.equal(lineCommentCounts(comments, 'a1').size, 0);
  assert.deepEqual(lineCommentCounts(comments, 'a2').get(5), { total: 1, unresolved: 1 });

  assert.equal(anchorDisplayLabel({ section_id: 'open-q' }, artifacts[0]), '§ Open Questions');
  assert.equal(anchorDisplayLabel({ line: 5 }, artifacts[1]), 'L5');
  assert.equal(anchorDisplayLabel({}, artifacts[1]), 'File note');

  const summary = artifactCommentSummary(comments, artifacts);
  assert.equal(summary.get('a1').openThreads, 1);
  assert.equal(summary.get('a1').anchors[0].label, '§ Open Questions');
  assert.equal(summary.get('a2').totalThreads, 2);
  assert.equal(summary.get('a2').openThreads, 1);
  assert.deepEqual(summary.get('a2').anchors.map(a => a.label), ['File note', 'L5']);

  const threads = groupThreads(comments);
  const grouped = groupThreadsByArtifact(threads, artifacts);
  assert.deepEqual(grouped.map(g => g.artifactId), ['a1', 'a2']);
  assert.equal(grouped[0].threads.length, 1);
  assert.equal(grouped[1].threads.length, 2);

  assert.equal(threadMatchesAnchor(threads[1], { artifact_id: 'a2', line: 5 }), true);
  assert.equal(threadMatchesAnchor(threads[2], { artifact_id: 'a2', line: 5 }), false);
  assert.equal(threadMatchesAnchor(threads[2], { artifact_id: 'a2', fileOnly: true }), true);
});

test('splitMarkdownBlocks, parseInlineChart, and resolveInlineImageArtifact handle rich inline MD embeds', () => {
  const md = [
    'Intro paragraph.',
    '',
    '```mermaid',
    'flowchart LR',
    '  A[Client] --> B[Relay]',
    '```',
    '',
    '```chart',
    'title: Latency p99',
    'unit: ms',
    'Memory: 0.49',
    'Redis: 2.10',
    '```',
    '',
    '![Relay Flow](./architecture.mmd "End-to-end flow")',
    '',
    '```rust',
    'fn normal_code() {}',
    '```',
    '',
    '```svg',
    '<svg viewBox="0 0 100 40"><rect width="100" height="40"/></svg>',
    '```',
  ].join('\n');

  const blocks = splitMarkdownBlocks(md);
  assert.deepEqual(blocks.map(b => b.type), ['markdown', 'mermaid', 'chart', 'image', 'markdown', 'svg']);
  assert.equal(blocks[2].chart.title, 'Latency p99');
  assert.equal(blocks[2].chart.items.length, 2);
  assert.equal(blocks[2].chart.items[1].ratio, 1);
  assert.equal(blocks[3].alt, 'Relay Flow');
  assert.equal(blocks[3].src, './architecture.mmd');
  assert.equal(blocks[3].title, 'End-to-end flow');
  assert.match(blocks[4].text, /fn normal_code/);

  const arts = [
    { meta: { id: 'a1', name: 'architecture.mmd', kind: 'mermaid', rendered_svg_id: 'a2' } },
    { meta: { id: 'a2', name: 'architecture.svg', kind: 'svg' } },
    { meta: { id: 'a3', name: 'shot.png', kind: 'image' } },
  ];
  assert.equal(resolveInlineImageArtifact('./architecture.mmd', arts), 'a2');
  assert.equal(resolveInlineImageArtifact('architecture.svg', arts), 'a2');
  assert.equal(resolveInlineImageArtifact('artifact://a3', arts), 'a3');
  assert.equal(resolveInlineImageArtifact('https://example.com/x.png', arts), null);

  const jsonChart = parseInlineChart('{"title":"CPU","unit":"%","bars":[{"label":"A","value":25},{"label":"B","value":50}]}');
  assert.equal(jsonChart.items[0].ratio, 0.5);
  assert.equal(jsonChart.items[1].display, '50 %');
});
