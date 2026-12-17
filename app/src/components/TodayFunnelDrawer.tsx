// Slide-out "Today's Message Funnel & 1-Click Rule Correction" Drawer (Chat-First v4).
// Gives Bot owners instant visibility into what L1 filtered vs routed today, which rule matched,
// and 1-click correction buttons that send a natural-language adjustment turn back into Bot chat.

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, toast } from '../store';
import { botCall, type FunnelEventRow, type FunnelReport } from '../bots';
import { fmtTime } from './BotActivity';
import { Icon } from './Icon';
import { BotAvatar } from './BotAvatar';

const t = getT('bots');

function dispLabel(d: string): string {
  switch (d) {
    case 'filtered':
    case 'ignored':
      return t('funnelDispFiltered');
    case 'recorded':
    case 'observed':
      return t('funnelDispRecorded');
    case 'spawned':
    case 'delivered':
    case 'handled':
      return t('funnelDispHandled');
    case 'queued':
    case 'attached':
      return t('funnelDispRouted');
    default:
      return d;
  }
}

function dispTone(d: string): string {
  if (d === 'filtered' || d === 'ignored') return 'drop';
  if (d === 'recorded' || d === 'observed') return 'rec';
  if (d === 'spawned' || d === 'handled' || d === 'delivered' || d === 'queued' || d === 'attached') return 'ok';
  return 'muted';
}

