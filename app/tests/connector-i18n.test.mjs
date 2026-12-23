import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  effectiveConnectorLocale,
  formatMissingSchemaFields,
  pickLocaleEntries,
  pickLocaleEntry,
  resolveManifestGroupName,
  resolveManifestModeLabel,
  resolveManifestName,
  resolveManifestSteps,
  resolveManifestSummary,
  resolveSchemaFieldText,
} from '../src/connectorI18n.ts';

const __dir = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(__dir, '../..');

const OFFICIAL_CONNECTORS = [
  'email',
  'example-echo',
  'feishu-bot',
  'gitlab',
  'jira',
  'webhook',
  'wechat-ilink',
];

function loadManifest(id) {
  const path = join(REPO_ROOT, 'extensions', 'connectors', id, 'manifest.json');
  return JSON.parse(readFileSync(path, 'utf8'));
}

describe('connectorI18n pure resolution helpers', () => {
  test('effectiveConnectorLocale preserves matching regional tag in auto mode and respects manual override', () => {
    assert.equal(effectiveConnectorLocale('auto', 'zh', 'zh-CN'), 'zh-cn');
    assert.equal(effectiveConnectorLocale('auto', 'zh', 'zh_TW'), 'zh-tw');
    assert.equal(effectiveConnectorLocale('auto', 'zh', 'zh-Hant-TW'), 'zh-hant-tw');
    assert.equal(effectiveConnectorLocale('auto', 'en', 'en-GB'), 'en-gb');
    // Unrelated OS language when UI falls back to en stays consistent with UI language
    assert.equal(effectiveConnectorLocale('auto', 'en', 'ja-JP'), 'en');
    // Explicit user preference always overrides system language
    assert.equal(effectiveConnectorLocale('zh', 'zh', 'en-US'), 'zh');
    assert.equal(effectiveConnectorLocale('en', 'en', 'zh-CN'), 'en');
  });

  test('pickLocaleEntries orders BCP 47 exact, script-elided, Traditional Chinese, parent, and regional fallbacks cleanly', () => {
    const map = {
      'zh-TW': { title: 'Traditional TW' },
      zh: { title: 'Simplified' },
      en_US: { title: 'US English' },
    };
    assert.deepEqual(pickLocaleEntry(map, 'zh-TW'), { title: 'Traditional TW' });
    assert.deepEqual(pickLocaleEntry(map, 'zh_tw'), { title: 'Traditional TW' });
    assert.deepEqual(pickLocaleEntry(map, 'zh-Hans-CN'), { title: 'Simplified' });
    assert.deepEqual(pickLocaleEntry(map, 'zh'), { title: 'Simplified' });
    assert.deepEqual(pickLocaleEntry(map, 'en-US'), { title: 'US English' });
    assert.deepEqual(pickLocaleEntry(map, 'en'), { title: 'US English' });

    // Partial regional override chain: zh-TW inherits from zh before falling back to base
    assert.deepEqual(pickLocaleEntries(map, 'zh-TW'), [{ title: 'Traditional TW' }, { title: 'Simplified' }]);

    // Traditional Chinese (zh-Hant-TW / zh-Hant-HK / zh-TW) must prefer Traditional entries over zh-CN
    const cnAndTw = {
      'zh-CN': { title: 'CN' },
      'zh-TW': { title: 'TW' },
    };
    assert.deepEqual(pickLocaleEntries(cnAndTw, 'zh-Hant-TW'), [{ title: 'TW' }, { title: 'CN' }]);
    assert.deepEqual(pickLocaleEntries(cnAndTw, 'zh-Hant-HK'), [{ title: 'TW' }, { title: 'CN' }]);
    assert.deepEqual(pickLocaleEntries(cnAndTw, 'zh-TW'), [{ title: 'TW' }, { title: 'CN' }]);
    assert.deepEqual(pickLocaleEntries(cnAndTw, 'zh'), [{ title: 'CN' }, { title: 'TW' }]);

    const cnTwHant = {
      'zh-CN': { title: 'CN' },
      'zh-TW': { title: 'TW' },
      'zh-Hant': { title: 'Hant' },
    };
    assert.deepEqual(pickLocaleEntries(cnTwHant, 'zh-Hant-HK'), [
      { title: 'Hant' },
      { title: 'TW' },
      { title: 'CN' },
    ]);
    assert.deepEqual(pickLocaleEntries(cnTwHant, 'zh-Hant-TW'), [
      { title: 'TW' },
      { title: 'Hant' },
      { title: 'CN' },
    ]);

    // Third-party manifest with only zh-CN matches query 'zh'
    assert.deepEqual(pickLocaleEntry({ 'zh-CN': { title: 'CN' } }, 'zh'), { title: 'CN' });

    // Malformed maps / non-object entries / forbidden prototype keys must never throw or pollute
    assert.equal(pickLocaleEntry(null, 'zh'), undefined);
    assert.deepEqual(pickLocaleEntries(/** @type {any} */ ('bad'), 'zh'), []);
    assert.equal(pickLocaleEntry(/** @type {any} */ ({ zh: 'not-an-object' }), 'zh'), undefined);
    assert.equal(pickLocaleEntry(/** @type {any} */ ({}), '__proto__'), undefined);
    assert.equal(pickLocaleEntry(/** @type {any} */ ({}), 'constructor'), undefined);
  });

  test('resolveSchemaFieldText inherits omitted fields from parent locale before falling back to base English', () => {
    const prop = {
      title: 'GitLab Base URL',
      description: 'Cloud or self-hosted URL.',
      'x-placeholder': 'https://gitlab.com',
      'x-i18n': {
        zh: {
          title: 'GitLab 实例地址',
          description: '支持云端或自建地址。',
          placeholder: 'https://git.example.com',
        },
        'zh-TW': {
          title: 'GitLab 執行個體網址',
        },
      },
    };

    assert.deepEqual(resolveSchemaFieldText(prop, 'baseUrl', 'zh-CN'), {
      title: 'GitLab 实例地址',
      description: '支持云端或自建地址。',
      placeholder: 'https://git.example.com',
    });
    // zh-TW overrides only title, so description & placeholder must inherit from zh (NOT jump to English!)
    assert.deepEqual(resolveSchemaFieldText(prop, 'baseUrl', 'zh-TW'), {
      title: 'GitLab 執行個體網址',
      description: '支持云端或自建地址。',
      placeholder: 'https://git.example.com',
    });
    assert.deepEqual(resolveSchemaFieldText(prop, 'baseUrl', 'zh-Hant-TW'), {
      title: 'GitLab 執行個體網址',
      description: '支持云端或自建地址。',
      placeholder: 'https://git.example.com',
    });
    assert.deepEqual(resolveSchemaFieldText(prop, 'baseUrl', 'en'), {
      title: 'GitLab Base URL',
      description: 'Cloud or self-hosted URL.',
      placeholder: 'https://gitlab.com',
    });

    // Partial locale override keeps base description; missing title falls back to fieldKey
    assert.deepEqual(
      resolveSchemaFieldText(
        {
          description: 'Base desc',
          'x-i18n': { zh: { title: '中文标题' } },
        },
        'customKey',
        'zh',
      ),
      { title: '中文标题', description: 'Base desc' },
    );
    assert.deepEqual(resolveSchemaFieldText({}, 'rawKey', 'zh'), { title: 'rawKey' });

    // Third-party manifest authored in Chinese with English x-i18n override
    const cnFirst = {
      title: '企业内网地址',
      description: '填写内网服务地址',
      'x-i18n': {
        en: {
          title: 'Internal URL',
          description: 'Enter your internal service URL',
        },
      },
    };
    assert.equal(resolveSchemaFieldText(cnFirst, 'url', 'zh').title, '企业内网地址');
    assert.equal(resolveSchemaFieldText(cnFirst, 'url', 'en').title, 'Internal URL');
  });

  test('formatMissingSchemaFields maps field keys to localized titles safely', () => {
    const props = {
      baseUrl: { title: 'GitLab Base URL', 'x-i18n': { zh: { title: 'GitLab 实例地址' } } },
      token: { title: 'Access Token', 'x-i18n': { zh: { title: '访问令牌' } } },
    };
    assert.deepEqual(formatMissingSchemaFields(['baseUrl', ' token ', 'unknownKey'], props, 'zh'), [
      'GitLab 实例地址',
      '访问令牌',
      'unknownKey',
    ]);
    assert.deepEqual(formatMissingSchemaFields(['baseUrl', 'token'], props, 'en'), [
      'GitLab Base URL',
      'Access Token',
    ]);
    assert.deepEqual(formatMissingSchemaFields(['constructor', 'toString'], props, 'zh'), [
      'constructor',
      'toString',
    ]);
  });

  test('manifest-level i18n helpers inherit from parent locale and keep modeLabel distinct from name', () => {
    const manifest = {
      name: 'Acme Bridge',
      groupName: 'Acme',
      description: 'English desc',
      setup: { modeLabel: 'Token', summary: 'English summary', steps: ['Step 1'] },
      i18n: {
        zh: {
          name: 'Acme 桥接器',
          groupName: 'Acme 应用',
          description: '中文描述',
          setup: {
            modeLabel: '令牌模式',
            summary: '中文简介',
            steps: ['第一步', '第二步'],
          },
        },
        'zh-TW': {
          name: 'Acme 橋接器',
        },
      },
    };
    assert.equal(resolveManifestGroupName(manifest, 'zh'), 'Acme 应用');
    assert.equal(resolveManifestName(manifest, 'zh'), 'Acme 桥接器');
    assert.equal(resolveManifestSummary(manifest, 'zh'), '中文简介');
    assert.equal(resolveManifestModeLabel(manifest, 'zh'), '令牌模式');
    assert.deepEqual(resolveManifestSteps(manifest, 'zh'), ['第一步', '第二步']);

    // zh-TW overrides only name, so groupName, summary, modeLabel, and steps inherit from zh
    assert.equal(resolveManifestName(manifest, 'zh-TW'), 'Acme 橋接器');
    assert.equal(resolveManifestGroupName(manifest, 'zh-TW'), 'Acme 应用');
    assert.equal(resolveManifestSummary(manifest, 'zh-TW'), '中文简介');
    assert.equal(resolveManifestModeLabel(manifest, 'zh-TW'), '令牌模式');
    assert.deepEqual(resolveManifestSteps(manifest, 'zh-TW'), ['第一步', '第二步']);

    assert.equal(resolveManifestGroupName(manifest, 'en'), undefined);
    assert.equal(resolveManifestSummary(manifest, 'en'), undefined);
    assert.equal(resolveManifestSteps(manifest, 'en'), undefined);

    // Multi-variant connector declaring i18n.zh.name WITHOUT setup.modeLabel must NOT collapse modeLabel to name
    const nameOnlyVariant = {
      name: 'Acme Enterprise',
      setup: { modeLabel: 'Enterprise Mode' },
      i18n: {
        zh: {
          name: 'Acme 应用',
        },
      },
    };
    assert.equal(resolveManifestModeLabel(nameOnlyVariant, 'zh'), undefined);
    assert.equal(resolveManifestName(nameOnlyVariant, 'zh'), 'Acme 应用');
  });
});

