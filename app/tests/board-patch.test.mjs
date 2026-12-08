import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  applySemanticBoardOps,
  buildStructuredBoardSkeletons,
} from '../src/components/notes/boardPatch.ts';

function makeSampleScene() {
  return [
    {
      id: 'n1',
      type: 'rectangle',
      x: 100,
      y: 100,
      width: 140,
      height: 52,
      strokeColor: '#3b82f6',
      backgroundColor: '#eff6ff',
      boundElements: [
        { id: 't1', type: 'text' },
        { id: 'a1', type: 'arrow' },
      ],
    },
    {
      id: 't1',
      type: 'text',
      containerId: 'n1',
      x: 120,
      y: 116,
      width: 100,
      height: 20,
      text: 'Client',
      originalText: 'Client',
      fontSize: 14,
      strokeColor: '#1e293b',
    },
    {
      id: 'n2',
      type: 'rectangle',
      x: 340,
      y: 100,
      width: 150,
      height: 52,
      strokeColor: '#3b82f6',
      backgroundColor: '#eff6ff',
      boundElements: [
        { id: 't2', type: 'text' },
        { id: 'a1', type: 'arrow' },
      ],
    },
    {
      id: 't2',
      type: 'text',
      containerId: 'n2',
      x: 365,
      y: 116,
      width: 100,
      height: 20,
      text: 'Gateway',
      originalText: 'Gateway',
      fontSize: 14,
      strokeColor: '#1e293b',
    },
    {
      id: 'a1',
      type: 'arrow',
      x: 240,
      y: 126,
      width: 100,
      height: 1,
      points: [
        [0, 0],
        [50, -18], // manual curve waypoint that must remain intact when untouched
        [100, 0],
      ],
      startBinding: { elementId: 'n1' },
      endBinding: { elementId: 'n2' },
    },
    {
      id: 't-free',
      type: 'text',
      x: 100,
      y: 40,
      width: 120,
      height: 20,
      text: 'Title',
      originalText: 'Title',
      fontSize: 16,
    },
    {
      id: 'n-bare',
      type: 'ellipse',
      x: 100,
      y: 260,
      width: 120,
      height: 60,
      backgroundColor: '#0f172a',
    },
  ];
}

test('applySemanticBoardOps updates labels, gently grows boxes, and preserves untouched manual curves', () => {
  const res = applySemanticBoardOps(makeSampleScene(), [
    { op: 'update_label', id: 'n1', text: 'Enterprise SSO Web Client Portal' },
    { op: 'update_label', id: 't-free', text: 'Updated Architecture' },
    { op: 'update_label', id: 'n-bare', text: 'Dark Node' },
  ]);

  assert.equal(res.warnings.length, 0);
  const n1 = res.keptElements.find((e) => e.id === 'n1');
  const t1 = res.keptElements.find((e) => e.id === 't1');
  const n2 = res.keptElements.find((e) => e.id === 'n2');
  const a1 = res.keptElements.find((e) => e.id === 'a1');
  const tFree = res.keptElements.find((e) => e.id === 't-free');

  assert.equal(t1.text, 'Enterprise SSO Web Client Portal');
  assert.ok(n1.width > 140, 'container should gently widen for longer label');
  // Center X preserved (original center was 100 + 70 = 170)
  assert.ok(Math.abs(n1.x + n1.width / 2 - 170) < 0.5);
  assert.ok(res.reflowContainerIds.includes('n1'));
  // Untouched node and manual curve stay 100% verbatim
  assert.equal(n2.x, 340);
  assert.deepEqual(a1.points, [[0, 0], [50, -18], [100, 0]]);
  // Standalone text updated + flagged for reflow
  assert.equal(tFree.text, 'Updated Architecture');
  assert.ok(res.reflowTextIds.includes('t-free'));
  // Previously unlabeled dark container gets high-contrast light pending label
  assert.equal(res.newContainerLabels.length, 1);
  assert.equal(res.newContainerLabels[0].containerId, 'n-bare');
  assert.equal(res.newContainerLabels[0].strokeColor, '#f8fafc');
});

test('applySemanticBoardOps add_node with near avoids collisions and add_arrow binds endpoints', () => {
  const res = applySemanticBoardOps(makeSampleScene(), [
    // Right of n1 is occupied by n2 (x=340..490), so near n1 right should shift vertically to avoid overlapping n2
    { op: 'add_node', id: 'n-cache', type: 'rectangle', label: 'Redis Cache', near: { id: 'n1', side: 'right', gap: 100 } },
    { op: 'add_arrow', id: 'a-cache', from: 'n1', to: 'n-cache', label: 'lookup', dashed: true },
  ]);

  assert.equal(res.warnings.length, 0);
  const cache = res.newSkeletons.find((s) => s.id === 'n-cache');
  const arrow = res.newSkeletons.find((s) => s.id === 'a-cache');
  assert.ok(cache, 'new node skeleton created');
  // Must not overlap n2 (x=340..490, y=100..152)
  const overlapsN2 = !(
    cache.x + cache.width <= 340 ||
    490 <= cache.x ||
    cache.y + cache.height <= 100 ||
    152 <= cache.y
  );
  assert.equal(overlapsN2, false, `new node should avoid overlapping n2: ${JSON.stringify(cache)}`);
  assert.ok(arrow, 'new arrow skeleton created');
  assert.equal(arrow.start.id, 'n1');
  assert.equal(arrow.end.id, 'n-cache');
  assert.equal(arrow.strokeStyle, 'dashed');
  assert.equal(arrow.label.text, 'lookup');
});

