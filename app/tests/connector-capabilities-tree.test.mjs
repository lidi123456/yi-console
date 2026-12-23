import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import {
  OTHER_SUBGROUP_ID,
  buildBatchPolicyOverrides,
  buildCapabilitiesTree,
  buildMcpServersSignature,
  classifyMcpServerOrigins,
  extractChannelCapabilities,
  extractToolDomainCluster,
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

const FEISHU_58_TOOL_NAMES = [
  'feishu_bitable_app_read',
  'feishu_bitable_app_write',
  'feishu_bitable_field_delete',
  'feishu_bitable_field_write',
  'feishu_bitable_record_delete',
  'feishu_bitable_record_read',
  'feishu_bitable_record_write',
  'feishu_bitable_table_delete',
  'feishu_bitable_table_read',
  'feishu_bitable_table_write',
  'feishu_calendar_attendee_add',
  'feishu_calendar_event_delete',
  'feishu_calendar_event_read',
  'feishu_calendar_event_write',
  'feishu_calendar_read',
  'feishu_chat_read',
  'feishu_create_doc',
  'feishu_doc_comments_read',
  'feishu_doc_comments_write',
  'feishu_doc_media_download',
  'feishu_doc_media_insert',
  'feishu_doc_overwrite_or_delete',
  'feishu_drive_file_delete',
  'feishu_drive_file_read',
  'feishu_drive_file_write',
  'feishu_drive_perm_delete',
  'feishu_drive_perm_list',
  'feishu_drive_perm_write',
  'feishu_fetch_doc',
  'feishu_im_fetch_resource',
  'feishu_im_get_messages',
  'feishu_im_message_edit',
  'feishu_im_reactions_list',
  'feishu_im_recall_message',
  'feishu_im_search_messages',
  'feishu_im_user_message',
  'feishu_list_chats',
  'feishu_read_doc',
  'feishu_search_doc_wiki',
  'feishu_send_media',
  'feishu_send_message',
  'feishu_sheet_read',
  'feishu_sheet_write',
  'feishu_task_attachment_agent',
  'feishu_task_read',
  'feishu_task_write',
  'feishu_tasklist_section_write',
  'feishu_update_doc',
  'feishu_wiki_node_read',
  'feishu_wiki_node_write',
  'feishu_wiki_space_create',
  'feishu_wiki_space_read',
  'feishu_oauth_status',
  'feishu_oauth_revoke',
  'feishu_get_user',
  'feishu_search_users',
  'feishu_list_members',
  'feishu_reply_message',
];

const GITLAB_EXT_VERB_FIRST_TOOLS = [
  'create_merge_request',
  'get_merge_request',
  'update_merge_request',
  'list_merge_requests',
  'merge_merge_request',
  'get_merge_request_diffs',
  'create_merge_request_note',
  'create_issue',
  'get_issue',
  'list_issues',
  'update_issue',
  'delete_issue',
  'list_pipelines',
  'get_pipeline',
  'create_pipeline',
  'retry_pipeline',
  'cancel_pipeline',
  'get_pipeline_jobs',
  'list_branches',
  'create_branch',
  'delete_branch',
  'get_file_contents',
  'create_or_update_file',
  'push_files',
  'delete_file',
  'search_repositories',
  'create_repository',
  'fork_repository',
  'get_project',
  'list_projects',
  'list_commits',
  'get_commit',
];

const JIRA_EXT_TOOLS = [
  'jira_get_issue',
  'jira_create_issue',
  'jira_update_issue',
  'jira_delete_issue',
  'jira_transition_issue',
  'jira_search',
  'jira_get_project_issues',
  'jira_get_all_projects',
  'jira_get_project_versions',
  'jira_create_version',
  'jira_batch_create_versions',
  'jira_get_agile_boards',
  'jira_get_board_issues',
  'jira_get_sprints_from_board',
  'jira_get_sprint_issues',
  'jira_create_sprint',
  'jira_update_sprint',
  'jira_add_comment',
  'jira_get_comments',
  'jira_add_worklog',
  'jira_get_worklog',
  'jira_download_attachments',
  'jira_get_issue_images',
  'jira_link_to_epic',
  'jira_get_epic_issues',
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

describe('Two-stage domain clustering & tree model on real tool catalogs', () => {
  const riskLabel = (r) => (r === 'read' ? 'Read-only' : r === 'destructive' ? 'Destructive' : 'Writes');

  test('Feishu 58 built-in tools cluster into clean domain folders and default-expand single server', () => {
    const model = buildCapabilitiesTree(
      [
        {
          server: { name: 'feishu', transport: 'http', url: 'http://127.0.0.1:9001/mcp', source: 'builtin' },
          tools: mkTools('feishu', FEISHU_58_TOOL_NAMES),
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
    for (const expected of ['bitable', 'doc', 'im', 'drive', 'calendar', 'wiki', 'task', 'sheet']) {
      assert.ok(ids.has(expected), `Expected Feishu subgroup '${expected}', got ${[...ids].join(', ')}`);
    }
    for (const badVerb of ['get', 'list', 'create', 'delete', 'read', 'write', 'send', 'fetch']) {
      assert.ok(!ids.has(badVerb), `Verb bucket '${badVerb}' must not appear in subgroups`);
    }
    const sum = model.builtinServers[0].subgroups.reduce((acc, g) => acc + g.totalCount, 0);
    assert.equal(sum, FEISHU_58_TOOL_NAMES.length);
  });

  test('GitLab builtin (12) + gitlab_ext verb-first tools separate cleanly and cluster by resource noun', () => {
    const builtinTools = mkTools('gitlab', [
      'gitlab_list_projects',
      'gitlab_list_mrs',
      'gitlab_get_mr',
      'gitlab_list_issues',
      'gitlab_get_issue',
      'gitlab_list_pipelines',
      'gitlab_get_pipeline_jobs',
      'gitlab_get_job_trace',
      'gitlab_get_watch_rules',
      'gitlab_set_watch_rules',
      { name: 'gitlab_post_comment', risk: 'write' },
      { name: 'gitlab_create_mr', risk: 'write' },
    ]);
    const extTools = mkTools(
      'gitlab_ext',
      GITLAB_EXT_VERB_FIRST_TOOLS.map((n) => ({
        name: n,
        risk: n.startsWith('delete_') ? 'destructive' : n.startsWith('get_') || n.startsWith('list_') || n.startsWith('search_') ? 'read' : 'write',
      })),
    );
    const model = buildCapabilitiesTree(
      [
        {
          server: { name: 'gitlab', transport: 'http', url: 'http://127.0.0.1:9002/mcp', source: 'builtin' },
          tools: builtinTools,
        },
        {
          server: { name: 'gitlab_ext', transport: 'http', url: 'http://127.0.0.1:9002/mcp/upstream', source: 'external' },
          tools: extTools,
        },
      ],
      '',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(model.showTree, true);
    assert.deepEqual(model.defaultExpandedServers, []);
    assert.equal(model.builtinServers.length, 1);
    assert.equal(model.builtinServers[0].subgroups.length, 0);
    assert.equal(model.externalServers.length, 1);

    const extIds = new Set(model.externalServers[0].subgroups.map((g) => g.id));
    for (const expected of ['merge_request', 'issue', 'pipeline', 'branch', 'file', 'repository']) {
      assert.ok(extIds.has(expected), `Expected gitlab_ext subgroup '${expected}', got ${[...extIds].join(', ')}`);
    }
    for (const badVerb of ['get', 'list', 'create', 'update', 'delete', 'merge', 'push', 'search']) {
      assert.ok(!extIds.has(badVerb), `Verb bucket '${badVerb}' must not appear in gitlab_ext subgroups`);
    }

    // Risk filter updates counts across tree & subgroup selection
    const destModel = buildCapabilitiesTree(
      [
        { server: { name: 'gitlab', transport: 'http', url: 'http://127.0.0.1:9002/mcp', source: 'builtin' }, tools: builtinTools },
        { server: { name: 'gitlab_ext', transport: 'http', url: 'http://127.0.0.1:9002/mcp/upstream', source: 'external' }, tools: extTools },
      ],
      '',
      'destructive',
      riskLabel,
      'Other',
    );
    assert.equal(destModel.allMatchedCount, 3);
    assert.equal(destModel.builtinServers[0].matchedCount, 0);
    assert.equal(destModel.externalServers[0].matchedCount, 3);
    const sel = selectToolsFromTree(destModel, { kind: 'subgroup', serverName: 'gitlab_ext', groupId: 'branch' });
    assert.deepEqual(sel.tools.map((t) => t.name), ['delete_branch']);
  });

  test('Jira external tools cluster cleanly without verb buckets', () => {
    const model = buildCapabilitiesTree(
      [
        {
          server: { name: 'jira_ext', transport: 'http', url: 'http://127.0.0.1:9003/mcp/upstream', source: 'external' },
          tools: mkTools('jira_ext', JIRA_EXT_TOOLS),
        },
      ],
      '',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(model.showTree, true);
    const ids = new Set(model.externalServers[0].subgroups.map((g) => g.id));
    for (const expected of ['issue', 'sprint', 'project', 'version', 'comment', 'worklog']) {
      assert.ok(ids.has(expected), `Expected jira_ext subgroup '${expected}', got ${[...ids].join(', ')}`);
    }
    assert.equal(extractToolDomainCluster('create_merge_request', 'gitlab_ext'), 'merge_request');
    assert.equal(extractToolDomainCluster('create_or_update_file', 'gitlab_ext'), 'file');
    assert.equal(extractToolDomainCluster('createMergeRequest', 'gitlab_ext'), 'merge_request');
    assert.equal(extractToolDomainCluster('getPipelineJobs', 'gitlab_ext'), 'pipeline');
    assert.ok(ids.has(OTHER_SUBGROUP_ID) || model.externalServers[0].subgroups.length > 0);
  });

  test('edge cases: single small external server shows tree, single-cluster >=15 has no redundant subgroup, search & hot-unmount fallback', () => {
    // 1) Single small external server still activates tree so user clearly sees External MCP origin
    const smallExt = buildCapabilitiesTree(
      [
        {
          server: { name: 'custom_ext', transport: 'stdio', command: 'npx', source: 'external' },
          tools: mkTools('custom_ext', [
            { name: 'fetch_alpha', description: 'Reads alpha telemetry', risk: 'read' },
            { name: 'update_beta', description: 'Mutates beta config', risk: 'write' },
          ]),
        },
      ],
      'telemetry',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(smallExt.showTree, true);
    assert.equal(smallExt.allMatchedCount, 1);

    // 2) Single-cluster >= 15 tools (all under `issue`) omits redundant single subgroup
    const singleClusterNames = Array.from({ length: 16 }, (_, i) => `get_issue_${i}`);
    const singleCluster = buildCapabilitiesTree(
      [
        {
          server: { name: 'tracker', transport: 'http', url: 'http://127.0.0.1:9010/mcp', source: 'builtin' },
          tools: mkTools('tracker', singleClusterNames),
        },
      ],
      'read-only',
      'all',
      riskLabel,
      'Other',
    );
    assert.equal(singleCluster.builtinServers[0].subgroups.length, 0);
    assert.equal(singleCluster.allMatchedCount, 16);

    // 3) selectToolsFromTree gracefully falls back when selected server or subgroup vanishes on hot-unmount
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
        legacy_tool: 'deny',
      },
    };
    const scoped = resolveToolPolicyState(policy, 'gitlab', 'gitlab_post_comment', 'write');
    assert.equal(scoped.decision, 'auto');
    assert.equal(scoped.customized, true);
    assert.equal(scoped.matchedKey, 'gitlab:gitlab_post_comment');

    const legacy = resolveToolPolicyState(policy, 'gitlab', 'legacy_tool', 'read');
    assert.equal(legacy.decision, 'deny');
    assert.equal(legacy.customized, true);
    assert.equal(legacy.matchedKey, 'legacy_tool');

    const inherited = resolveToolPolicyState(policy, 'gitlab_ext', 'delete_branch', 'destructive');
    assert.equal(inherited.decision, 'deny');
    assert.equal(inherited.customized, false);
    assert.equal(inherited.matchedKey, null);
  });

  test('buildBatchPolicyOverrides counts ONLY newly promoted write/destructive tools, preserves other servers, and resets cleanly', () => {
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
    // delete_branch is ALREADY 'auto' via scoped override -> must NOT count as newly auto destructive!
    const autoPlan = buildBatchPolicyOverrides(basePolicy, tools, 'gitlab_ext', 'auto');
    assert.equal(autoPlan.changedCount, 2);
    assert.equal(autoPlan.writeCount, 1);
    assert.equal(autoPlan.destructiveCount, 0);
    assert.equal(autoPlan.nextOverrides['gitlab:gitlab_post_comment'], 'deny');
    assert.equal(autoPlan.nextOverrides['gitlab_ext:create_issue'], 'auto');

    // No-op when re-applying identical batch decision
    const noopPlan = buildBatchPolicyOverrides(
      { ...basePolicy, toolOverrides: autoPlan.nextOverrides },
      tools,
      'gitlab_ext',
      'auto',
    );
    assert.equal(noopPlan.changedCount, 0);
    assert.equal(noopPlan.writeCount, 0);
    assert.equal(noopPlan.destructiveCount, 0);

    // Reset default deletes BOTH scoped and legacy bare keys while preserving unrelated server overrides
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