export function TodayFunnelDrawer({
  botId,
  botName,
  botAvatar,
  src,
  sessionId,
  onClose,
}: {
  botId: string;
  botName: string;
  botAvatar?: string | null;
  src: string;
  sessionId?: string | null;
  onClose: () => void;
}) {
  useBack(true, onClose);
  const [, lang] = useLang();
  const [report, setReport] = useState<FunnelReport | null>(null);
  const [filter, setFilter] = useState<'all' | 'filtered' | 'routed'>('all');
  const [busy, setBusy] = useState(false);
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
    botCall<FunnelReport>('bots.funnel', { id: botId, limit: 40 }, src)
      .then((res) => {
        if (reqId !== reqIdRef.current) return;
        setReport(res);
      })
      .catch((e) => {
        if (reqId !== reqIdRef.current) return;
        errorToast(e);
      });
  }, [botId, src]);

  useEffect(() => {
    setReport(null);
    load();
    return () => {
      reqIdRef.current += 1;
    };
  }, [load]);

  const tabLabels = useMemo(
    () => ({
      all: t('funnelTabAll'),
      filtered: t('funnelTabFiltered'),
      routed: t('funnelTabRouted'),
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [lang],
  );

  const rows = useMemo(() => {
    const all = report?.events ?? [];
    if (filter === 'filtered') return all.filter((e) => ['filtered', 'ignored', 'recorded', 'observed'].includes(e.disposition));
    if (filter === 'routed') return all.filter((e) => !['filtered', 'ignored', 'recorded', 'observed'].includes(e.disposition));
    return all;
  }, [report, filter]);

  const sendCorrection = async (ev: FunnelEventRow, kind: 'should_route' | 'ask_first' | 'should_drop') => {
    if (busy) return;
    if (!sessionId) {
      toast(t('funnelNoSession'), 'error');
      return;
    }
    const sender = ev.senderName || ev.sender || t('funnelUnknownSender');
    const channel = ev.channelName || ev.channelType || ev.connectorId;
    const excerpt = (ev.text || '').replace(/\s+/g, ' ').trim().slice(0, 140);
    const ruleRef = ev.matchedRuleName || ev.matchedRuleId || t('funnelDefaultRule');
    const text =
      kind === 'should_route'
        ? t('funnelCorrectShouldRoute', { sender, channel, text: excerpt, rule: ruleRef })
        : kind === 'ask_first'
          ? t('funnelCorrectAskFirst', { sender, channel, text: excerpt })
          : t('funnelCorrectShouldDrop', { sender, channel, text: excerpt });

    setBusy(true);
    try {
      await botCall('bots.send', { id: botId, sessionId, text, queue: true }, src);
      toast(t('funnelCorrectionSent'), 'info');
      onClose();
    } catch (e) {
      errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const c = report?.counts;

  return (
    <div className="funnel-bg" onClick={onClose}>
      <aside className="funnel-drawer" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="funnel-head">
          <div className="row">
            <BotAvatar avatar={botAvatar} botId={botId} name={botName} size={20} />
            <strong>{t('funnelTitle', { name: botName })}</strong>
          </div>
          <div className="row">
            <button type="button" className="icon-btn" title={t('refresh')} onClick={load}>
              <Icon name="refresh" size={14} />
            </button>
            <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
              <Icon name="x" size={16} />
            </button>
          </div>
        </div>

        {/* 4-metric summary strip */}
        <div className="funnel-metrics">
          <div className="funnel-metric">
            <span className="funnel-metric-n">{c?.received ?? 0}</span>
            <span className="funnel-metric-l">{t('funnelReceived')}</span>
          </div>
          <div className="funnel-metric">
            <span className="funnel-metric-n">{(c?.filtered ?? 0) + (c?.recorded ?? 0)}</span>
            <span className="funnel-metric-l">{t('funnelFiltered')}</span>
          </div>
          <div className="funnel-metric ok">
            <span className="funnel-metric-n">{c?.autoDone ?? 0}</span>
            <span className="funnel-metric-l">{t('funnelAutoDone')}</span>
          </div>
          <div className={`funnel-metric ${(c?.pending ?? 0) > 0 ? 'warn' : ''}`}>
            <span className="funnel-metric-n">{c?.pending ?? 0}</span>
            <span className="funnel-metric-l">{t('funnelPending')}</span>
          </div>
        </div>

        <div className="funnel-tabs" role="tablist">
          {(['all', 'filtered', 'routed'] as const).map((tab) => (
            <button
              key={tab}
              type="button"
              role="tab"
              aria-selected={filter === tab}
              className={`conn-cat-tab ${filter === tab ? 'active' : ''}`}
              onClick={() => setFilter(tab)}
            >
              {tabLabels[tab]}
            </button>
          ))}
        </div>

        <div className="funnel-body">
          {!report ? (
            <p className="muted small">{t('loading')}</p>
          ) : rows.length === 0 ? (
            <div className="funnel-empty muted small">{t('funnelEmpty')}</div>
          ) : (
            <div className="funnel-list">
              {rows.map((ev) => {
                const isDropped = ['filtered', 'ignored', 'recorded', 'observed'].includes(ev.disposition);
                return (
                  <div key={ev.id} className="funnel-item">
                    <div className="funnel-item-top">
                      <span className={`funnel-disp tone-${dispTone(ev.disposition)}`}>{dispLabel(ev.disposition)}</span>
                      <span className="funnel-sender truncate">
                        {ev.senderName || ev.sender || ev.connectorId}
                        {ev.channelName ? ` · ${ev.channelName}` : ''}
                      </span>
                      <span className="muted small">{fmtTime(ev.at)}</span>
                    </div>
                    <div className="funnel-text">{ev.text || t('funnelNoText')}</div>
                    <div className="funnel-item-foot">
                      <span className="funnel-rule-tag truncate" title={ev.note || undefined}>
                        <Icon name="outline" size={11} />{' '}
                        {ev.matchedRuleName
                          ? t('funnelMatchedRule', { rule: ev.matchedRuleName })
                          : t('funnelDefaultRule')}
                      </span>
                      <div className="funnel-item-actions">
                        {isDropped ? (
                          <button
                            type="button"
                            className="btn small"
                            disabled={busy}
                            onClick={() => void sendCorrection(ev, 'should_route')}
                          >
                            {t('funnelBtnShouldRoute')}
                          </button>
                        ) : (
                          <>
                            <button
                              type="button"
                              className="btn small"
                              disabled={busy}
                              onClick={() => void sendCorrection(ev, 'ask_first')}
                            >
                              {t('funnelBtnAskFirst')}
                            </button>
                            <button
                              type="button"
                              className="btn small ghost"
                              disabled={busy}
                              onClick={() => void sendCorrection(ev, 'should_drop')}
                            >
                              {t('funnelBtnShouldDrop')}
                            </button>
                          </>
                        )}
                      </div>
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </aside>
    </div>
  );
}
