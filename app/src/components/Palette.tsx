import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { hasNoPrimaryOrCtrlMod, isImeComposing, isMacPlatform, isPrimaryMod } from '../keyboard';
import { getState, goBack, goForward, navigate, openCliImportModal, orderedSessions, openNewSession, setState, skey, toggleSidebar, useStore } from '../store';
import { openQuickCapture, openQuickSwitcher } from '../notes';
import { openFileInPanel, renameSession } from './SessionActions';
import { filePanelCwdKey, readFilePanelTabs } from '../filePanelLayout';
import { isDiskBackedTabKey, stripDiffTabPrefix } from '../fileTabPredicates';
import { isHostSession, resolveSessionBadge, sessionToolLabel } from '../types';
import { HighlightText, buildCrossHostMessageMatches, useSessionContentSearch } from '../sessionContentSearch';
import { basename, fuzzyScore, lsGet, timeAgo } from '../util';
import { Icon, StatusSpinner, ToolBadge, type IconName } from './Icon';
import { unseenTurn, useSeenVersion } from '../overview';
import { isSessionUnread, sessionStatusClass } from '../sidebarStatus';

const t = getT('palette');

interface Entry {
  key: string;
  label: string;
  sub?: string;
  snippet?: string;
  matchCount?: number;
  sectionHeader?: string;
  hostSessionKey?: string;
  icon?: IconName;
  tool?: string;
  toolLabel?: string;
  toolColor?: string;
  cls?: string;
  hotkey?: string;
  run: () => void;
}

const isMac = isMacPlatform();
export const MOD = isMac ? '⌘' : 'Ctrl';

function isEditableFocusTarget(target: EventTarget | null): boolean {
  const el = target instanceof Element ? target : document.activeElement;
  if (!el) return false;
  return Boolean(el.closest('input, textarea, [contenteditable="true"], [contenteditable=""], .cm-editor, .xterm, .term'));
}

export function getShortcuts(): [string, string][] {
  return [
    [`${MOD}+K`, t('shortcuts.palette')],
    [`${MOD}+P`, t('shortcuts.quickOpen')],
    [`${MOD}+F`, t('shortcuts.findInSession')],
    [`${MOD}+1..6`, t('shortcuts.prioritySession')],
    [`${MOD}+Shift+F`, t('search.all')],
    [`${MOD}+N`, t('shortcuts.newSession', { key: isMac ? '⌥N' : 'Alt+N' })],
    [isMac ? '⌥↑ / ⌥↓' : 'Alt+↑ / Alt+↓', t('shortcuts.switchSession')],
    [isMac ? '⌥⇧↑ / ↓' : 'Alt+Shift+↑ / ↓', t('shortcuts.switchPrompt')],
    [isMac ? '⌘[ / ⌘]' : 'Alt+← / Alt+→', t('shortcuts.backForward')],
    [isMac ? 'Ctrl+- / Ctrl+Shift+-' : 'Alt+Shift+← / →', t('shortcuts.fileBackForward')],
    [`${MOD}+B`, t('shortcuts.sidebar')],
    ['F2', t('shortcuts.rename')],
    ['Esc', t('shortcuts.interrupt')],
    ['Shift+Tab', t('shortcuts.permissionMode')],
    ['/', t('shortcuts.slash')],
    ['@', t('shortcuts.mention')],
  ];
}

function newSession() {
  const s = getState();
  const v = s.view;
  if (v.kind === 'new' && !v.hostId && !v.cwd && !v.resumeId && !v.handoff) return;
  const hostId =
    ('hostId' in v && v.hostId && s.hosts.some((h) => h.config.id === v.hostId && h.status.status === 'connected') ? v.hostId : null) ??
    s.hosts.find((h) => h.status.status === 'connected')?.config.id;
  if (!hostId) {
    openNewSession({});
    return;
  }
  const cur = v.kind === 'session' ? s.sessions[v.hostId]?.find((x) => x.id === v.sessionId) : undefined;
  openNewSession({ hostId, cwd: cur?.cwd });
}

function stepSession(d: 1 | -1) {
  const list = orderedSessions();
  if (!list.length) return;
  const v = getState().view;
  const i = v.kind === 'session' ? list.findIndex((x) => x.hostId === v.hostId && x.s.id === v.sessionId) : -1;
  const n = list[(i + d + list.length) % list.length];
  navigate({ kind: 'session', hostId: n.hostId, sessionId: n.s.id });
}

