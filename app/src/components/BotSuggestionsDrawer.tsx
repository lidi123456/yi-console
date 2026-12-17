// Slide-over drawer for Look Around (hard read-only proactive inspection) & Up Next suggestions.
// Disabled by default per Bot; clicking "Hand to Bot" prefills the composer without sending automatically.

import { useCallback, useEffect, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, navigate, toast } from '../store';
import { timeAgo } from '../util';
import {
  botCall,
  findBot,
  normSrc,
  prefillBotComposer,
  refreshBots,
  type BotConfig,
  type BotSuggestion,
} from '../bots';
import { Icon } from './Icon';
import { BotAvatar } from './BotAvatar';

const t = getT('bots');

interface LookAroundStatus {
  enabled: boolean;
  schedule: string;
  focus: string;
  lastRunAt?: number | null;
  failures: number;
}

interface SuggestionsResponse {
  suggestions: BotSuggestion[];
  lookAround: LookAroundStatus | null;
}

function sourceTag(source: string): string {
  const s = source.toLowerCase();
  if (s.includes('feishu')) return t('appGroupFeishuName');
  if (s === 'git') return 'Git';
  if (s === 'task') return t('lookAroundSrcTask');
  if (s === 'connector') return t('lookAroundSrcApp');
  return source;
}

