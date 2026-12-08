import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  assignFlowchartRanks,
  balanceCurveSegments,
  cleanMermaidLabel,
  extractMermaidNodeKey,
  matchEdgeEndpointIds,
  mermaidToExcalidrawSkeletons,
  pickContrastTextColor,
  pruneCloseWaypoints,
  simplifyPolyline,
} from '../src/components/notes/diagramTemplates.ts';

test('assignFlowchartRanks handles cycles without inflating ranks or creating empty layers', () => {
  const nodes = ['A', 'B', 'C', 'D', 'E', 'F', 'G', 'H'];
  const edges = [
    { from: 'A', to: 'B' },
    { from: 'B', to: 'C' },
    { from: 'B', to: 'D' },
    { from: 'D', to: 'E' },
    { from: 'E', to: 'F' },
    { from: 'F', to: 'D' }, // cycle back-edge
    { from: 'F', to: 'G' },
    { from: 'G', to: 'H' },
    { from: 'H', to: 'C' },
  ];
  const ranks = assignFlowchartRanks(nodes, edges);
  assert.equal(ranks.get('A'), 0);
  assert.equal(ranks.get('B'), 1);
  assert.equal(ranks.get('D'), 2);
  assert.equal(ranks.get('E'), 3);
  assert.equal(ranks.get('F'), 4);
  assert.equal(ranks.get('G'), 5);
  assert.equal(ranks.get('H'), 6);
  assert.equal(ranks.get('C'), 7);

  // Ranks must be contiguous 0..max with zero empty gaps
  const vals = [...new Set(ranks.values())].sort((a, b) => a - b);
  assert.deepEqual(vals, [0, 1, 2, 3, 4, 5, 6, 7]);
});

test('mermaidToExcalidrawSkeletons strips quoted edge labels and routes back/skip edges cleanly', () => {
  const code = [
    'flowchart TD',
    '  A[Visit App] --> B{Logged In?}',
    '  B -->|"Yes"| C[Enter App]',
    '  B -->|"No"| D[Redirect SSO]',
    '  D --> E[Enter Credentials]',
    '  E --> F{Auth Passed?}',
    '  F -->|"No"| D',
    '  F -->|"Yes"| G[Issue Ticket]',
    '  G --> H[Verify Ticket]',
    '  H --> C',
  ].join('\n');

  const skeletons = mermaidToExcalidrawSkeletons(code);
  const byId = new Map(skeletons.filter((s) => typeof s.id === 'string').map((s) => [s.id, s]));

  // Vertical order matches flow without empty gap or inverted rows
  assert.ok(byId.get('mf-A').y < byId.get('mf-B').y);
  assert.ok(byId.get('mf-B').y < byId.get('mf-D').y);
  assert.ok(byId.get('mf-D').y < byId.get('mf-E').y);
  assert.ok(byId.get('mf-E').y < byId.get('mf-F').y);
  assert.ok(byId.get('mf-F').y < byId.get('mf-G').y);
  assert.ok(byId.get('mf-G').y < byId.get('mf-H').y);
  assert.ok(byId.get('mf-H').y < byId.get('mf-C').y);

  // No giant vertical gap between B and D
  const gapBD = byId.get('mf-D').y - (byId.get('mf-B').y + byId.get('mf-B').height);
  assert.ok(gapBD > 20 && gapBD < 150, `unexpected vertical gap B->D: ${gapBD}`);

  // Edge labels have quotes stripped
  const arrows = skeletons.filter((s) => s.type === 'arrow');
  const labels = arrows.map((a) => a.label?.text).filter(Boolean);
  assert.deepEqual(labels.sort(), ['No', 'No', 'Yes', 'Yes']);

  // Cycle back-edge F->D and skip-edge B->C use multi-point detour routing
  const backArrow = arrows.find((a) => a.start?.id === 'mf-F' && a.end?.id === 'mf-D');
  const skipArrow = arrows.find((a) => a.start?.id === 'mf-B' && a.end?.id === 'mf-C');
  assert.ok(backArrow && Array.isArray(backArrow.points) && backArrow.points.length >= 4);
  assert.ok(skipArrow && Array.isArray(skipArrow.points) && skipArrow.points.length >= 4);
  assert.deepEqual(backArrow.roundness, { type: 2 });
});

test('cleanMermaidLabel unquotes, normalizes <br/> tags, and decodes entities', () => {
  assert.equal(cleanMermaidLabel('"Yes"'), 'Yes');
  assert.equal(cleanMermaidLabel("'No'"), 'No');
  assert.equal(cleanMermaidLabel('Line 1<br/>Line 2<br>Line 3'), 'Line 1\nLine 2\nLine 3');
  assert.equal(cleanMermaidLabel('A &amp; B'), 'A & B');
});