test('applySemanticBoardOps handles update_style contrast, move with bound arrows, and cascade delete', () => {
  const res = applySemanticBoardOps(makeSampleScene(), [
    { op: 'update_style', id: 'n1', backgroundColor: '#1e293b', strokeColor: '#38bdf8' },
    { op: 'move', id: 'n1', dx: 20, dy: 30 },
    { op: 'delete', id: 'n2' },
  ]);

  const n1 = res.keptElements.find((e) => e.id === 'n1');
  const t1 = res.keptElements.find((e) => e.id === 't1');
  assert.equal(n1.x, 120);
  assert.equal(n1.y, 130);
  assert.equal(t1.x, 140);
  assert.equal(t1.y, 146);
  assert.equal(t1.strokeColor, '#f8fafc', 'dark background should auto-adjust bound text to high contrast');

  // Deleting n2 cascades to t2 and bound arrow a1, and prunes a1 from n1.boundElements
  assert.equal(res.keptElements.some((e) => e.id === 'n2'), false);
  assert.equal(res.keptElements.some((e) => e.id === 't2'), false);
  assert.equal(res.keptElements.some((e) => e.id === 'a1'), false);
  assert.deepEqual(n1.boundElements, [{ id: 't1', type: 'text' }]);
});

test('buildStructuredBoardSkeletons auto-layouts topological layers and wires arrows', () => {
  const skels = buildStructuredBoardSkeletons(
    [
      { id: 'c', label: 'Client', type: 'ellipse' },
      { id: 'g', label: 'API Gateway', type: 'rectangle' },
      { id: 'd', label: 'Valid?', type: 'diamond' },
      { id: 's', label: 'Service', type: 'rectangle', x: 640, y: 300 },
    ],
    [
      { from: 'c', to: 'g', label: 'HTTPS' },
      { from: 'g', to: 'd' },
      { from: 'd', to: 's', label: 'Yes', dashed: true },
    ],
    { dark: true },
  );

  const byId = new Map(skels.filter((s) => s.id).map((s) => [s.id, s]));
  assert.ok(byId.get('c').y < byId.get('g').y);
  assert.ok(byId.get('g').y < byId.get('d').y);
  assert.equal(byId.get('s').x, 640);
  assert.equal(byId.get('s').y, 300);

  const arrows = skels.filter((s) => s.type === 'arrow');
  assert.equal(arrows.length, 3);
  assert.equal(arrows[0].label.text, 'HTTPS');
  assert.equal(arrows[2].strokeStyle, 'dashed');
});

test('applySemanticBoardOps allocates collision-free IDs across consecutive patch calls', () => {
  const sceneWithPriorAiEls = [
    ...makeSampleScene(),
    { id: 'ai-n-1', type: 'rectangle', x: 560, y: 100, width: 140, height: 52 },
    { id: 'ai-a-1', type: 'arrow', x: 490, y: 126, width: 70, height: 1, points: [[0, 0], [70, 0]] },
  ];
  const res = applySemanticBoardOps(sceneWithPriorAiEls, [
    { op: 'add_node', label: 'Second AI Node', near: { id: 'ai-n-1', side: 'bottom', gap: 60 } },
    { op: 'add_arrow', from: 'ai-n-1', to: 'ai-n-2', label: 'next' },
  ]);

  const newNode = res.newSkeletons.find((s) => s.type === 'rectangle');
  const newArrow = res.newSkeletons.find((s) => s.type === 'arrow');
  assert.equal(newNode.id, 'ai-n-2');
  assert.equal(newArrow.id, 'ai-a-2');
  assert.notEqual(newArrow.id, 'ai-a-1');
});

test('applySemanticBoardOps updates frame.name directly and tracks all mutatedIds', () => {
  const sceneWithFrame = [
    ...makeSampleScene(),
    {
      id: 'f-auth',
      type: 'frame',
      name: 'Old Frame',
      x: 60,
      y: 60,
      width: 480,
      height: 220,
    },
  ];
  const res = applySemanticBoardOps(sceneWithFrame, [
    { op: 'update_label', id: 'f-auth', text: 'Auth Subsystem' },
    { op: 'update_style', id: 'n2', strokeColor: '#ef4444' },
  ]);

  const frame = res.keptElements.find((e) => e.id === 'f-auth');
  assert.equal(frame.name, 'Auth Subsystem');
  assert.equal(res.newContainerLabels.length, 0, 'frame must NOT create a bound text label');
  assert.ok(res.mutatedIds.includes('f-auth'));
  assert.ok(res.mutatedIds.includes('n2'));
});
