import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { describe, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import {
  formatScheduleSingleLine,
  parseCronSummary,
  parseScheduleMessage,
  SCHEDULE_ORIGIN,
} from '../src/scheduleMessage.ts';
import { isScheduleEligibleSession } from '../src/types.ts';

const TESTS_DIR = dirname(fileURLToPath(import.meta.url));
const APP_SRC = join(TESTS_DIR, '..', 'src');

describe('scheduleMessage envelope parser', () => {
  test('parses valid cron and once envelopes with escaped attributes', () => {
    const raw =
      '<yi-schedule id="sch_0123456789" name="Daily &quot;CI&quot; &lt;check&gt; &amp;amp; log" trigger="cron" expr="0 9 * * 1-5" run="7" scheduledAt="2026-12-23T09:00:00+08:00">\n' +
      'Line 1\nLine 2 with <raw> & "quotes"\n' +
      '</yi-schedule>';
    const parsed = parseScheduleMessage(raw);
    assert.ok(parsed);
    assert.equal(parsed.id, 'sch_0123456789');
    assert.equal(parsed.name, 'Daily "CI" <check> &amp; log');
    assert.equal(parsed.trigger, 'cron');
    assert.equal(parsed.expr, '0 9 * * 1-5');
    assert.equal(parsed.run, 7);
    assert.equal(parsed.scheduledAt, '2026-12-23T09:00:00+08:00');
    assert.equal(parsed.body, 'Line 1\nLine 2 with <raw> & "quotes"');
    assert.equal(
      formatScheduleSingleLine(raw),
      'Daily "CI" <check> &amp; log — Line 1 Line 2 with <raw> & "quotes"',
    );
  });

  test('parses one-shot envelope without expr attribute', () => {
    const raw =
      '<yi-schedule id="sch_once1" name="Check deploy" trigger="once" run="1" scheduledAt="2026-12-23T10:30:00+08:00">\n' +
      'Check deploy\n' +
      '</yi-schedule>';
    const parsed = parseScheduleMessage(raw);
    assert.ok(parsed);
    assert.equal(parsed.expr, undefined);
    assert.equal(parsed.trigger, 'once');
    assert.equal(formatScheduleSingleLine(raw), 'Check deploy');
  });

  test('rejects non-envelope or malformed inputs safely', () => {
    assert.equal(parseScheduleMessage('plain text'), null);
    assert.equal(parseScheduleMessage('<yi-schedule>missing attrs</yi-schedule>'), null);
    assert.equal(parseScheduleMessage('<yi-schedule name="no-id">hi</yi-schedule>'), null);
    assert.equal(SCHEDULE_ORIGIN, 'schedule');
  });
});

describe('isScheduleEligibleSession', () => {
  const base = {
    id: 's1',
    tool: 'claude',
    mode: 'structured',
    cwd: '/tmp/repo',
    title: 'Main',
    status: 'idle',
    createdAt: 1,
    updatedAt: 1,
    lastSeq: 0,
    pendingPermissions: 0,
    usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, cost: 0 },
  };

  test('allows only top-level structured AI sessions', () => {
    assert.equal(isScheduleEligibleSession(base), true);
    assert.equal(isScheduleEligibleSession({ ...base, mode: 'terminal' }), false);
    assert.equal(isScheduleEligibleSession({ ...base, tool: 'shell' }), false);
    assert.equal(isScheduleEligibleSession({ ...base, tool: 'files' }), false);
    assert.equal(isScheduleEligibleSession({ ...base, tool: 'browser' }), false);
    assert.equal(isScheduleEligibleSession({ ...base, sideChat: true, parentId: 'p' }), false);
    assert.equal(isScheduleEligibleSession({ ...base, bot: { botId: 'b1', botName: 'B', role: 'bot' } }), false);
    assert.equal(isScheduleEligibleSession({ ...base, review: { scope: 'uncommitted' } }), false);
    assert.equal(
      isScheduleEligibleSession({
        ...base,
        collab: { runId: 'r', taskId: 't', attemptId: 'a', attemptNo: 1, coordinatorPrincipalId: 'p', readOnly: false, readScope: 'none' },
      }),
      false,
    );
  });
});