test('simplifyPolyline collapses collinear segments and retains corners', () => {
  const straight = [
    [10, 0],
    [10, 25],
    [10, 50],
    [10, 100],
  ];
  assert.deepEqual(simplifyPolyline(straight, 3), [
    [10, 0],
    [10, 100],
  ]);

  const bypass = [
    [120, 180],
    [60, 220],
    [20, 260],
    [20, 500],
    [20, 860],
    [80, 900],
  ];
  const out = simplifyPolyline(bypass, 4);
  assert.ok(out.length >= 4 && out.length <= 5, `expected 4-5 waypoints, got ${out.length}`);
  assert.deepEqual(out[0], [120, 180]);
  assert.deepEqual(out[out.length - 1], [80, 900]);

  const pruned = pruneCloseWaypoints(
    [
      [120, 180],
      [20, 250],
      [18, 258], // micro-stub close to corner
      [18, 860],
      [22, 868], // micro-stub close to bottom corner
      [80, 900],
    ],
    24,
  );
  assert.deepEqual(pruned, [
    [120, 180],
    [20, 250],
    [18, 860],
    [80, 900],
  ]);

  const balanced = balanceCurveSegments(pruned, 80);
  // Long middle vertical span (610px) receives 2 corner-balancing anchors
  assert.equal(balanced.length, 6);
  assert.deepEqual(balanced[0], [120, 180]);
  assert.deepEqual(balanced[balanced.length - 1], [80, 900]);
});

test('matchEdgeEndpointIds and extractMermaidNodeKey handle prefixed and underscored IDs', () => {
  assert.equal(extractMermaidNodeKey('yiDiagram4-flowchart-auth_check-9'), 'auth_check');
  assert.equal(extractMermaidNodeKey('probe5-classId-User-0'), 'User');
  assert.equal(extractMermaidNodeKey('probe4-state-Idle-4'), 'Idle');

  const keys = ['auth', 'auth_check', 'next_node', 'A', 'B'];
  assert.deepEqual(matchEdgeEndpointIds('yiDiagram1-L_A_B_0', keys), ['A', 'B']);
  assert.deepEqual(matchEdgeEndpointIds('L_auth_check_next_node_0', keys), ['auth_check', 'next_node']);
  assert.deepEqual(matchEdgeEndpointIds('probe5-id_auth_next_node_1', keys), ['auth', 'next_node']);
  assert.equal(matchEdgeEndpointIds('edge0', keys), null);
});

test('convertFlowchartMermaid handles BT/RL directions and self-loops without misrouting', () => {
  const bt = mermaidToExcalidrawSkeletons('flowchart BT\n  A[Start] --> B[End]\n  B --> B');
  const btById = new Map(bt.filter((s) => typeof s.id === 'string').map((s) => [s.id, s]));
  // In BT, Start (logicalRank 0) sits visually below End (logicalRank 1) and keeps entry blue color
  assert.ok(btById.get('mf-A').y > btById.get('mf-B').y);
  assert.equal(btById.get('mf-A').strokeColor, '#3b82f6');
  assert.equal(btById.get('mf-B').strokeColor, '#10b981');

  const btArrows = bt.filter((s) => s.type === 'arrow');
  // Forward edge A->B is a direct 2-point upward arrow, NOT a 4-point back-edge detour
  const forwardBt = btArrows.find((a) => a.start?.id === 'mf-A' && a.end?.id === 'mf-B');
  assert.ok(forwardBt);
  assert.equal(forwardBt.points.length, 2);
  assert.ok(forwardBt.points[1][1] < 0, 'BT forward arrow should point upward');

  // Self-loop B->B has a non-zero height 4-point side loop
  const selfLoop = btArrows.find((a) => !a.start && !a.end);
  assert.ok(selfLoop && selfLoop.points.length === 4);
  assert.ok(selfLoop.height > 10, `Self-loop should have vertical span, got ${selfLoop.height}`);

  // RL forward arrow should connect left edge of A to right edge of B (pointing left)
  const rl = mermaidToExcalidrawSkeletons('flowchart RL\n  A[Start] --> B[End]');
  const rlArrow = rl.find((s) => s.type === 'arrow');
  assert.ok(rlArrow && rlArrow.points.length === 2);
  assert.ok(rlArrow.points[1][0] < 0, 'RL forward arrow should point leftward');
});

test('pickContrastTextColor picks dark text for bright fills and light text for dark fills', () => {
  assert.equal(pickContrastTextColor('#ffffff', '#111'), '#0f172a');
  assert.equal(pickContrastTextColor('#fef08a', '#111'), '#0f172a');
  assert.equal(pickContrastTextColor('#0f172a', '#111'), '#f8fafc');
  assert.equal(pickContrastTextColor('rgb(20, 30, 40)', '#111'), '#f8fafc');
  assert.equal(pickContrastTextColor('rgb(240, 245, 250)', '#111'), '#0f172a');
  assert.equal(pickContrastTextColor('invalid', '#fallback'), '#fallback');
});