/** Global shortcuts, mounted once by App */
export function useShortcuts() {
  useEffect(() => {
    const f = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      const mod = isPrimaryMod(e, isMac);
      const noMod = hasNoPrimaryOrCtrlMod(e);
      const k = e.key.toLowerCase();
      if (mod && !e.shiftKey && !e.altKey && k === 'k') {
        e.preventDefault();
        setState((s) => ({ palette: !s.palette }));
      } else if (mod && e.shiftKey && !e.altKey && k === 'f') {
        e.preventDefault();
        navigate({ kind: 'search' });
      } else if (mod && e.shiftKey && !e.altKey && k === 'n') {
        e.preventDefault();
        openQuickCapture();
      } else if (
        (mod && !e.shiftKey && !e.altKey && k === 'n') ||
        (e.altKey && noMod && !e.shiftKey && (k === 'n' || e.code === 'KeyN') && (!isMac || !isEditableFocusTarget(e.target)))
      ) {
        e.preventDefault();
        newSession();
      } else if (
        e.altKey &&
        noMod &&
        !e.shiftKey &&
        (e.key === 'ArrowUp' || e.key === 'ArrowDown') &&
        (!isMac || !isEditableFocusTarget(e.target))
      ) {
        e.preventDefault();
        stepSession(e.key === 'ArrowUp' ? -1 : 1);
      } else if (!isMac && !e.defaultPrevented && e.altKey && noMod && !e.shiftKey && (e.key === 'ArrowLeft' || e.key === 'ArrowRight')) {
        e.preventDefault();
        if (e.key === 'ArrowLeft') goBack();
        else goForward();
      } else if (
        isMac &&
        !e.defaultPrevented &&
        e.metaKey &&
        !e.ctrlKey &&
        !e.altKey &&
        !e.shiftKey &&
        (e.key === '[' ||
          e.key === ']' ||
          ((e.key === 'Unidentified' || e.key === 'Process' || (e.key.length === 1 && e.key.charCodeAt(0) > 127)) &&
            (e.code === 'BracketLeft' || e.code === 'BracketRight')))
      ) {
        e.preventDefault();
        if (e.key === '[' || e.code === 'BracketLeft') goBack();
        else goForward();
      } else if (mod && !e.shiftKey && !e.altKey && k === 'b') {
        e.preventDefault();
        toggleSidebar();
      } else if (e.key === 'F2' && noMod && !e.altKey) {
        const v = getState().view;
        const info = v.kind === 'session' ? getState().sessions[v.hostId]?.find((x) => x.id === v.sessionId) : undefined;
        if (info && v.kind === 'session') {
          e.preventDefault();
          renameSession(v.hostId, info);
        }
      }
    };
    // Mouse side buttons for back / forward (skipped if FilePanel already consumed the click)
    const m = (e: MouseEvent) => {
      if (e.defaultPrevented) return;
      if (e.button === 3 || e.button === 4) {
        e.preventDefault();
        if (e.button === 3) goBack();
        else goForward();
      }
    };
    window.addEventListener('keydown', f);
    window.addEventListener('mouseup', m);
    return () => {
      window.removeEventListener('keydown', f);
      window.removeEventListener('mouseup', m);
    };
  }, []);
}

