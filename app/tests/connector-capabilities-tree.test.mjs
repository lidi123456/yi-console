import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import {
  OTHER_SUBGROUP_ID,
  buildBatchPolicyOverrides,
  buildCapabilitiesTree,
  buildMcpServersSignature,
  classifyMcpServerOrigins,
  extractChannelCapabilities,
  extractExplicitToolDomain,
  resolveDeclaredToolDomain,
  resolveToolPolicyState,
  selectToolsFromTree,
} from '../src/connectorCapabilitiesTree.ts';

function mkTools(server, specs) {
  return specs.map((item) =>
    typeof item === 'string'
      ? { server, name: item, description: `Tool ${item}`, risk: 'read' }
      : { server, description: `Tool ${item.name}`, risk: 'read', ...item },
  );
}

const FEISHU_DECLARED_TOOLS = [
  ...Array.from({ length: 12 }, (_, i) => ({ name: `feishu_im_t_${i}`, annotations: { yiDomain: 'im' } })),
  ...Array.from({ length: 10 }, (_, i) => ({ name: `feishu_bitable_t_${i}`, annotations: { yiDomain: 'bitable' } })),
  ...Array.from({ length: 9 }, (_, i) => ({ name: `feishu_doc_t_${i}`, annotations: { yiDomain: 'doc' } })),
  ...Array.from({ length: 6 }, (_, i) => ({ name: `feishu_drive_t_${i}`, annotations: { yiDomain: 'drive' } })),
  ...Array.from({ length: 5 }, (_, i) => ({ name: `feishu_wiki_t_${i}`, annotations: { yiDomain: 'wiki' } })),
  ...Array.from({ length: 5 }, (_, i) => ({ name: `feishu_calendar_t_${i}`, annotations: { yiDomain: 'calendar' } })),
  ...Array.from({ length: 4 }, (_, i) => ({ name: `feishu_task_t_${i}`, annotations: { yiDomain: 'task' } })),
  ...Array.from({ length: 3 }, (_, i) => ({ name: `feishu_oauth_t_${i}`, annotations: { yiDomain: 'oauth' } })),
  ...Array.from({ length: 2 }, (_, i) => ({ name: `feishu_sheet_t_${i}`, annotations: { yiDomain: 'sheet' } })),
  ...Array.from({ length: 2 }, (_, i) => ({ name: `feishu_user_t_${i}`, annotations: { yiDomain: 'user' } })),
];

const GITLAB_EXT_DECLARED_TOOLS = [
  { name: 'create_merge_request', risk: 'write', annotations: { yiDomain: 'merge_request' } },
  { name: 'get_merge_request', risk: 'read', annotations: { yiDomain: 'merge_request' } },
  { name: 'update_merge_request', risk: 'write', annotations: { yiDomain: 'merge_request' } },
  { name: 'list_merge_requests', risk: 'read', annotations: { yiDomain: 'merge_request' } },
  { name: 'merge_merge_request', risk: 'destructive', annotations: { yiDomain: 'merge_request' } },
  { name: 'create_issue', risk: 'write', annotations: { yiDomain: 'issue' } },
  { name: 'get_issue', risk: 'read', annotations: { yiDomain: 'issue' } },
  { name: 'list_issues', risk: 'read', annotations: { yiDomain: 'issue' } },
  { name: 'delete_issue', risk: 'destructive', annotations: { yiDomain: 'issue' } },
  { name: 'list_pipelines', risk: 'read', annotations: { yiDomain: 'pipeline' } },
  { name: 'get_pipeline', risk: 'read', annotations: { yiDomain: 'pipeline' } },
  { name: 'retry_pipeline', risk: 'write', annotations: { yiDomain: 'pipeline' } },
  { name: 'list_branches', risk: 'read', annotations: { yiDomain: 'branch' } },
  { name: 'create_branch', risk: 'write', annotations: { yiDomain: 'branch' } },
  { name: 'delete_branch', risk: 'destructive', annotations: { yiDomain: 'branch' } },
  { name: 'get_file_contents', risk: 'read', annotations: { yiDomain: 'file' } },
  { name: 'create_or_update_file', risk: 'write', annotations: { yiDomain: 'file' } },
  { name: 'unclassified_helper', risk: 'read' },
];

