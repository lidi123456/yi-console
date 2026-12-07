import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  applyGatewayEvent,
  browserToolName,
  claimEarlyGatewayForTool,
  desktopToolName,
  isDesktopTool,
} from '../src/gatewayFold.ts';

function runFoldSequence(events) {
  const items = [];
  const tools = new Map();
  const desktopTools = new Map();
  const earlyGateways = [];
  let planIdx = -1;
  const adjustPlanIdx = (removedIdx) => {
    if (planIdx > removedIdx) planIdx--;
    else if (planIdx === removedIdx) planIdx = -1;
  };

  for (const e of events) {
    if (e.kind === 'plan') {
      if (planIdx >= 0) items.splice(planIdx, 1);
      items.push({ k: 'plan', key: `p${e.seq}`, plan: e.plan });
      planIdx = items.length - 1;
      continue;
    }
    if (e.kind === 'user_message') {
      items.push({ k: 'user', key: `u${e.seq}`, seq: e.seq, text: e.text, ts: e.ts });
      continue;
    }
    if (e.kind === 'assistant_text') {
      items.push({ k: 'text', key: `t${e.seq}`, ts: e.ts, text: e.text, id: e.id });
      continue;
    }
    if (e.kind === 'turn_end') {
      items.push({ k: 'turn', key: `end${e.seq}`, seq: e.seq, ts: e.ts });
      continue;
    }
    if (e.kind === 'computer_use' || e.kind === 'browser_use') {
      if (e.status === 'control') {
        items.push({ k: 'note', key: `desktop-${e.actionId}`, text: e.tool });
        continue;
      }
      applyGatewayEvent(items, earlyGateways, desktopTools, e, adjustPlanIdx);
      continue;
    }
    if (e.kind === 'tool_call') {
      const old = tools.get(e.id);
      if (old) {
        old.title = e.title || old.title;
        old.input = e.input ?? old.input;
        if (!old.desktop) claimEarlyGatewayForTool(items, earlyGateways, desktopTools, old, adjustPlanIdx);
      } else {
        const it = {
          k: 'tool',
          key: `e${e.seq}`,
          id: e.id,
          ts: e.ts,
          name: e.name,
          title: e.title,
          input: e.input,
        };
        tools.set(e.id, it);
        items.push(it);
        claimEarlyGatewayForTool(items, earlyGateways, desktopTools, it, adjustPlanIdx);
      }
      continue;
    }
    if (e.kind === 'tool_result') {
      const t = tools.get(e.id);
      if (t) t.result = { output: e.output, isError: e.isError };
    }
  }
  return { items, earlyGateways, getPlanIdx: () => planIdx };
}