export function Palette() {
  const open = useStore((s) => s.palette);
  const hosts = useStore((s) => s.hosts);
  const sessions = useStore((s) => s.sessions);
  const view = useStore((s) => s.view);
  const seenV = useSeenVersion();
  const [, lang] = useLang();
  const [q, setQ] = useState('');
  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const list = useRef<HTMLDivElement>(null);
  const navMode = useRef<'key' | 'mouse'>('key');

  const connectedHostIds = useMemo(
    () => hosts.filter((h) => h.status.status === 'connected').map((h) => h.config.id),
    [hosts],
  );
  const contentSearch = useSessionContentSearch({
    hostIds: connectedHostIds,
    query: q,
    scope: 'host',
    limit: 20,
    enabled: open,
  });

  const close = () => setState({ palette: false });
  useBack(open, close);

  useEffect(() => {
    if (open) {
      setQ('');
      navMode.current = 'key';
      setSelectedKey(null);
    }
  }, [open]);

  const entries = useMemo(() => {
    if (!open) return [];
    const hostName = (id: string) => hosts.find((h) => h.config.id === id)?.config.name ?? '';
    const rawSess = orderedSessions().map(({ hostId, s }) => {
      const cls = sessionStatusClass(s);
      const isCur = view.kind === 'session' && view.hostId === hostId && view.sessionId === s.id;
      const badgeCls =
        cls === 'busy' || cls === 'attn' || cls === 'err'
          ? cls
          : isSessionUnread(s, { unseen: unseenTurn(hostId, s), active: isCur })
            ? 'unread'
            : undefined;
      const prio = badgeCls === 'attn' || badgeCls === 'err' ? 0 : badgeCls === 'unread' ? 1 : 2;
      const hostHello = hosts.find((h) => h.config.id === hostId)?.status.hello;
      const acpAgents = hostHello?.acpAgents;
      const hostAgentsList = hostHello?.agents;
      const badge = resolveSessionBadge(s, hostAgentsList, acpAgents);
      return {
        prio,
        updatedAt: s.updatedAt,
        entry: {
          key: `s-${hostId}-${s.id}`,
          hostSessionKey: `${hostId}::${s.id}`,
          label: s.title || t('untitledSession'),
          sub: `${sessionToolLabel(s, acpAgents, hostAgentsList)} · ${hostName(hostId)} · ${s.tool === 'browser' ? (s.browser?.profileName || '') : basename(s.cwd)} · ${timeAgo(s.updatedAt)}`,
          tool: badge.tool,
          toolLabel: badge.label,
          toolColor: badge.color,
          cls: badgeCls,
          run: () => navigate({ kind: 'session', hostId, sessionId: s.id }),
        } as Entry,
      };
    });
    const prioritySess = [...rawSess]
      .sort((a, b) => a.prio - b.prio || b.updatedAt - a.updatedAt)
      .map((x, idx) => (idx < 6 ? { ...x.entry, hotkey: `${MOD}+${idx + 1}` } : x.entry));
    const sess: Entry[] = rawSess.map((x) => x.entry);
    // Index open FilePanel tabs for the active session so Cmd+K can jump straight to open editor/diff tabs
    const openTabEntries: Entry[] = [];
    if (view.kind === 'session') {
      try {
        const curSess = sessions[view.hostId]?.find((x) => x.id === view.sessionId);
        const sessionKey = skey(view.hostId, view.sessionId);
        const panelCwd = lsGet<string>(filePanelCwdKey(sessionKey), '');
        const activeCwd = panelCwd || curSess?.cwd || '';
        const saved = activeCwd
          ? readFilePanelTabs(sessionKey, activeCwd, {
              standalone: curSess?.tool === 'files',
              baseCwd: curSess?.cwd,
              hostId: view.hostId,
              sessionId: view.sessionId,
            })
          : null;
        const list = saved?.tabs ?? [];
        const seenPaths = new Set<string>();
        for (const raw of list.slice(0, 30)) {
          if (!raw || !isDiskBackedTabKey(raw)) continue;
          const p = stripDiffTabPrefix(raw);
          if (!p || seenPaths.has(p)) continue;
          seenPaths.add(p);
          openTabEntries.push({
            key: `tab-${p}`,
            label: basename(p),
            sub: p,
            icon: 'file',
            run: () => openFileInPanel(view.hostId, view.sessionId, p),
          });
        }
      } catch { /* ignore */ }
    }
    const v = getState().view;
    const activeHostId =
      ('hostId' in v && v.hostId && hosts.some((h) => h.config.id === v.hostId && h.status.status === 'connected')
        ? v.hostId
        : null) ?? hosts.find((h) => h.status.status === 'connected')?.config.id;
    const activeCwd = v.kind === 'session' ? sessions[v.hostId]?.find((x) => x.id === v.sessionId)?.cwd : undefined;
    const acts: Entry[] = [
      { key: 'a-new', label: t('actions.newSession'), icon: 'plus', hotkey: `${MOD}+N`, run: newSession },
      ...(activeHostId
        ? [
            {
              key: 'a-cli-import',
              label: t('actions.continueCli'),
              icon: 'history' as const,
              sub: t('actions.continueCliSub'),
              run: () => openCliImportModal(activeHostId, activeCwd),
            },
          ]
        : []),
      { key: 'a-home', label: t('actions.overview'), icon: 'home', run: () => navigate({ kind: 'home' }) },
      { key: 'a-notes', label: getT('notes')('notes'), icon: 'note', run: () => navigate({ kind: 'notes' }) },
      { key: 'a-quick-note', label: getT('notes')('quickCaptureTitle'), icon: 'plus', run: () => openQuickCapture() },
      { key: 'a-note-jump', label: getT('notes')('quickSwitcherPh'), icon: 'search', run: () => openQuickSwitcher() },
      { key: 'a-hosts', label: t('actions.hosts'), icon: 'server', run: () => navigate({ kind: 'hosts' }) },
      { key: 'a-prefs', label: t('actions.prefs'), icon: 'settings', sub: t('actions.prefsSub'), run: () => navigate({ kind: 'prefs' }) },
    ];
    for (const h of hosts.filter((x) => x.status.status === 'connected')) {
      const id = h.config.id;
      const n = h.config.name;
      acts.push(
        { key: `h-browser-${id}`, label: t('host.browser', { name: n }), icon: 'globe', run: () => openNewSession({ hostId: id, tool: 'browser' }) },
        { key: `h-hist-${id}`, label: t('host.history', { name: n }), icon: 'history', run: () => navigate({ kind: 'history', hostId: id }) },
        { key: `h-files-${id}`, label: t('host.files', { name: n }), icon: 'folder', run: () => navigate({ kind: 'files', hostId: id }) },
        { key: `h-stats-${id}`, label: t('host.stats', { name: n }), icon: 'chart', run: () => navigate({ kind: 'stats', hostId: id }) },
        { key: `h-ports-${id}`, label: t('host.ports', { name: n }), icon: 'external', run: () => navigate({ kind: 'ports', hostId: id }) },
        { key: `h-mem-${id}`, label: t('host.memory', { name: n }), icon: 'book', run: () => navigate({ kind: 'memory', hostId: id }) },
        { key: `h-set-${id}`, label: t('host.settings', { name: n }), icon: 'settings', sub: t('host.settingsSub'), run: () => navigate({ kind: 'settings', hostId: id }) },
      );
    }
    const query = q.trim();
    const search: Entry = {
      key: 'a-search',
      label: query ? t('search.query', { query }) : t('search.all'),
      icon: 'search',
      hotkey: `${MOD}+Shift+F`,
      run: () => navigate({ kind: 'search', q: query || undefined }),
    };
    if (!query) return [...prioritySess.slice(0, 12), ...openTabEntries.slice(0, 4), ...acts, search];
    const ranked = [...sess, ...openTabEntries, ...acts]
      .map((e) => ({ e, s: Math.max(fuzzyScore(e.label, query) * 2, fuzzyScore(e.sub ?? '', query)) }))
      .filter((x) => x.s >= 0)
      .sort((a, b) => b.s - a.s)
      .map((x) => x.e)
      .slice(0, 40);

    const matchedSessionKeys = new Set<string>();
    for (const e of ranked) {
      if (e.hostSessionKey) matchedSessionKeys.add(e.hostSessionKey);
    }
    const msgMatches = buildCrossHostMessageMatches(
      contentSearch.hitsByHost,
      sessions,
      matchedSessionKeys,
      (_hid, s) => isHostSession(s),
      20,
    );
    const msgEntries: Entry[] = msgMatches.map(({ hostId, session: s, hit }, idx) => {
      const cls = sessionStatusClass(s);
      const isCur = view.kind === 'session' && view.hostId === hostId && view.sessionId === s.id;
      const badgeCls =
        cls === 'busy' || cls === 'attn' || cls === 'err'
          ? cls
          : isSessionUnread(s, { unseen: unseenTurn(hostId, s), active: isCur })
            ? 'unread'
            : undefined;
      const hostHello = hosts.find((h) => h.config.id === hostId)?.status.hello;
      const acpAgents = hostHello?.acpAgents;
      const hostAgentsList = hostHello?.agents;
      const badge = resolveSessionBadge(s, hostAgentsList, acpAgents);
      return {
        key: `sm-${hostId}-${s.id}`,
        label: s.title || t('untitledSession'),
        sub: `${sessionToolLabel(s, acpAgents, hostAgentsList)} · ${hostName(hostId)} · ${basename(s.cwd)} · ${timeAgo(hit.ts || s.updatedAt)}`,
        snippet: hit.snippet,
        matchCount: hit.matchCount,
        sectionHeader: idx === 0 ? t('search.userMessageMatches') : undefined,
        tool: badge.tool,
        toolLabel: badge.label,
        toolColor: badge.color,
        cls: badgeCls,
        run: () => navigate({ kind: 'session', hostId, sessionId: s.id, seq: hit.seq }),
      };
    });

    return [...ranked, ...msgEntries, search];
    // seenV: unseenTurn reads the seen marks
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, q, hosts, sessions, view, lang, seenV, contentSearch.hitsByHost]);

  const sel = useMemo(() => {
    if (!entries.length) return 0;
    if (selectedKey) {
      const idx = entries.findIndex((e) => e.key === selectedKey);
      if (idx >= 0) return idx;
    }
    return 0;
  }, [entries, selectedKey]);

  useEffect(() => {
    navMode.current = 'key';
    setSelectedKey(null);
  }, [q]);
  useEffect(() => {
    if (navMode.current !== 'key') return;
    list.current?.querySelector('.active')?.scrollIntoView({ block: 'nearest' });
  }, [sel, selectedKey]);

  if (!open) return null;
  const pick = (e?: Entry) => {
    if (!e) return;
    close();
    e.run();
  };
  return (
    <div className="palette-scrim" onMouseDown={close}>
      <div className="palette" onMouseDown={(e) => e.stopPropagation()}>
        <div className="palette-input">
          <Icon name="search" size={16} />
          <input
            autoFocus
            value={q}
            placeholder={t('placeholder')}
            onChange={(e) => setQ(e.target.value)}
            onKeyDown={(e) => {
              if (isImeComposing(e)) return;
              const mod = isPrimaryMod(e);
              if (mod && !e.shiftKey && !e.altKey && !q.trim() && e.key >= '1' && e.key <= '6') {
                const idx = Number(e.key) - 1;
                if (entries[idx]?.hotkey === `${MOD}+${idx + 1}`) {
                  e.preventDefault();
                  pick(entries[idx]);
                  return;
                }
              }
              if (e.key === 'Escape') {
                e.preventDefault();
                e.stopPropagation();
                close();
              } else if (e.key === 'ArrowDown') {
                e.preventDefault();
                if (!entries.length) return;
                navMode.current = 'key';
                const next = entries[(sel + 1) % entries.length];
                setSelectedKey(next?.key ?? null);
              } else if (e.key === 'ArrowUp') {
                e.preventDefault();
                if (!entries.length) return;
                navMode.current = 'key';
                const next = entries[(sel - 1 + entries.length) % entries.length];
                setSelectedKey(next?.key ?? null);
              } else if (e.key === 'Enter') {
                e.preventDefault();
                pick(entries[sel]);
              }
            }}
          />
          {contentSearch.loading && q.trim() && <StatusSpinner size={14} />}
        </div>
        <div className="palette-list" ref={list}>
          {entries.map((e, i) => (
            <div key={e.key}>
              {e.sectionHeader && (
                <div className="palette-sec-hd" aria-hidden="true">
                  <Icon name="chat" size={12} />
                  <span>{e.sectionHeader}</span>
                </div>
              )}
              <button
                className={`palette-item ${e.snippet ? 'has-snippet' : ''} ${i === sel ? 'active' : ''}`}
                onMouseMove={() => {
                  if (sel !== i) {
                    navMode.current = 'mouse';
                    setSelectedKey(e.key);
                  }
                }}
                onClick={() => pick(e)}
              >
                {e.snippet ? (
                  <>
                    <span className="palette-item-main">
                      {e.tool ? <ToolBadge tool={e.tool} size={18} label={e.toolLabel} color={e.toolColor} /> : <Icon name={e.icon ?? 'chat'} size={16} />}
                      <span className="palette-label truncate">{e.label}</span>
                      {e.cls === 'busy' ? <StatusSpinner size={12} /> : e.cls && <span className={`sdot sdot-${e.cls}`} />}
                      {e.sub && <span className="palette-sub truncate">{e.sub}</span>}
                    </span>
                    <span className="palette-item-snippet">
                      <span className="row-match-icon" aria-hidden="true">↳</span>
                      <span className="palette-item-snippet-text">
                        <HighlightText text={e.snippet} query={q} />
                      </span>
                      {e.matchCount && e.matchCount > 1 && (
                        <span className="palette-item-cnt" title={t('search.matchCountTooltip', { count: e.matchCount })}>
                          +{e.matchCount - 1}
                        </span>
                      )}
                    </span>
                  </>
                ) : (
                  <>
                    {e.tool ? <ToolBadge tool={e.tool} size={18} label={e.toolLabel} color={e.toolColor} /> : <Icon name={e.icon ?? 'chat'} size={16} />}
                    <span className="palette-label truncate">{e.label}</span>
                    {e.cls === 'busy' ? <StatusSpinner size={12} /> : e.cls && <span className={`sdot sdot-${e.cls}`} />}
                    {e.sub && <span className="palette-sub truncate">{e.sub}</span>}
                    {e.hotkey && <kbd className="palette-hotkey hide-mobile">{e.hotkey}</kbd>}
                  </>
                )}
              </button>
            </div>
          ))}
        </div>
        <div className="palette-foot hide-mobile">
          {getShortcuts().slice(0, 7).map(([k, d]) => (
            <span key={k}>
              <kbd>{k}</kbd> {d.split(/\uff08|\(/)[0].trim()}
            </span>
          ))}
        </div>
      </div>
    </div>
  );
}