describe('classifyMcpServerOrigins', () => {
  test('respects explicit source and treats unknown future tags as external', () => {
    const origins = classifyMcpServerOrigins([
      { name: 'gitlab', transport: 'http', url: 'http://127.0.0.1:41000/mcp', source: 'builtin' },
      { name: 'gitlab_ext', transport: 'http', url: 'http://127.0.0.1:41000/mcp/upstream', source: 'external' },
      { name: 'gitlab_native', transport: 'http', url: 'http://127.0.0.1:41000/mcp/upstream', source: 'native' },
      { name: 'future_srv', transport: 'http', url: 'http://127.0.0.1:41001/mcp', source: 'partner_cloud' },
    ]);
    assert.equal(origins.get('gitlab'), 'builtin');
    assert.equal(origins.get('gitlab_ext'), 'external');
    assert.equal(origins.get('gitlab_native'), 'native');
    assert.equal(origins.get('future_srv'), 'external');
  });

  test('legacy fallback handles IPv6 [::1]/localhost and only marks the FIRST loopback /mcp as builtin', () => {
    const origins = classifyMcpServerOrigins([
      { name: 'primary_v6', transport: 'http', url: 'http://[::1]:50001/mcp/' },
      { name: 'extra_local', transport: 'http', url: 'http://127.0.0.1:50002/mcp' },
      { name: 'upstream_route', transport: 'http', url: 'http://127.0.0.1:50001/mcp/upstream' },
      { name: 'stdio_sidecar', transport: 'stdio', command: 'npx', args: ['-y', 'demo'] },
    ]);
    assert.equal(origins.get('primary_v6'), 'builtin');
    assert.equal(origins.get('extra_local'), 'external');
    assert.equal(origins.get('upstream_route'), 'external');
    assert.equal(origins.get('stdio_sidecar'), 'external');

    const localHostOrigins = classifyMcpServerOrigins([
      { name: 'primary_lh', transport: 'http', url: 'http://localhost:50001/mcp' },
    ]);
    assert.equal(localHostOrigins.get('primary_lh'), 'builtin');
  });

  test('explicit builtin elsewhere prevents a legacy loopback /mcp server from claiming builtin', () => {
    const origins = classifyMcpServerOrigins([
      { name: 'extra_first', transport: 'http', url: 'http://127.0.0.1:50002/mcp' },
      { name: 'official', transport: 'http', url: 'http://127.0.0.1:50001/mcp', source: 'builtin' },
    ]);
    assert.equal(origins.get('extra_first'), 'external');
    assert.equal(origins.get('official'), 'builtin');
  });
});

describe('buildMcpServersSignature', () => {
  test('changes when stdio command, args, mount, riskDefault, or source change', () => {
    const base = [
      {
        name: 'sidecar',
        transport: 'stdio',
        command: 'npx',
        args: ['-y', 'pkg@1.0'],
        mount: 'bot_and_tasks',
        riskDefault: 'write',
        source: 'external',
      },
    ];
    const sig0 = buildMcpServersSignature(base);
    assert.notEqual(sig0, buildMcpServersSignature([{ ...base[0], args: ['-y', 'pkg@2.0'] }]));
    assert.notEqual(sig0, buildMcpServersSignature([{ ...base[0], command: 'uvx' }]));
    assert.notEqual(sig0, buildMcpServersSignature([{ ...base[0], mount: 'bot_only' }]));
    assert.notEqual(sig0, buildMcpServersSignature([{ ...base[0], riskDefault: 'read' }]));
    assert.notEqual(sig0, buildMcpServersSignature([{ ...base[0], source: 'native' }]));
  });
});