describe('Official connector manifests i18n completeness and UI wiring guards', () => {
  test('every official connector manifest provides valid zh i18n for metadata and all configSchema fields', () => {
    for (const id of OFFICIAL_CONNECTORS) {
      const m = loadManifest(id);
      assert.equal(m.id, id);

      // Top-level manifest i18n.zh
      assert.ok(m.i18n && typeof m.i18n === 'object', `${id}: missing top-level i18n`);
      const zhMeta = m.i18n.zh;
      assert.ok(zhMeta && typeof zhMeta === 'object', `${id}: missing i18n.zh`);
      assert.ok(typeof zhMeta.name === 'string' && zhMeta.name.trim().length > 0, `${id}: missing i18n.zh.name`);
      assert.ok(
        typeof zhMeta.description === 'string' && zhMeta.description.trim().length > 0,
        `${id}: missing i18n.zh.description`,
      );
      if (m.setup?.summary) {
        assert.ok(
          typeof zhMeta.setup?.summary === 'string' && zhMeta.setup.summary.trim().length > 0,
          `${id}: missing i18n.zh.setup.summary`,
        );
      }
      if (Array.isArray(m.setup?.steps) && m.setup.steps.length > 0) {
        assert.equal(
          zhMeta.setup?.steps?.length,
          m.setup.steps.length,
          `${id}: i18n.zh.setup.steps count must match setup.steps`,
        );
      }

      // Every configSchema property keeps canonical English strings and declares x-i18n.zh
      const props = m.configSchema?.properties ?? {};
      for (const [key, prop] of Object.entries(props)) {
        assert.equal(typeof prop.title, 'string', `${id}.${key}: base title must remain a plain string`);
        assert.ok(prop['x-i18n']?.zh, `${id}.${key}: missing x-i18n.zh`);
        assert.ok(
          typeof prop['x-i18n'].zh.title === 'string' && prop['x-i18n'].zh.title.trim().length > 0,
          `${id}.${key}: missing x-i18n.zh.title`,
        );
        if (typeof prop.description === 'string' && prop.description.trim().length > 0) {
          assert.ok(
            typeof prop['x-i18n'].zh.description === 'string' && prop['x-i18n'].zh.description.trim().length > 0,
            `${id}.${key}: missing x-i18n.zh.description`,
          );
        }
      }
    }
  });

  test('GitLab form fields switch cleanly between Chinese and English', () => {
    const gitlab = loadManifest('gitlab');
    const props = gitlab.configSchema.properties;

    const baseUrlZh = resolveSchemaFieldText(props.baseUrl, 'baseUrl', 'zh-CN');
    const baseUrlEn = resolveSchemaFieldText(props.baseUrl, 'baseUrl', 'en-US');
    assert.notEqual(baseUrlZh.title, baseUrlEn.title);
    assert.notEqual(baseUrlZh.description, baseUrlEn.description);
    assert.equal(baseUrlEn.title, 'GitLab Base URL');
    assert.match(baseUrlZh.title, /GitLab/);
    assert.match(baseUrlZh.description ?? '', /自建/);

    const projectsZh = resolveSchemaFieldText(props.projects, 'projects', 'zh');
    assert.match(projectsZh.title, /项目/);
    assert.match(projectsZh.description ?? '', /Todos/);
  });

  test('ConnectorSchemaField, ConnectAppModal, and ConnectorsView wire reactive locale resolution and autoAccountName sync', () => {
    const schemaFieldSrc = readFileSync(join(__dir, '../src/components/ConnectorSchemaField.tsx'), 'utf8');
    const connectModalSrc = readFileSync(join(__dir, '../src/components/ConnectAppModal.tsx'), 'utf8');
    const connectorsViewSrc = readFileSync(join(__dir, '../src/components/ConnectorsView.tsx'), 'utf8');

    assert.ok(schemaFieldSrc.includes('useLang()'), 'SchemaField must subscribe to useLang()');
    assert.ok(schemaFieldSrc.includes('resolveSchemaFieldText'), 'SchemaField must resolve x-i18n');
    assert.ok(connectModalSrc.includes('resolveSchemaFieldText'), 'ConnectAppModal must localize required checks');
    assert.ok(connectModalSrc.includes('formatMissingSchemaFields'), 'ConnectAppModal must localize backend missing keys');
    assert.ok(connectModalSrc.includes('resolveManifestGroupName'), 'ConnectAppModal must support manifest.i18n');
    assert.ok(connectModalSrc.includes('autoAccountNameRef'), 'ConnectAppModal must sync unmodified accountName on locale change');
    assert.ok(
      connectModalSrc.includes('m.setup?.modeLabel || resolveManifestName(m, locale)'),
      'variantModeLabel must fall back to m.setup.modeLabel before localized name',
    );

    const customModalStart = connectorsViewSrc.indexOf('function CustomConnectorModal');
    const customModalEnd = connectorsViewSrc.indexOf('function entryHealth');
    assert.ok(customModalStart > 0 && customModalEnd > customModalStart);
    assert.ok(
      connectorsViewSrc.slice(customModalStart, customModalEnd).includes('useLang()'),
      'CustomConnectorModal must subscribe to useLang()',
    );

    const viewStart = connectorsViewSrc.indexOf('export function ConnectorsView()');
    assert.ok(viewStart > 0);
    const viewSrc = connectorsViewSrc.slice(viewStart);
    assert.ok(viewSrc.includes('[data, manifests, groupById, bots, lang, locale]'), 'connectedTiles memo must depend on locale');
    assert.ok(
      viewSrc.includes('[manifestGroups, connectedGroupIds, activeCat, query, lang, locale]'),
      'availableGroups memo must depend on locale',
    );
  });
});