describe('gatewayFold', () => {
  test('recognizes built-in tools across all providers and avoids substring collisions', () => {
    assert.equal(browserToolName({ name: 'mcp__yi_browser__browser_click', title: 'mcp__yi_browser__browser_click' }), 'browser_click');
    assert.equal(browserToolName({ name: 'mcp_yi_browser_browser_open', title: 'mcp_yi_browser_browser_open' }), 'browser_open');
    assert.equal(browserToolName({ name: 'yi_browser.browser_wait', title: 'Wait' }), 'browser_wait');
    assert.equal(browserToolName({ name: 'tool', title: 'browser_snapshot (yi_browser)' }), 'browser_snapshot');
    assert.equal(browserToolName({ name: '@yi_browser/browser_network', title: 'net' }), 'browser_network');
    assert.equal(
      browserToolName({ name: 'DeferExecuteTool', title: 'DeferExecuteTool', input: { toolName: 'mcp__yi_browser__browser_set' } }),
      'browser_set',
    );
    assert.equal(browserToolName({ name: 'Bash', title: 'echo browser_click (yi_browser)' }), null);

    const doubleClickTool = { name: 'mcp__yi_computer_use__double_click', title: 'mcp__yi_computer_use__double_click' };
    assert.equal(isDesktopTool(doubleClickTool, { kind: 'computer_use', tool: 'click' }), false);
    assert.equal(isDesktopTool(doubleClickTool, { kind: 'computer_use', tool: 'double_click' }), true);

    const agyBrowserOpen = { name: 'mcp_yi_browser_browser_open', title: 'mcp_yi_browser_browser_open' };
    assert.equal(isDesktopTool(agyBrowserOpen, { kind: 'browser_use', tool: 'browser_open' }), true);
    assert.equal(isDesktopTool(agyBrowserOpen, { kind: 'browser_use', tool: 'browser_click' }), false);

    // 2-tool progressive-disclosure `desktop_call(action, args)` unwrapping across providers
    const agyCallClick = { name: 'mcp_yi_computer_use_desktop_call', title: 'mcp_yi_computer_use_desktop_call', input: { action: 'click', args: { pid: 1 } } };
    assert.equal(desktopToolName(agyCallClick), 'click');
    assert.equal(isDesktopTool(agyCallClick, { kind: 'computer_use', tool: 'click' }), true);
    assert.equal(isDesktopTool(agyCallClick, { kind: 'computer_use', tool: 'double_click' }), false);
    assert.equal(isDesktopTool(agyCallClick, { kind: 'computer_use', tool: 'get_window_state' }), false);

    const claudeCall = { name: 'mcp__yi_computer_use__desktop_call', title: 'mcp__yi_computer_use__desktop_call', input: { action: 'get_window_state', args: { pid: 1, window_id: 2 } } };
    assert.equal(desktopToolName(claudeCall), 'get_window_state');
    assert.equal(isDesktopTool(claudeCall, { kind: 'computer_use', tool: 'get_window_state' }), true);

    const deferredCall = {
      name: 'DeferExecuteTool',
      title: 'DeferExecuteTool',
      input: { toolName: 'mcp__yi_computer_use__desktop_call', params: { action: 'type_text', args: { text: 'hi' } } },
    };
    assert.equal(desktopToolName(deferredCall), 'type_text');
    assert.equal(isDesktopTool(deferredCall, { kind: 'computer_use', tool: 'type_text' }), true);

    const streamingCall = { name: 'mcp_yi_computer_use_desktop_call', title: 'mcp_yi_computer_use_desktop_call', input: {} };
    assert.equal(desktopToolName(streamingCall), 'desktop_call');
    assert.equal(isDesktopTool(streamingCall, { kind: 'computer_use', tool: 'list_windows' }), false);

    // Literal wrapper names inside `input.action` are ignored so malformed calls never spoof action matching
    const literalDesktopCall = { name: 'mcp_yi_computer_use_desktop_call', title: 'mcp_yi_computer_use_desktop_call', input: { action: 'desktop_call' } };
    assert.equal(desktopToolName(literalDesktopCall), 'desktop_call');
    assert.equal(isDesktopTool(literalDesktopCall, { kind: 'computer_use', tool: 'desktop_call' }), false);

    // Kiro bare name + `Running: @<server>/<tool>` title format
    const kiroDesktopCall = { name: 'desktop_call', title: 'Running: @yi_computer_use/desktop_call', input: { action: 'click', args: { pid: 1 } } };
    assert.equal(desktopToolName(kiroDesktopCall), 'click');
    assert.equal(isDesktopTool(kiroDesktopCall, { kind: 'computer_use', tool: 'click' }), true);
    assert.equal(isDesktopTool(kiroDesktopCall, { kind: 'computer_use', tool: 'double_click' }), false);

    // desktop_guide must never steal a computer_use action event even when its input has `action`
    const guideCall = { name: 'mcp_yi_computer_use_desktop_guide', title: 'mcp_yi_computer_use_desktop_guide', input: { action: 'click' } };
    assert.equal(desktopToolName(guideCall), 'desktop_guide');
    assert.equal(isDesktopTool(guideCall, { kind: 'computer_use', tool: 'click' }), false);

    // 2-tool progressive-disclosure `browser_call(action, args)` unwrapping (both bare and `browser_*` forms)
    const agyBrowserCall = { name: 'mcp_yi_browser_browser_call', title: 'mcp_yi_browser_browser_call', input: { action: 'open', args: { url: 'http://x' } } };
    assert.equal(browserToolName(agyBrowserCall), 'browser_open');
    assert.equal(isDesktopTool(agyBrowserCall, { kind: 'browser_use', tool: 'browser_open' }), true);
    assert.equal(isDesktopTool(agyBrowserCall, { kind: 'browser_use', tool: 'browser_click' }), false);

    const kiroBrowserCall = { name: 'browser_call', title: 'Running: @yi_browser/browser_call', input: { action: 'open', args: { url: 'http://x' } } };
    assert.equal(browserToolName(kiroBrowserCall), 'browser_open');
    assert.equal(isDesktopTool(kiroBrowserCall, { kind: 'browser_use', tool: 'browser_open' }), true);

    const claudeBrowserCall = {
      name: 'mcp__yi_browser__browser_call',
      title: 'mcp__yi_browser__browser_call',
      input: { action: 'browser_network', args: { action: 'requests' } },
    };
    assert.equal(browserToolName(claudeBrowserCall), 'browser_network');
    assert.equal(isDesktopTool(claudeBrowserCall, { kind: 'browser_use', tool: 'browser_network' }), true);

    const deferredBrowserCall = {
      name: 'DeferExecuteTool',
      title: 'DeferExecuteTool',
      input: { toolName: 'mcp__yi_browser__browser_call', params: { action: 'click', args: { ref: 'e1' } } },
    };
    assert.equal(browserToolName(deferredBrowserCall), 'browser_click');
    assert.equal(isDesktopTool(deferredBrowserCall, { kind: 'browser_use', tool: 'browser_click' }), true);

    const streamingBrowserCall = { name: 'mcp_yi_browser_browser_call', title: 'mcp_yi_browser_browser_call', input: {} };
    assert.equal(browserToolName(streamingBrowserCall), 'browser_call');
    assert.equal(isDesktopTool(streamingBrowserCall, { kind: 'browser_use', tool: 'browser_snapshot' }), false);

    const literalBrowserCall = { name: 'mcp_yi_browser_browser_call', title: 'mcp_yi_browser_browser_call', input: { action: 'browser_call' } };
    assert.equal(browserToolName(literalBrowserCall), 'browser_call');
    assert.equal(isDesktopTool(literalBrowserCall, { kind: 'browser_use', tool: 'browser_call' }), false);

    // browser_guide must never steal a browser_use action event even when its input has `action`
    const browserGuideCall = { name: 'mcp_yi_browser_browser_guide', title: 'mcp_yi_browser_browser_guide', input: { action: 'browser_open' } };
    assert.equal(browserToolName(browserGuideCall), 'browser_guide');
    assert.equal(isDesktopTool(browserGuideCall, { kind: 'browser_use', tool: 'browser_open' }), false);
  });

  test('folds parallel out-of-order browser_call actions by unwrapped action name', () => {
    const shot = [{ id: 'browser-1.png', mimeType: 'image/png' }];
    const { items, earlyGateways } = runFoldSequence([
      { seq: 1, ts: 1, kind: 'user_message', text: 'open and shot' },
      { seq: 2, ts: 2, kind: 'browser_use', actionId: 'b1', tool: 'browser_open', status: 'completed', message: 'http://x', durationMs: 50, url: 'http://x', images: [] },
      { seq: 3, ts: 3, kind: 'browser_use', actionId: 'b2', tool: 'browser_screenshot', status: 'completed', message: '', durationMs: 80, url: 'http://x', images: shot },
      { seq: 4, ts: 4, kind: 'tool_call', id: 'tc-bguide', name: 'mcp_yi_browser_browser_guide', title: 'mcp_yi_browser_browser_guide', input: { action: 'open' } },
      { seq: 5, ts: 5, kind: 'tool_call', id: 'tc-bshot', name: 'mcp_yi_browser_browser_call', title: 'mcp_yi_browser_browser_call', input: { action: 'screenshot', args: {} } },
      { seq: 6, ts: 6, kind: 'tool_call', id: 'tc-bopen', name: 'mcp_yi_browser_browser_call', title: 'mcp_yi_browser_browser_call', input: { action: 'browser_open', args: { url: 'http://x' } } },
    ]);
    assert.equal(earlyGateways.length, 0);
    assert.equal(items.filter((i) => i.k === 'desktop').length, 0);
    const guide = items.find((i) => i.k === 'tool' && i.id === 'tc-bguide');
    const shotRow = items.find((i) => i.k === 'tool' && i.id === 'tc-bshot');
    const openRow = items.find((i) => i.k === 'tool' && i.id === 'tc-bopen');
    assert.equal(guide.desktop, undefined);
    assert.equal(shotRow.desktop.actionId, 'b2');
    assert.deepEqual(shotRow.desktop.images, shot);
    assert.equal(openRow.desktop.actionId, 'b1');
  });

  test('failed unresolved desktop_call/browser_call never steals later gateway events and exact matches win over streaming rows', () => {
    const shot = [{ id: 'desktop-2.png', mimeType: 'image/png' }];
    const { items, earlyGateways } = runFoldSequence([
      { seq: 1, ts: 1, kind: 'user_message', text: 'retry click' },
      // Earlier failed call with missing/bad action (already has result, emitted no gateway event)
      { seq: 2, ts: 2, kind: 'tool_call', id: 'tc-bad', name: 'mcp_yi_computer_use_desktop_call', title: 'mcp_yi_computer_use_desktop_call', input: {} },
      { seq: 3, ts: 3, kind: 'tool_result', id: 'tc-bad', output: 'Missing required action', isError: true },
      // Parallel streaming call without input.action yet, followed by exact matching call
      { seq: 4, ts: 4, kind: 'tool_call', id: 'tc-stream', name: 'mcp_yi_computer_use_desktop_call', title: 'mcp_yi_computer_use_desktop_call', input: {} },
      { seq: 5, ts: 5, kind: 'tool_call', id: 'tc-exact', name: 'desktop_call', title: 'Running: @yi_computer_use/desktop_call', input: { action: 'click', args: { pid: 1 } } },
      // Exact match must beat both tc-bad (completed) and tc-stream (unresolved)
      { seq: 6, ts: 6, kind: 'computer_use', actionId: 'd-click', tool: 'click', status: 'completed', message: 'App', durationMs: 20, images: shot },
      // Next gateway event with no exact match falls back to in-flight tc-stream (never tc-bad)
      { seq: 7, ts: 7, kind: 'computer_use', actionId: 'd-list', tool: 'list_windows', status: 'running', message: '', durationMs: 0, images: [] },
    ]);
    assert.equal(earlyGateways.length, 0);
    const bad = items.find((i) => i.k === 'tool' && i.id === 'tc-bad');
    const stream = items.find((i) => i.k === 'tool' && i.id === 'tc-stream');
    const exact = items.find((i) => i.k === 'tool' && i.id === 'tc-exact');
    assert.equal(bad.desktop, undefined);
    assert.equal(exact.desktop.actionId, 'd-click');
    assert.deepEqual(exact.desktop.images, shot);
    assert.equal(stream.desktop.actionId, 'd-list');
  });

  test('folds parallel out-of-order desktop_call actions by unwrapped action name', () => {
    const shot = [{ id: 'desktop-1.png', mimeType: 'image/png' }];
    const { items, earlyGateways } = runFoldSequence([
      { seq: 1, ts: 1, kind: 'user_message', text: 'inspect and click' },
      { seq: 2, ts: 2, kind: 'computer_use', actionId: 'd1', tool: 'get_window_state', status: 'completed', message: 'App', durationMs: 80, images: shot },
      { seq: 3, ts: 3, kind: 'computer_use', actionId: 'd2', tool: 'click', status: 'completed', message: 'App', durationMs: 30, images: [] },
      { seq: 4, ts: 4, kind: 'tool_call', id: 'tc-guide', name: 'mcp_yi_computer_use_desktop_guide', title: 'mcp_yi_computer_use_desktop_guide', input: { action: 'click' } },
      { seq: 5, ts: 5, kind: 'tool_call', id: 'tc-click', name: 'mcp_yi_computer_use_desktop_call', title: 'mcp_yi_computer_use_desktop_call', input: { action: 'click', args: { element_token: 's1:0' } } },
      { seq: 6, ts: 6, kind: 'tool_call', id: 'tc-read', name: 'mcp_yi_computer_use_desktop_call', title: 'mcp_yi_computer_use_desktop_call', input: { action: 'get_window_state', args: { pid: 1, window_id: 2 } } },
    ]);
    assert.equal(earlyGateways.length, 0);
    assert.equal(items.filter((i) => i.k === 'desktop').length, 0);
    const guide = items.find((i) => i.k === 'tool' && i.id === 'tc-guide');
    const click = items.find((i) => i.k === 'tool' && i.id === 'tc-click');
    const read = items.find((i) => i.k === 'tool' && i.id === 'tc-read');
    assert.equal(guide.desktop, undefined);
    assert.equal(click.desktop.actionId, 'd2');
    assert.equal(read.desktop.actionId, 'd1');
    assert.deepEqual(read.desktop.images, shot);
  });

  test('folds normal tool_call -> browser_use running -> completed', () => {
    const { items, earlyGateways } = runFoldSequence([
      { seq: 1, ts: 1, kind: 'user_message', text: 'open page' },
      { seq: 2, ts: 2, kind: 'tool_call', id: 'tc1', name: 'mcp_yi_browser_browser_open', title: 'mcp_yi_browser_browser_open' },
      { seq: 3, ts: 3, kind: 'browser_use', actionId: 'a1', tool: 'browser_open', status: 'running', message: 'reload', durationMs: 0, images: [] },
      { seq: 4, ts: 4, kind: 'browser_use', actionId: 'a1', tool: 'browser_open', status: 'completed', message: 'reload', durationMs: 1200, url: 'http://127.0.0.1:13001', images: [] },
      { seq: 5, ts: 5, kind: 'tool_result', id: 'tc1', output: 'ok', isError: false },
    ]);
    assert.equal(earlyGateways.length, 0);
    assert.equal(items.filter((i) => i.k === 'desktop').length, 0);
    const tool = items.find((i) => i.k === 'tool');
    assert.equal(tool.desktop.actionId, 'a1');
    assert.equal(tool.desktop.status, 'completed');
    assert.equal(tool.desktop.durationMs, 1200);
  });

  test('claims out-of-order already-completed gateway event (including images) and keeps planIdx accurate', () => {
    const shot = [{ id: 'browser-1.png', mimeType: 'image/png' }];
    const { items, earlyGateways, getPlanIdx } = runFoldSequence([
      { seq: 1, ts: 1, kind: 'user_message', text: 'take shot' },
      { seq: 2, ts: 2, kind: 'browser_use', actionId: 'a1', tool: 'browser_screenshot', status: 'running', message: '', durationMs: 0, images: [] },
      { seq: 3, ts: 3, kind: 'browser_use', actionId: 'a1', tool: 'browser_screenshot', status: 'completed', message: '', durationMs: 85, url: 'http://x', images: shot },
      { seq: 4, ts: 4, kind: 'plan', plan: { entries: [{ content: 'step', status: 'in_progress' }] } },
      { seq: 5, ts: 5, kind: 'tool_call', id: 'tc1', name: 'mcp_yi_browser_browser_screenshot', title: 'mcp_yi_browser_browser_screenshot' },
      { seq: 6, ts: 6, kind: 'plan', plan: { entries: [{ content: 'step', status: 'completed' }] } },
    ]);
    assert.equal(earlyGateways.length, 0);
    assert.equal(items.filter((i) => i.k === 'desktop').length, 0);
    const tool = items.find((i) => i.k === 'tool');
    assert.equal(tool.desktop.status, 'completed');
    assert.deepEqual(tool.desktop.images, shot);
    assert.equal(items.filter((i) => i.k === 'plan').length, 1);
    assert.equal(items[getPlanIdx()].k, 'plan');
  });

  test('pairs parallel out-of-order same-name calls FIFO even when first finishes while second is still running', () => {
    const shot1 = [{ id: 'shot1.png', mimeType: 'image/png' }];
    const shot2 = [{ id: 'shot2.png', mimeType: 'image/png' }];
    const { items, earlyGateways } = runFoldSequence([
      { seq: 1, ts: 1, kind: 'user_message', text: 'click twice' },
      { seq: 2, ts: 2, kind: 'browser_use', actionId: 'a1', tool: 'browser_click', status: 'running', message: 'e1', durationMs: 0, images: [] },
      { seq: 3, ts: 3, kind: 'browser_use', actionId: 'a2', tool: 'browser_click', status: 'running', message: 'e2', durationMs: 0, images: [] },
      { seq: 4, ts: 4, kind: 'browser_use', actionId: 'a1', tool: 'browser_click', status: 'completed', message: 'e1', durationMs: 10, images: shot1 },
      { seq: 5, ts: 5, kind: 'tool_call', id: 'tc1', name: 'mcp_yi_browser_browser_click', title: 'mcp_yi_browser_browser_click' },
      { seq: 6, ts: 6, kind: 'tool_call', id: 'tc2', name: 'mcp_yi_browser_browser_click', title: 'mcp_yi_browser_browser_click' },
      { seq: 7, ts: 7, kind: 'browser_use', actionId: 'a2', tool: 'browser_click', status: 'completed', message: 'e2', durationMs: 25, images: shot2 },
    ]);
    assert.equal(earlyGateways.length, 0);
    assert.equal(items.filter((i) => i.k === 'desktop').length, 0);
    const tools = items.filter((i) => i.k === 'tool');
    assert.equal(tools.length, 2);
    assert.equal(tools[0].desktop.actionId, 'a1');
    assert.equal(tools[0].desktop.durationMs, 10);
    assert.deepEqual(tools[0].desktop.images, shot1);
    assert.equal(tools[1].desktop.actionId, 'a2');
    assert.equal(tools[1].desktop.durationMs, 25);
    assert.deepEqual(tools[1].desktop.images, shot2);
  });

  test('claims completed gateway event across assistant_text within the same turn while keeping planIdx accurate', () => {
    const { items, earlyGateways, getPlanIdx } = runFoldSequence([
      { seq: 1, ts: 1, kind: 'user_message', text: 'check page' },
      { seq: 2, ts: 2, kind: 'plan', plan: { entries: [{ content: 'step', status: 'in_progress' }] } },
      { seq: 3, ts: 3, kind: 'browser_use', actionId: 'a1', tool: 'browser_open', status: 'completed', message: 'open', durationMs: 40, images: [] },
      { seq: 4, ts: 4, kind: 'assistant_text', id: 'm1', text: 'Opening page now.' },
      { seq: 5, ts: 5, kind: 'tool_call', id: 'tc1', name: 'mcp_yi_browser_browser_open', title: 'mcp_yi_browser_browser_open' },
      { seq: 6, ts: 6, kind: 'plan', plan: { entries: [{ content: 'step', status: 'completed' }] } },
    ]);
    assert.equal(earlyGateways.length, 0);
    assert.equal(items.filter((i) => i.k === 'desktop').length, 0);
    const tool = items.find((i) => i.k === 'tool');
    assert.equal(tool.desktop.actionId, 'a1');
    assert.equal(items.filter((i) => i.k === 'plan').length, 1);
    assert.equal(items[getPlanIdx()].k, 'plan');
  });

  test('claims completed gateway event when DeferExecuteTool receives toolName on update', () => {
    const { items, earlyGateways } = runFoldSequence([
      { seq: 1, ts: 1, kind: 'user_message', text: 'defer' },
      { seq: 2, ts: 2, kind: 'tool_call', id: 'tc1', name: 'DeferExecuteTool', title: 'DeferExecuteTool', input: {} },
      { seq: 3, ts: 3, kind: 'tool_result', id: 'tc1', output: 'ok', isError: false },
      { seq: 4, ts: 4, kind: 'browser_use', actionId: 'a1', tool: 'browser_open', status: 'completed', message: 'open', durationMs: 50, images: [] },
      { seq: 5, ts: 5, kind: 'tool_call', id: 'tc1', name: 'DeferExecuteTool', title: 'DeferExecuteTool', input: { toolName: 'mcp__yi_browser__browser_open' } },
    ]);
    assert.equal(earlyGateways.length, 0);
    assert.equal(items.filter((i) => i.k === 'desktop').length, 0);
    const tool = items.find((i) => i.k === 'tool');
    assert.equal(tool.desktop.actionId, 'a1');
  });

  test('keeps standalone manual captures and never folds running or completed actions across user or turn boundaries', () => {
    const { items, earlyGateways } = runFoldSequence([
      { seq: 1, ts: 1, kind: 'user_message', text: 'turn 1' },
      { seq: 2, ts: 2, kind: 'browser_use', actionId: 'a-turn1-run', tool: 'browser_open', status: 'running', message: 'turn1', durationMs: 0, images: [] },
      { seq: 3, ts: 3, kind: 'turn_end' },
      // Manual action between turns
      { seq: 4, ts: 4, kind: 'browser_use', actionId: 'a-manual', tool: 'browser_open', status: 'completed', message: 'manual', durationMs: 100, images: [] },
      // Turn 2 opens with same-name tool call: must NOT claim Turn 1's still-running action or manual action
      { seq: 5, ts: 5, kind: 'user_message', text: 'turn 2' },
      { seq: 6, ts: 6, kind: 'tool_call', id: 'tc-turn2', name: 'mcp_yi_browser_browser_open', title: 'mcp_yi_browser_browser_open' },
      // Even when Turn 1's unmatched action finishes during Turn 2, it must stay in Turn 1 (never attach to tc-turn2)
      { seq: 7, ts: 7, kind: 'browser_use', actionId: 'a-turn1-run', tool: 'browser_open', status: 'completed', message: 'turn1', durationMs: 200, images: [] },
    ]);
    const tcTurn2 = items.find((i) => i.k === 'tool' && i.id === 'tc-turn2');
    assert.equal(tcTurn2.desktop, undefined);
    const desktops = items.filter((i) => i.k === 'desktop').map((i) => i.ev.actionId);
    assert.deepEqual(desktops, ['a-manual', 'a-turn1-run']);
    assert.equal(earlyGateways.length, 2);
  });
});