describe('Connector-declared domain tree & filtering', () => {
  const riskLabel = (r) => (r === 'read' ? 'Read-only' : r === 'destructive' ? 'Destructive' : 'Writes');

  test('Feishu 58 tools with explicit yiDomain build 10 clean domain folders and default-expand single server', () => {
    const model = buildCapabilitiesTree(
      [
        {
          server: { name: 'feishu', transport: 'http', url: 'http://127.0.0.1:9001/mcp', source: 'builtin' },
          tools: mkTools('feishu', FEISHU_DECLARED_TOOLS),
        },
      ],
      '',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(model.showTree, true);
    assert.deepEqual(model.defaultExpandedServers, ['feishu']);
    assert.equal(model.builtinServers.length, 1);
    assert.equal(model.externalServers.length, 0);

    const ids = new Set(model.builtinServers[0].subgroups.map((g) => g.id));
    for (const expected of ['im', 'bitable', 'doc', 'drive', 'wiki', 'calendar', 'task', 'oauth', 'sheet', 'user']) {
      assert.ok(ids.has(expected), `Expected Feishu subgroup '${expected}', got ${[...ids].join(', ')}`);
    }
    assert.ok(!ids.has(OTHER_SUBGROUP_ID));
    const sum = model.builtinServers[0].subgroups.reduce((acc, g) => acc + g.totalCount, 0);
    assert.equal(sum, 58);
  });

  test('GitLab builtin (12) + gitlab_ext connector-declared domains separate cleanly and filter by risk and space-separated domain', () => {
    const builtinTools = mkTools('gitlab', [
      { name: 'gitlab_list_projects', annotations: { yiDomain: 'project' } },
      { name: 'gitlab_list_mrs', annotations: { yiDomain: 'merge_request' } },
      { name: 'gitlab_get_mr', annotations: { yiDomain: 'merge_request' } },
      { name: 'gitlab_list_issues', annotations: { yiDomain: 'issue' } },
      { name: 'gitlab_get_issue', annotations: { yiDomain: 'issue' } },
      { name: 'gitlab_list_pipelines', annotations: { yiDomain: 'pipeline' } },
      { name: 'gitlab_get_pipeline_jobs', annotations: { yiDomain: 'pipeline' } },
      { name: 'gitlab_get_job_trace', annotations: { yiDomain: 'pipeline' } },
      { name: 'gitlab_get_watch_rules', annotations: { yiDomain: 'watch_rule' } },
      { name: 'gitlab_set_watch_rules', risk: 'write', annotations: { yiDomain: 'watch_rule' } },
      { name: 'gitlab_post_comment', risk: 'write', annotations: { yiDomain: 'note' } },
      { name: 'gitlab_create_mr', risk: 'write', annotations: { yiDomain: 'merge_request' } },
    ]);
    const extTools = mkTools('gitlab_ext', GITLAB_EXT_DECLARED_TOOLS);
    const servers = [
      { server: { name: 'gitlab', transport: 'http', url: 'http://127.0.0.1:9002/mcp', source: 'builtin' }, tools: builtinTools },
      { server: { name: 'gitlab_ext', transport: 'http', url: 'http://127.0.0.1:9002/mcp/upstream', source: 'external' }, tools: extTools },
    ];

    const model = buildCapabilitiesTree(servers, '', 'all', riskLabel, 'Other');
    assert.equal(model.showTree, true);
    assert.deepEqual(model.defaultExpandedServers, []);
    assert.equal(model.builtinServers[0].subgroups.length, 0);
    const extSubs = model.externalServers[0].subgroups;
    const extIds = new Set(extSubs.map((g) => g.id));
    for (const expected of ['merge_request', 'issue', 'pipeline', 'branch', 'file', OTHER_SUBGROUP_ID]) {
      assert.ok(extIds.has(expected), `Expected gitlab_ext subgroup '${expected}', got ${[...extIds].join(', ')}`);
    }
    assert.equal(extSubs[extSubs.length - 1].id, OTHER_SUBGROUP_ID);

    // Space-separated compound domain search ("merge request") matches both >=15 subgrouped AND <15 builtin servers!
    const mrSearch = buildCapabilitiesTree(servers, 'merge request', 'all', riskLabel, 'Other');
    assert.equal(mrSearch.builtinServers[0].matchedCount, 3, 'small (<15) builtin server must still match explicit yiDomain');
    assert.equal(mrSearch.externalServers[0].matchedCount, 5, 'subgrouped server must match space-separated compound domain label');

    // Risk filter updates counts across tree & subgroup selection
    const destModel = buildCapabilitiesTree(servers, '', 'destructive', riskLabel, 'Other');
    assert.equal(destModel.allMatchedCount, 3);
    assert.equal(destModel.builtinServers[0].matchedCount, 0);
    assert.equal(destModel.externalServers[0].matchedCount, 3);
    const sel = selectToolsFromTree(destModel, { kind: 'subgroup', serverName: 'gitlab_ext', groupId: 'branch' });
    assert.deepEqual(sel.tools.map((t) => t.name), ['delete_branch']);
  });

  test('unannotated >=15 third-party server stays flat without fabricated domain folders', () => {
    const unannotated = mkTools(
      'raw_third_party',
      Array.from({ length: 24 }, (_, i) => `create_widget_${i}`),
    );
    const model = buildCapabilitiesTree(
      [{ server: { name: 'raw_third_party', transport: 'stdio', command: 'npx', source: 'external' }, tools: unannotated }],
      '',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(model.showTree, true);
    assert.equal(model.externalServers[0].subgroups.length, 0);
    assert.equal(model.externalServers[0].totalCount, 24);
  });

  test('explicit annotations.yiDomain and backend domain take precedence and preserve declared singletons', () => {
    const tools = [
      { server: 'app', name: 'app_ask_form', description: 'Ask form', risk: 'write', annotations: { yiDomain: 'im' } },
      { server: 'app', name: 'app_security_check', description: 'Single explicit domain', risk: 'read', annotations: { yiDomain: 'security' } },
      { server: 'app', name: 'app_backend_only', description: 'Backend resolved domain', risk: 'read', domain: 'compliance' },
      { server: 'app', name: 'app_backend_other', description: 'Backend other maps to OTHER_SUBGROUP_ID', risk: 'read', domain: 'other' },
      ...Array.from({ length: 12 }, (_, i) => ({
        server: 'app',
        name: `app_im_op_${i}`,
        description: `IM op ${i}`,
        risk: 'read',
        annotations: { yiDomain: 'im' },
      })),
    ];
    assert.equal(extractExplicitToolDomain({ category: 'Billing-Plan' }), 'billing_plan');
    assert.equal(resolveDeclaredToolDomain({ name: 'x', description: '', risk: 'read', domain: 'audit' }), 'audit');

    const model = buildCapabilitiesTree(
      [{ server: { name: 'app', transport: 'http', url: 'http://127.0.0.1:9001/mcp', source: 'builtin' }, tools }],
      '',
      'all',
      riskLabel,
      'Other',
    );
    const subs = model.builtinServers[0].subgroups;
    const byId = new Map(subs.map((g) => [g.id, g]));
    assert.equal(byId.get('im')?.totalCount, 13);
    assert.equal(byId.get('security')?.totalCount, 1);
    assert.equal(byId.get('compliance')?.totalCount, 1);
    assert.equal(byId.get(OTHER_SUBGROUP_ID)?.totalCount, 1);
    assert.equal(byId.get(OTHER_SUBGROUP_ID)?.label, 'Other');
    assert.equal(subs[subs.length - 1].id, OTHER_SUBGROUP_ID);
  });

  test('edge cases: single small external server shows tree, single-domain >=15 omits redundant subgroup, hot-unmount fallback', () => {
    const smallExt = buildCapabilitiesTree(
      [
        {
          server: { name: 'custom_ext', transport: 'stdio', command: 'npx', source: 'external' },
          tools: mkTools('custom_ext', [
            { name: 'fetch_alpha', description: 'Reads alpha telemetry', risk: 'read', annotations: { yiDomain: 'watch_rule' } },
            { name: 'update_beta', description: 'Mutates beta config', risk: 'write' },
          ]),
        },
      ],
      'watch rule',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(smallExt.showTree, true);
    assert.equal(smallExt.allMatchedCount, 1);

    const singleDomainTools = Array.from({ length: 16 }, (_, i) => ({
      name: `tracker_op_${i}`,
      annotations: { yiDomain: 'issue' },
    }));
    const singleDomain = buildCapabilitiesTree(
      [{ server: { name: 'tracker', transport: 'http', url: 'http://127.0.0.1:9010/mcp', source: 'builtin' }, tools: mkTools('tracker', singleDomainTools) }],
      'read-only',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(singleDomain.builtinServers[0].subgroups.length, 0);
    assert.equal(singleDomain.allMatchedCount, 16);

    const fallbackSrv = selectToolsFromTree(smallExt, { kind: 'server', serverName: 'gone_server' });
    assert.equal(fallbackSrv.activeServer, null);
    assert.equal(fallbackSrv.tools.length, 1);
    const fallbackSub = selectToolsFromTree(smallExt, { kind: 'subgroup', serverName: 'custom_ext', groupId: 'gone_group' });
    assert.equal(fallbackSub.activeServer?.name, 'custom_ext');
    assert.equal(fallbackSub.activeSubgroup, null);
  });

  test('Single small builtin server hides redundant tree while errored servers stay visible', () => {
    const small = buildCapabilitiesTree(
      [
        {
          server: { name: 'email', transport: 'http', url: 'http://127.0.0.1:9004/mcp', source: 'builtin' },
          tools: mkTools('email', ['email_search', 'email_read', 'email_send', 'email_list_folders', 'email_get_watch_folders', 'email_set_watch_folders']),
        },
      ],
      '',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(small.showTree, false);

    const errored = buildCapabilitiesTree(
      [
        { server: { name: 'gitlab', transport: 'http', url: 'http://127.0.0.1:9005/mcp', source: 'builtin' }, tools: [], error: 'timeout' },
        { server: { name: 'gitlab_ext', transport: 'http', url: 'http://127.0.0.1:9005/mcp/upstream', source: 'external' }, tools: [], error: 'connection refused' },
      ],
      '',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(errored.showTree, true);
    assert.equal(errored.allTotalCount, 0);
    assert.equal(errored.builtinServers[0].error, 'timeout');
    assert.equal(errored.externalServers[0].error, 'connection refused');
  });
});

describe('Policy resolution, batch overrides & channel capabilities', () => {
  test('resolveToolPolicyState follows server:tool > bare tool > risk default', () => {
    const policy = {
      replyOwner: 'auto',
      replyExternal: 'confirm',
      sendExternal: 'confirm',
      spawnReadonlyTask: 'auto',
      spawnMutateTask: 'confirm',
      toolRead: 'auto',
      toolWrite: 'confirm',
      toolDestructive: 'deny',
      toolOverrides: {
        'gitlab:gitlab_post_comment': 'auto',
        gitlab_create_mr: 'deny',
      },
    };

    const scoped = resolveToolPolicyState(policy, 'gitlab', 'gitlab_post_comment', 'write');
    assert.equal(scoped.decision, 'auto');
    assert.equal(scoped.defaultDecision, 'confirm');
    assert.equal(scoped.customized, true);
    assert.equal(scoped.matchedKey, 'gitlab:gitlab_post_comment');

    const bare = resolveToolPolicyState(policy, 'gitlab', 'gitlab_create_mr', 'write');
    assert.equal(bare.decision, 'deny');
    assert.equal(bare.customized, true);
    assert.equal(bare.matchedKey, 'gitlab_create_mr');

    const defDest = resolveToolPolicyState(policy, 'gitlab_ext', 'delete_branch', 'destructive');
    assert.equal(defDest.decision, 'deny');
    assert.equal(defDest.customized, false);
    assert.equal(defDest.matchedKey, null);
  });

  test('buildBatchPolicyOverrides updates atomically, counts ONLY newly-promoted write/destructive tools, and resets defaults cleanly', () => {
    const tools = [
      { server: 'gitlab_ext', name: 'get_issue', description: '', risk: 'read' },
      { server: 'gitlab_ext', name: 'create_issue', description: '', risk: 'write' },
      { server: 'gitlab_ext', name: 'delete_branch', description: '', risk: 'destructive' },
    ];
    const basePolicy = {
      replyOwner: 'auto',
      replyExternal: 'confirm',
      sendExternal: 'confirm',
      spawnReadonlyTask: 'auto',
      spawnMutateTask: 'confirm',
      toolRead: 'auto',
      toolWrite: 'confirm',
      toolDestructive: 'confirm',
      toolOverrides: {
        'gitlab:gitlab_post_comment': 'deny',
        'gitlab_ext:delete_branch': 'auto',
        delete_branch: 'confirm',
      },
    };
    const autoPlan = buildBatchPolicyOverrides(basePolicy, tools, 'gitlab_ext', 'auto');
    assert.equal(autoPlan.changedCount, 2);
    assert.equal(autoPlan.writeCount, 1);
    assert.equal(autoPlan.destructiveCount, 0);
    assert.equal(autoPlan.nextOverrides['gitlab:gitlab_post_comment'], 'deny');
    assert.equal(autoPlan.nextOverrides['gitlab_ext:create_issue'], 'auto');

    const noopPlan = buildBatchPolicyOverrides(
      { ...basePolicy, toolOverrides: autoPlan.nextOverrides },
      tools,
      'gitlab_ext',
      'auto',
    );
    assert.equal(noopPlan.changedCount, 0);
    assert.equal(noopPlan.writeCount, 0);
    assert.equal(noopPlan.destructiveCount, 0);

    const resetPlan = buildBatchPolicyOverrides(
      { ...basePolicy, toolOverrides: autoPlan.nextOverrides },
      tools,
      'gitlab_ext',
      'default',
    );
    assert.equal(resetPlan.changedCount, 3);
    assert.equal('gitlab_ext:get_issue' in resetPlan.nextOverrides, false);
    assert.equal('gitlab_ext:create_issue' in resetPlan.nextOverrides, false);
    assert.equal('gitlab_ext:delete_branch' in resetPlan.nextOverrides, false);
    assert.equal('delete_branch' in resetPlan.nextOverrides, false);
    assert.equal(resetPlan.nextOverrides['gitlab:gitlab_post_comment'], 'deny');
  });

  test('extractChannelCapabilities strips mcp + legacy tools alias and deduplicates labels', () => {
    const labels = extractChannelCapabilities(
      ['inbox', 'outbox', 'outbox.interactive', 'interactions', 'mcp', 'tools', 'resources.context'],
      (c) =>
        ({
          inbox: 'Inbox',
          outbox: 'Outbox',
          'outbox.interactive': 'Interactive cards',
          interactions: 'Interactive cards',
          'resources.context': 'Context',
        })[c] ?? c,
    );
    assert.deepEqual(labels, ['Inbox', 'Outbox', 'Interactive cards', 'Context']);
  });
});