describe('schedule UI & store regression guards', () => {
  test('store clears schedulesUnsupportedHosts on normalized connected status (never rawStatus.state)', () => {
    const storeSrc = readFileSync(join(APP_SRC, 'store.ts'), 'utf8');
    assert.equal(storeSrc.includes('rawStatus.state'), false);
    assert.match(
      storeSrc,
      /if \(status\.status === 'connected'\)\s*\{\s*schedulesUnsupportedHosts\.delete\(hostId\);/,
    );
  });

  test('ChatView schedule card carries data-seq and data-prompt-seq for outline, jump, search and quote', () => {
    const chatSrc = readFileSync(join(APP_SRC, 'components/ChatView.tsx'), 'utf8');
    assert.match(
      chatSrc,
      /<div key=\{it\.key\} data-key=\{it\.key\} data-seq=\{it\.seq\} data-prompt-seq=\{it\.seq\} className="msg-schedule">/,
    );
  });

  test('ScheduleDock and ScheduleModal adjust countdowns by host clock offset and handle skipped/precision edges', () => {
    const dockSrc = readFileSync(join(APP_SRC, 'components/ScheduleDock.tsx'), 'utf8');
    const modalSrc = readFileSync(join(APP_SRC, 'components/ScheduleModal.tsx'), 'utf8');
    const composerSrc = readFileSync(join(APP_SRC, 'components/Composer.tsx'), 'utf8');
    assert.match(dockSrc, /getHostClockOffset\(hostId\)/);
    assert.match(dockSrc, /if \(info\.scheduleCount === 0\)/);
    assert.match(dockSrc, /case 'skipped':\s*return \{[^}]*t\('statusSkipped'\)/);
    assert.match(dockSrc, /formatCronCadence\(s\.cronExpr\)/);
    assert.match(modalSrc, /getHostClockOffset\(hostId\)/);
    assert.match(modalSrc, /hostNow \+ 30 \* 60 \* 1000/);
    assert.match(modalSrc, /step=\{1\}/);
    assert.match(modalSrc, /if \(!editing \|\| enabled !== editing\.enabled\)/);
    assert.match(modalSrc, /keepExistingOnceTrigger/);
    assert.match(modalSrc, /keepExistingExpired/);
    assert.match(modalSrc, /previewBlocksSave/);
    assert.match(composerSrc, /queued\.find\(\(q\) => q\.origin !== SCHEDULE_ORIGIN\)/);
    assert.match(composerSrc, /queued\.some\(\(q\) => q\.origin !== SCHEDULE_ORIGIN\)/);
  });
});

describe('parseCronSummary', () => {
  test('parses common 5-field cron cadences and falls back to null on complex ones', () => {
    assert.deepEqual(parseCronSummary('* * * * *'), { kind: 'everyMinute' });
    assert.deepEqual(parseCronSummary('*/15 * * * *'), { kind: 'everyNMinutes', n: 15 });
    assert.deepEqual(parseCronSummary('0 * * * *'), { kind: 'hourly', minute: '00', onTheHour: true });
    assert.deepEqual(parseCronSummary('30 * * * *'), { kind: 'hourly', minute: '30', onTheHour: false });
    assert.deepEqual(parseCronSummary('0 */4 * * *'), { kind: 'everyNHours', n: 4, minute: '00', onTheHour: true });
    assert.deepEqual(parseCronSummary('0 9 * * *'), { kind: 'daily', time: '09:00' });
    assert.deepEqual(parseCronSummary('30 8 * * 1-5'), { kind: 'weekdays', time: '08:30' });
    assert.deepEqual(parseCronSummary('0 10 * * 0,6'), { kind: 'weekends', time: '10:00' });
    assert.deepEqual(parseCronSummary('0 9 * * 1'), { kind: 'weekly', weekday: 1, time: '09:00' });
    assert.deepEqual(parseCronSummary('0 9 * * 7'), { kind: 'weekly', weekday: 0, time: '09:00' });
    assert.deepEqual(parseCronSummary('15 14 1 * *'), { kind: 'monthly', day: 1, time: '14:15' });
    assert.equal(parseCronSummary('0 9,18 * * 1-5'), null);
    assert.equal(parseCronSummary('0 9 1 1 *'), null);
    assert.equal(parseCronSummary('bad'), null);
  });
});