export function BotSuggestionsDrawer({
  botId,
  botName,
  config,
  src,
  sessionId,
  onClose,
}: {
  botId: string;
  botName: string;
  config: BotConfig;
  src: string;
  sessionId?: string;
  onClose: () => void;
}) {
  useLang();
  useBack(true, onClose);

  const [list, setList] = useState<BotSuggestion[]>([]);
  const [status, setStatus] = useState<LookAroundStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [showConfig, setShowConfig] = useState(false);
  const [schedule, setSchedule] = useState<string>(config.lookAround?.schedule || 'weekdays-4h');
  const [focus, setFocus] = useState(config.lookAround?.focus || '');

  const reqIdRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const load = useCallback(() => {
    const reqId = ++reqIdRef.current;
    setLoading(true);
    botCall<SuggestionsResponse>('bots.suggestions', { id: botId }, src)
      .then((res) => {
        if (reqId !== reqIdRef.current) return;
        setList(res.suggestions ?? []);
        setStatus(res.lookAround ?? null);
        if (res.lookAround) {
          setSchedule(res.lookAround.schedule || 'weekdays-4h');
          setFocus(res.lookAround.focus || '');
        }
      })
      .catch((e) => {
        if (reqId !== reqIdRef.current) return;
        errorToast(e);
      })
      .finally(() => {
        if (reqId === reqIdRef.current) setLoading(false);
      });
  }, [botId, src]);

  useEffect(() => {
    load();
    return () => {
      reqIdRef.current += 1;
    };
  }, [load]);

  const saveLookAround = async (next: { enabled: boolean; schedule: string; focus: string }) => {
    setBusy(true);
    try {
      await botCall(
        'bots.save',
        {
          config: {
            ...config,
            lookAround: next,
          },
        },
        src,
      );
      await refreshBots(src);
      if (!mountedRef.current) return;
      setShowConfig(false);
      load();
    } catch (e) {
      if (mountedRef.current) errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const scanNow = async () => {
    setBusy(true);
    try {
      const res = await botCall<{ openCount?: number }>('bots.lookAroundNow', { id: botId }, src);
      if (mountedRef.current) toast(t('lookAroundScanDone', { n: res.openCount ?? 0 }), 'info');
      await refreshBots(src);
      if (!mountedRef.current) return;
      load();
    } catch (e) {
      if (mountedRef.current) errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const onStart = async (s: BotSuggestion) => {
    setBusy(true);
    try {
      const hostId = normSrc(src);
      let targetSid = sessionId || findBot(botId, hostId)?.session?.sessionId || '';
      if (!targetSid) {
        const info = await botCall<{ session?: { host?: string; sessionId?: string } | null }>(
          'bots.get',
          { id: botId },
          hostId,
        ).catch(() => null);
        if (!mountedRef.current) return;
        targetSid = info?.session?.sessionId || '';
      }
      if (!targetSid && config.enabled) {
        const restarted = await botCall<{ session?: { host?: string; sessionId?: string } | null }>(
          'bots.restart',
          { id: botId },
          hostId,
        );
        if (!mountedRef.current) return;
        targetSid = restarted?.session?.sessionId || '';
      }
      if (!targetSid) {
        if (mountedRef.current) toast(t('lookAroundNoSession'), 'error');
        return;
      }
      await botCall('bots.suggestionAction', { id: s.id, action: 'start' }, hostId);
      if (mountedRef.current) setList((cur) => cur.filter((x) => x.id !== s.id));
      await refreshBots(hostId);
      if (!mountedRef.current) return;
      navigate({ kind: 'session', hostId, sessionId: targetSid });
      prefillBotComposer(targetSid, s.draftPrompt);
      onClose();
    } catch (e) {
      if (mountedRef.current) errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const onDismiss = async (s: BotSuggestion) => {
    setBusy(true);
    try {
      await botCall('bots.suggestionAction', { id: s.id, action: 'dismiss' }, src);
      if (mountedRef.current) setList((cur) => cur.filter((x) => x.id !== s.id));
      await refreshBots(src);
    } catch (e) {
      if (mountedRef.current) errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const enabled = status?.enabled ?? config.lookAround?.enabled ?? false;

  return (
    <div className="drawer-bg" onClick={onClose}>
      <div className="drawer bot-side-drawer" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="bot-drawer-head">
          <div className="bot-drawer-head-main">
            <BotAvatar avatar={config.avatar} botId={botId} name={botName} size={22} />
            <div className="bot-drawer-head-col">
              <strong>{t('lookAroundTitle', { name: botName })}</strong>
              <span className="muted small">{t('lookAroundSubtitle')}</span>
            </div>
          </div>
          <div className="row">
            <button type="button" className="btn small" disabled={busy} onClick={() => void scanNow()}>
              {t('lookAroundScanNow')}
            </button>
            <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
              <Icon name="x" size={16} />
            </button>
          </div>
        </div>

        <div className="bot-la-bar">
          <label className="bot-drawer-toggle">
            <input
              type="checkbox"
              checked={enabled}
              disabled={busy}
              onChange={() => void saveLookAround({ enabled: !enabled, schedule, focus })}
            />
            <strong>{t('lookAroundToggle')}</strong>
            <span className="muted small">
              {enabled ? t('lookAroundOnHint') : t('lookAroundOffHint')}
            </span>
          </label>
          <button type="button" className="link-btn small" onClick={() => setShowConfig((v) => !v)}>
            {showConfig ? t('close') : t('lookAroundConfigure')}
          </button>
        </div>

        {showConfig && (
          <div className="bot-la-config">
            <div className="field">
              <label>{t('lookAroundScheduleLabel')}</label>
              <select value={schedule} onChange={(e) => setSchedule(e.target.value)}>
                <option value="weekdays-4h">{t('lookAroundSched4h')}</option>
                <option value="weekdays-2h">{t('lookAroundSched2h')}</option>
                <option value="mornings">{t('lookAroundSchedMorning')}</option>
                <option value="daily">{t('lookAroundSchedDaily')}</option>
              </select>
            </div>
            <div className="field">
              <label>{t('lookAroundFocusLabel')}</label>
              <input
                value={focus}
                onChange={(e) => setFocus(e.target.value)}
                placeholder={t('lookAroundFocusPlaceholder')}
              />
            </div>
            <div className="row">
              <span className="grow" />
              <button
                type="button"
                className="btn small primary"
                disabled={busy}
                onClick={() => void saveLookAround({ enabled, schedule, focus })}
              >
                {t('save')}
              </button>
            </div>
          </div>
        )}

        <div className="bot-drawer-body">
          {loading && list.length === 0 ? (
            <div className="bot-drawer-empty muted small">{t('loading')}</div>
          ) : list.length === 0 ? (
            <div className="bot-drawer-empty muted small">
              <p>{t('lookAroundEmpty')}</p>
            </div>
          ) : (
            <div className="bot-mem-list">
              {list.map((s) => (
                <div key={s.id} className="bot-sug-card">
                  <div className="bot-sug-head">
                    <span className={`bot-sug-src src-${s.source.toLowerCase()}`}>{sourceTag(s.source)}</span>
                    <strong className="bot-sug-title">{s.title}</strong>
                  </div>
                  <div className="bot-sug-why">{s.why}</div>
                  <div className="bot-sug-foot">
                    <span className="muted small">{timeAgo(s.updatedAt)}</span>
                    <div className="bot-sug-acts">
                      <button type="button" className="btn small ghost" disabled={busy} onClick={() => void onDismiss(s)}>
                        {t('lookAroundDismiss')}
                      </button>
                      <button type="button" className="btn small primary" disabled={busy} onClick={() => void onStart(s)}>
                        {t('lookAroundHandToBot')}
                      </button>
                    </div>
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>

        <div className="bot-drawer-foot">
          <span className="muted small">
            {status?.lastRunAt
              ? t('lookAroundLastScan', { when: timeAgo(status.lastRunAt) })
              : t('lookAroundAutoPauseHint')}
          </span>
          <span className="muted small">{t('lookAroundReadOnlyBadge')}</span>
        </div>
      </div>
    </div>
  );
}
