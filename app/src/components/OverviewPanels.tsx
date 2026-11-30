// The parts of the overview page around the board: quick start with drafts, projects, activity, the last 7 days and
// the quota dialog. Everything that asks a host for data does so only while the page is visible and the panel is on
// screen, and caches the answer (see docs/internals/frontend-ui.md, "Overview").
import { useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { addDraft, projKey, removeDraft, useDrafts, useFeed, usePageVisible, type Draft, type FeedItem } from '../overview';
import { permLabel, permModes } from '../perm';
import { errorToast, navigate, openNewSession, toast, useStore, type HostEntry } from '../store';
import { setComposerText } from '../composerState';
import { sideChatTitle } from '../sideChat';
import { rpc } from '../transport';
import { isHostSession, sessionProjectDir, TOOL_LABEL, type GitStatus, type SessionInfo, type ToolKind } from '../types';
import {
  buildChartBuckets,
  buildHeatmapGrid,
  dayKey,
  fmtTokens,
  formatRangeShort,
  HEATMAP_DAYS,
  HEATMAP_RANGE,
  resolveRangeBounds,
  tokensOf,
  useMultiHostStats,
  type StatsRange,
  type StatsRangePreset,
} from '../stats';
import { basename, clock, isMobile, lsGet, lsSet, shortPath, timeAgo } from '../util';
import { type Attached, FILE_MAX, IMAGE_TYPES, localPaths, readImage, refOf, uploadChunked } from './Composer';
import type { Item } from './Home';
import { Icon, ToolBadge } from './Icon';
import { openImage } from './Lightbox';
import { DirPicker, PREFS_KEY, prefModel, recentDirs, rememberDir, type ToolPrefs } from './NewSession';
import { openMenu, type MenuItem } from './Overlay';
import { showChanges } from './SessionActions';
import { QuotaCard, quotaToolsFor } from './StatsView';
import { DateRangePopover, UsageBarChart, UsageHeatmap } from './StatsWidgets';
import { useWorktreeChoice } from './WorktreePicker';
import { WorktreePopover } from './WorktreePopover';

const t = getT('home');
const tc = getT('composer');

/** Projects listed under the board */
const PROJ_MAX = 6;
/** git.status / stats.usage answers are reused this long (git also refreshes when a turn in that directory ends) */
const GIT_TTL = 10 * 60_000;
const FEED_SHOWN = 6;
const DIR_MENU_MAX = 10;

const menuUnder = (e: React.MouseEvent<HTMLElement>, items: (MenuItem | '-')[]) => {
  const r = e.currentTarget.getBoundingClientRect();
  openMenu({ clientX: r.left, clientY: r.bottom + 4 }, items);
};

/** True once the element has come near the viewport (stays true) */
function useInView(ref: React.RefObject<HTMLElement | null>) {
  const [v, setV] = useState(false);
  useEffect(() => {
    if (v || !ref.current) return;
    if (typeof IntersectionObserver === 'undefined') {
      setV(true);
      return;
    }
    const o = new IntersectionObserver((es) => {
      if (es.some((e) => e.isIntersecting)) {
        setV(true);
        o.disconnect();
      }
    }, { rootMargin: '200px' });
    o.observe(ref.current);
    return () => o.disconnect();
  }, [v, ref]);
  return v;
}

const isConnected = (h: HostEntry) => h.status.status === 'connected';
const aiTools = (h?: HostEntry): ToolKind[] =>
  h?.status.hello?.tools.filter((x) => x.available && x.kind !== 'shell' && x.kind !== 'files' && x.kind !== 'browser').map((x) => x.kind) ?? [];

/** Directories for the quick start menu: used recently from the new session page, then those of the host's sessions */
function dirList(hostId: string, sessions: Record<string, SessionInfo[]>) {
  const fromSessions = (sessions[hostId] ?? [])
    .filter((s) => isHostSession(s) && s.tool !== 'browser')
    .sort((a, b) => b.updatedAt - a.updatedAt)
    .map(sessionProjectDir);
  return [...new Set([...recentDirs(hostId), ...fromSessions])].slice(0, DIR_MENU_MAX);
}

/** A file added to the message, as on the new session page: images go with it, other files are uploaded into the
 *  session once it exists (files on this machine for a local session are referenced by path in the text instead) */
interface Pending {
  id: number;
  file: File;
  img?: Attached;
}
let pendingSeq = 0;
type Progress = { name: string; sent: number; total: number } | null;

/** Start a chat session with a first message; the board shows it, so the page stays where it is */
async function startSession(
  d: Pick<Draft, 'text' | 'hostId' | 'cwd' | 'tool' | 'perm'> & { worktree?: boolean; worktreeBranch?: string; worktreeBase?: string },
  items: Pending[] = [],
  setProgress: (p: Progress | ((p: Progress) => Progress)) => void = () => {},
): Promise<boolean> {
  const prefs = lsGet<Record<string, ToolPrefs>>(PREFS_KEY, {})[d.tool] ?? {};
  const images = items.filter((i) => i.img).map((i) => ({ mimeType: i.img!.mimeType, data: i.img!.data }));
  const uploads = items.filter((i) => !i.img);
  // With files to upload the message goes out with session.send once they are in the session's directory
  const later = uploads.length > 0;
  let info: SessionInfo | null = null;
  let message = d.text;
  try {
    info = await rpc<SessionInfo>(d.hostId, 'session.create', {
      tool: d.tool,
      cwd: d.cwd,
      mode: 'structured',
      prompt: later ? undefined : d.text,
      images: later || !images.length ? undefined : images,
      permissionMode: permModes(d.tool, 'structured').some((m) => m[0] === d.perm) ? d.perm : 'default',
      // The model and thinking level last chosen for this tool on the new session page
      model: prefModel(prefs) || undefined,
      effort: prefs.model ? prefs.effort || undefined : undefined,
      // Cursor parameters chosen there; the host drops the ones the model lacks
      modelConfig: d.tool === 'cursor' && prefModel(prefs) ? prefs.config : undefined,
      worktree: d.worktree ? true : undefined,
      worktreeBranch: d.worktree && d.worktreeBranch ? d.worktreeBranch : undefined,
      worktreeBase: d.worktree && d.worktreeBase ? d.worktreeBase : undefined,
      cols: 120,
      rows: 32,
    });
    const id = info.id;
    rememberDir(d.hostId, info.worktree?.repoRoot ?? info.cwd);
    lsSet('last-tool', d.tool);
    if (later) {
      const refs: string[] = [];
      for (const it of uploads) {
        setProgress({ name: it.file.name, sent: 0, total: it.file.size });
        const path = await uploadChunked(d.hostId, id, it.file, (sent) => setProgress((p) => p && { ...p, sent }));
        if (path) refs.push(refOf(path).trim());
      }
      setProgress(null);
      message = [d.text, ...refs].filter(Boolean).join(' ');
      await rpc(d.hostId, 'session.send', { sessionId: id, text: message, images, queue: true });
    }
    toast(t('sessionStarted'), 'info', { label: t('view'), run: () => navigate({ kind: 'session', hostId: d.hostId, sessionId: id }) });
    return true;
  } catch (e) {
    errorToast(e);
    setProgress(null);
    if (!info) return false;
    // The session exists but the first message didn't go out: open it with the message in its input box
    if (message) setComposerText(`${d.hostId}::${info.id}`, message);
    navigate({ kind: 'session', hostId: d.hostId, sessionId: info.id });
    return true;
  }
}

export function QuickStart({ hosts, sessions }: { hosts: HostEntry[]; sessions: Record<string, SessionInfo[]> }) {
  const [, lang] = useLang();
  const connected = hosts.filter(isConnected);
  const [hostPick, setHostPick] = useState(() => lsGet('ov-qs-host', ''));
  const host = connected.find((h) => h.config.id === hostPick) ?? connected[0];
  const hostId = host?.config.id ?? '';
  const tools = aiTools(host);
  const [toolPick, setToolPick] = useState<ToolKind>(() => lsGet<ToolKind>('last-tool', 'claude'));
  const tool: ToolKind | undefined = tools.includes(toolPick) ? toolPick : tools[0];
  const dirs = useMemo(() => dirList(hostId, sessions), [hostId, sessions]);
  const [cwdPick, setCwdPick] = useState<Record<string, string>>({});
  const cwd = cwdPick[hostId] ?? dirs[0] ?? '~';
  const [permPick, setPermPick] = useState<Record<string, string>>({});
  const perms = useMemo(() => (tool ? permModes(tool, 'structured') : []), [tool, lang]);
  const perm = useMemo(() => {
    const saved = tool ? lsGet<Record<string, ToolPrefs>>(PREFS_KEY, {})[tool]?.perm : undefined;
    return [tool && permPick[tool], saved].find((p) => p && perms.some((m) => m[0] === p)) || 'default';
  }, [tool, permPick, perms]);
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const [picking, setPicking] = useState(false);
  const [wtOpen, setWtOpen] = useState(false);
  const [items, setItems] = useState<Pending[]>([]);
  const [progress, setProgress] = useState<Progress>(null);
  const [drag, setDrag] = useState(false);
  const ta = useRef<HTMLTextAreaElement>(null);
  const fileInput = useRef<HTMLInputElement>(null);
  const imageInput = useRef<HTMLInputElement>(null);
  const wtChipRef = useRef<HTMLButtonElement>(null);
  const drafts = useDrafts();
  useBack(picking, () => setPicking(false));

  const ready = !!host && !!tool && !busy;
  const canAttach = !!host && !!tool;
  const wt = useWorktreeChoice({
    hostId,
    connected: !!host,
    cwd,
    enabled: !!host && !!tool,
    hostSessions: sessions[hostId] ?? [],
  });
  useEffect(() => {
    setWtOpen(false);
  }, [hostId, cwd, wt.canUseWorktree, busy]);

  const wtChipSnapshotRef = useRef<{ visible: boolean; active: boolean; label: string }>({
    visible: false,
    active: false,
    label: '',
  });
  if (!busy) {
    wtChipSnapshotRef.current = {
      visible: wt.canUseWorktree,
      active: wt.choice.kind !== 'main',
      label: wt.chipLabel,
    };
  }
  const wtChipView = wtChipSnapshotRef.current;
  // Same rules as the new session page (NewSession.tsx addFiles)
  const addFiles = async (fs: File[]) => {
    const local = host?.config.kind === 'local' ? await localPaths(fs.filter((f) => !IMAGE_TYPES.includes(f.type))) : null;
    const refs: string[] = [];
    for (const f of fs) {
      try {
        if (IMAGE_TYPES.includes(f.type)) {
          const img = await readImage(f);
          setItems((l) => [...l, { id: ++pendingSeq, file: f, img }]);
          continue;
        }
        // A local session can use the original file on this machine: put its path in the text, nothing to upload
        const at = local?.find((p) => basename(p) === f.name);
        if (at) {
          refs.push(refOf(at));
          continue;
        }
        if (f.size > FILE_MAX) throw new Error(tc('exceeds50mb', { name: f.name }));
        if (!f.size && !f.type) throw new Error(tc('isAFolderOrEmpty', { name: f.name }));
        setItems((l) => [...l, { id: ++pendingSeq, file: f }]);
      } catch (e) {
        errorToast(e);
      }
    }
    if (refs.length) setText((cur) => cur + (cur && !/\s$/.test(cur) ? ' ' : '') + refs.join(''));
  };
  const removeItem = (id: number) => setItems((l) => l.filter((x) => x.id !== id));
  const pickHost = (id: string) => {
    setHostPick(id);
    lsSet('ov-qs-host', id);
  };
  const go = async () => {
    const v = text.trim();
    if (!v || !ready || !tool) return;
    setBusy(true);
    try {
      const resolved = await wt.resolveForSubmit();
      const targetCwd =
        resolved.choice.kind === 'existing'
          ? resolved.choice.path
          : resolved.choice.kind === 'new' && resolved.isGitRepo
            ? resolved.mainDir
            : resolved.choice.kind === 'main' && resolved.isGitRepo && resolved.curLinkedWt
              ? resolved.mainDir
              : cwd;
      if (
        await startSession(
          {
            text: v,
            hostId,
            cwd: targetCwd,
            tool,
            perm,
            worktree: resolved.choice.kind === 'new',
            worktreeBranch: resolved.choice.kind === 'new' ? resolved.choice.branch : undefined,
            worktreeBase:
              resolved.choice.kind === 'new' && resolved.choice.base && resolved.choice.base !== 'HEAD'
                ? resolved.choice.base
                : undefined,
          },
          items,
          setProgress,
        )
      ) {
        setText('');
        setItems([]);
        wt.onSubmitted();
      }
    } finally {
      setBusy(false);
    }
  };
  const save = () => {
    const v = text.trim();
    if (!v || !host || !tool) {
      ta.current?.focus();
      return;
    }
    addDraft({ text: v, hostId, cwd, tool, perm });
    setText('');
    // Drafts live in localStorage: text only
    toast(items.length ? t('draftSavedTextOnly') : t('draftSaved'));
    setItems([]);
  };
  const edit = (d: Draft) => {
    // Whatever is in the box isn't thrown away: it becomes a draft in turn
    if (text.trim() && host && tool) addDraft({ text: text.trim(), hostId, cwd, tool, perm });
    removeDraft(d.id);
    setText(d.text);
    pickHost(d.hostId);
    setToolPick(d.tool);
    setCwdPick((c) => ({ ...c, [d.hostId]: d.cwd }));
    setPermPick((p) => ({ ...p, [d.tool]: d.perm }));
    ta.current?.focus();
  };
  const del = (d: Draft) => {
    removeDraft(d.id);
    toast(t('draftDeleted'), 'info', { label: t('undo'), run: () => addDraft(d) });
  };
  const startDraft = async (d: Draft) => {
    removeDraft(d.id);
    if (!(await startSession(d))) addDraft(d);
  };

  if (connected.length === 0 && drafts.length === 0) return null;
  return (
    <>
      {connected.length > 0 && (
        <div
          className={`ov-qs${drag ? ' drag' : ''}`}
          onDragOver={(e) => {
            if (canAttach && e.dataTransfer.types.includes('Files')) {
              e.preventDefault();
              setDrag(true);
            }
          }}
          onDragLeave={() => setDrag(false)}
          onDrop={(e) => {
            e.preventDefault();
            setDrag(false);
            if (canAttach) addFiles(Array.from(e.dataTransfer.files));
          }}
        >
          {progress && (
            <div className="upload-row" aria-live="polite">
              <span className="upload-chip" title={progress.name}>
                <span className="spinner mini" />
                <span className="truncate">{tc('uploading', { name: progress.name })}</span>
                {progress.total > 0 && <span className="upload-pct">{Math.floor((progress.sent / progress.total) * 100)}%</span>}
              </span>
            </div>
          )}
          {items.some((i) => !i.img) && (
            <div className="upload-row">
              {items
                .filter((i) => !i.img)
                .map((i) => (
                  <span key={i.id} className="upload-chip" title={i.file.name}>
                    <Icon name="file" size={12} />
                    <span className="truncate">{i.file.name}</span>
                    <button className="upload-x" title={tc('remove')} aria-label={tc('remove')} disabled={busy} onClick={() => removeItem(i.id)}>
                      <Icon name="x" size={12} />
                    </button>
                  </span>
                ))}
            </div>
          )}
          {items.some((i) => i.img) && (
            <div className="attach-row">
              {items
                .filter((i) => i.img)
                .map((i) => (
                  <div key={i.id} className="attach" title={tc('doubleClickToZoom', { name: i.img!.name })}>
                    <img src={i.img!.url} alt="" onDoubleClick={() => openImage(i.img!.url)} />
                    <button className="attach-x" title={tc('remove')} disabled={busy} onClick={() => removeItem(i.id)}>
                      <Icon name="x" size={12} />
                    </button>
                  </div>
                ))}
            </div>
          )}
          <textarea
            ref={ta}
            value={text}
            rows={2}
            placeholder={tool ? t('quickStartPlaceholder') : t('noAiToolOnThisHost')}
            onChange={(e) => setText(e.target.value)}
            onPaste={(e) => {
              const fs = Array.from(e.clipboardData.files);
              if (fs.length && canAttach) {
                e.preventDefault();
                addFiles(fs);
              }
            }}
            onKeyDown={(e) => {
              if (e.nativeEvent.isComposing || e.nativeEvent.keyCode === 229) return;
              if (e.key === 'Enter' && !e.shiftKey && !isMobile()) {
                e.preventDefault();
                go();
              }
            }}
          />
          <div className="ov-qs-row">
            <button
              type="button"
              className="ov-pick ov-pick-add"
              title={tc('attachImagesOrFilesOr')}
              aria-label={tc('attachImagesOrFilesOr')}
              disabled={!canAttach || busy}
              onClick={(e) => {
                if (!isMobile()) return fileInput.current?.click();
                const r = e.currentTarget.getBoundingClientRect();
                openMenu({ clientX: r.left, clientY: r.bottom + 4 }, [
                  { label: tc('photoLibrary'), icon: 'image', run: () => imageInput.current?.click() },
                  { label: tc('file'), icon: 'file', run: () => fileInput.current?.click() },
                ]);
              }}
            >
              <Icon name="plus" size={14} />
            </button>
            <input
              ref={fileInput}
              type="file"
              multiple
              hidden
              onChange={(e) => {
                if (e.target.files) addFiles(Array.from(e.target.files));
                e.target.value = '';
              }}
            />
            <input
              ref={imageInput}
              type="file"
              accept="image/*"
              multiple
              hidden
              onChange={(e) => {
                if (e.target.files) addFiles(Array.from(e.target.files));
                e.target.value = '';
              }}
            />
            <button
              className="ov-pick"
              disabled={!tools.length}
              onClick={(e) => menuUnder(e, tools.map((k) => ({ label: TOOL_LABEL[k], tool: k, active: k === tool, run: () => setToolPick(k) })))}
            >
              {tool && <ToolBadge tool={tool} size={14} />}
              {tool ? TOOL_LABEL[tool] : t('noAiTool')}
              <Icon name="down" size={11} />
            </button>
            {connected.length > 1 && (
              <button
                className="ov-pick"
                onClick={(e) =>
                  menuUnder(
                    e,
                    connected.map((h) => ({ label: h.config.name, active: h.config.id === hostId, run: () => pickHost(h.config.id) })),
                  )
                }
              >
                {host?.config.name}
                <Icon name="down" size={11} />
              </button>
            )}
            <button
              className="ov-pick ov-pick-dir"
              title={cwd}
              onClick={(e) =>
                menuUnder(e, [
                  ...dirs.map((d) => ({
                    label: shortPath(d, host?.status.hello?.home),
                    active: d === cwd,
                    run: () => setCwdPick((c) => ({ ...c, [hostId]: d })),
                  })),
                  ...(dirs.length ? (['-'] as const) : []),
                  { label: t('chooseDirectory'), icon: 'folder', run: () => setPicking(true) },
                ])
              }
            >
              <span className="truncate">{shortPath(cwd, host?.status.hello?.home)}</span>
              <Icon name="down" size={11} />
            </button>
            {wtChipView.visible && (
              <>
                <button
                  ref={wtChipRef}
                  type="button"
                  disabled={busy}
                  className={`ov-pick ov-wt-pick ${wtChipView.active ? 'active' : ''}`}
                  title={getT('newSession')('worktreeChipTip')}
                  aria-expanded={!busy && wtOpen}
                  aria-haspopup="dialog"
                  onClick={() => setWtOpen((v) => !v)}
                >
                  <Icon name="git-branch" size={12} />
                  <span className="truncate">{wtChipView.label}</span>
                  <Icon name="down" size={11} />
                </button>
                {!busy && wtOpen && wtChipRef.current && (
                  <WorktreePopover
                    anchor={wtChipRef.current}
                    home={host?.status.hello?.home}
                    currentBranch={wt.currentBranch}
                    defaultBranch={wt.defaultBranch}
                    detachedHead={wt.detachedHead}
                    detachedSha={wt.detachedSha}
                    hasCommits={wt.hasCommits}
                    busyInMain={wt.busyInMain}
                    choice={wt.choice}
                    branches={wt.branches}
                    branchesLoading={wt.branchesLoading}
                    existingWorktrees={wt.existingWorktrees}
                    detailsLoading={wt.detailsLoading}
                    hostSessions={sessions[hostId] ?? []}
                    onOpenTab={wt.ensureExpandedData}
                    onSelect={wt.selectChoice}
                    onClose={() => setWtOpen(false)}
                  />
                )}
              </>
            )}
            {tool && perms.length > 0 && (
              <button
                className={`ov-pick perm-${perm}`}
                onClick={(e) =>
                  menuUnder(
                    e,
                    perms.map(([id, label]) => ({ label, active: id === perm, run: () => setPermPick((p) => ({ ...p, [tool]: id })) })),
                  )
                }
              >
                <Icon name="shield" size={12} />
                {permLabel(perm)}
                <Icon name="down" size={11} />
              </button>
            )}
            <span className="grow" />
            <button className="btn small" disabled={!text.trim() || !tool} onClick={save}>
              {t('saveDraft')}
            </button>
            <button className="btn small primary" disabled={!text.trim() || !ready} onClick={go}>
              {busy ? <span className="spinner" /> : t('start')}
            </button>
          </div>
        </div>
      )}
      {drafts.length > 0 && (
        <div className="ov-drafts">
          <div className="ov-drafts-h">
            {t('drafts')}
            <span className="ov-n">{drafts.length}</span>
            <span className="muted small">{t('draftsStayOnThisDevice')}</span>
          </div>
          <div className="ov-drafts-row">
            {drafts.map((d) => {
              const h = hosts.find((x) => x.config.id === d.hostId);
              const up = !!h && isConnected(h);
              const can = up && aiTools(h).includes(d.tool);
              return (
                <div key={d.id} className="ov-draft">
                  <div className="ov-draft-t" title={d.text}>
                    {d.text}
                  </div>
                  <div className="ov-draft-m">
                    <ToolBadge tool={d.tool} size={14} />
                    <span className="truncate">
                      {h ? `${h.config.name} · ` : ''}
                      {shortPath(d.cwd, h?.status.hello?.home)}
                    </span>
                  </div>
                  {!can && <div className="ov-draft-note">{!h ? t('hostRemoved') : !up ? t('hostNotConnected') : t('toolNotAvailable')}</div>}
                  <div className="ov-draft-a">
                    <button className="ov-link" onClick={() => del(d)}>
                      {t('delete')}
                    </button>
                    <span className="grow" />
                    <button className="btn small" onClick={() => edit(d)}>
                      {t('edit')}
                    </button>
                    <button className="btn small primary" disabled={!can} onClick={() => startDraft(d)}>
                      {t('start')}
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      )}
      {picking &&
        host &&
        createPortal(
          <div className="modal-bg" onClick={() => setPicking(false)}>
            <div className="modal" onClick={(e) => e.stopPropagation()}>
              <div className="modal-head">
                <h3>{t('workingDirectory')}</h3>
                <button className="icon-btn" onClick={() => setPicking(false)} aria-label={t('close')}>
                  <Icon name="x" />
                </button>
              </div>
              <DirPicker
                hostId={hostId}
                start={cwd}
                onPick={(p) => {
                  setCwdPick((c) => ({ ...c, [hostId]: p }));
                  setPicking(false);
                }}
                onClose={() => setPicking(false)}
              />
            </div>
          </div>,
          document.body,
        )}
    </>
  );
}

// ---------- Projects ----------

interface Project {
  key: string;
  hostId: string;
  hostName: string;
  home?: string;
  cwd: string;
  tools: ToolKind[];
  last: number;
  /** Latest turn end in the directory: git status is refetched when it changes */
  lastEnd: number;
  /** Most recently updated session there (opens "Changes") */
  latest: Item;
  /** Most recently updated session directly in `cwd` (non-worktree), if any */
  direct?: Item;
}

const gitCache = new Map<string, { at: number; lastEnd: number; v: GitStatus | null }>();
const gitInflight = new Set<string>();

export function ProjectPanel({
  items,
  filter,
  setFilter,
  multi,
}: {
  items: Item[];
  filter: string | null;
  setFilter: (k: string | null) => void;
  multi: boolean;
}) {
  const hosts = useStore((s) => s.hosts);
  const projects = useMemo(() => {
    const by = new Map<string, Project>();
    for (const x of items) {
      if (x.s.tool === 'browser') continue;
      const dir = sessionProjectDir(x.s);
      const key = projKey(x.hostId, dir);
      let p = by.get(key);
      if (!p) {
        p = { key, hostId: x.hostId, hostName: x.hostName, home: x.home, cwd: dir, tools: [], last: 0, lastEnd: 0, latest: x };
        by.set(key, p);
      }
      if (!p.tools.includes(x.s.tool)) p.tools.push(x.s.tool);
      if (x.s.updatedAt > p.last) {
        p.last = x.s.updatedAt;
        p.latest = x;
      }
      if (x.s.cwd === dir && (!p.direct || x.s.updatedAt > p.direct.s.updatedAt)) {
        p.direct = x;
      }
      p.lastEnd = Math.max(p.lastEnd, x.s.turn?.endedAt ?? 0);
    }
    return [...by.values()].sort((a, b) => b.last - a.last).slice(0, PROJ_MAX);
  }, [items]);
  const ref = useRef<HTMLElement>(null);
  const inView = useInView(ref);
  const visible = usePageVisible();
  const [, setTick] = useState(0);
  const [force, setForce] = useState(0);
  const up = (hostId: string) => hosts.some((h) => h.config.id === hostId && isConnected(h));

  useEffect(() => {
    if (!inView || !visible) return;
    for (const p of projects) {
      const c = gitCache.get(p.key);
      const stale = !c || c.lastEnd !== p.lastEnd || Date.now() - c.at > GIT_TTL || (force && c.at < force);
      if (!stale || gitInflight.has(p.key) || !up(p.hostId)) continue;
      gitInflight.add(p.key);
      const done = (v: GitStatus | null) => {
        gitCache.set(p.key, { at: Date.now(), lastEnd: p.lastEnd, v });
        gitInflight.delete(p.key);
        setTick((n) => n + 1);
      };
      // Older daemons don't know git.status: show nothing for a while instead of asking again
      rpc<GitStatus | null>(p.hostId, 'git.status', { cwd: p.cwd }).then(done, () => done(null));
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [projects, inView, visible, force, hosts]);

  return (
    <section className="ov-panel" ref={ref}>
      <div className="ov-panel-h">
        {t('projects')}
        <span className="muted">{t('clickToFilter')}</span>
        <button className="ov-panel-lnk" onClick={() => setForce(Date.now())} title={t('refresh')}>
          <Icon name="refresh" size={13} />
        </button>
      </div>
      {projects.map((p) => {
        const g = gitCache.get(p.key);
        const sel = filter === p.key;
        return (
          <div
            key={p.key}
            className={`ov-proj${sel ? ' sel' : ''}`}
            role="button"
            tabIndex={0}
            onClick={() => setFilter(sel ? null : p.key)}
            onKeyDown={(e) => e.key === 'Enter' && e.target === e.currentTarget && setFilter(sel ? null : p.key)}
            title={p.cwd}
          >
            <div className="ov-proj-name">
              <span className="truncate">{basename(p.cwd) || p.cwd}</span>
              {multi && <span className="muted small">{p.hostName}</span>}
            </div>
            <div className="ov-proj-sub">
              {!g ? (
                <span className="ov-clean">{up(p.hostId) ? '…' : shortPath(p.cwd, p.home)}</span>
              ) : g.v ? (
                <>
                  <span className="ov-br">
                    {g.v.branch}
                    {g.v.ahead > 0 && ` ↑${g.v.ahead}`}
                    {g.v.behind > 0 && ` ↓${g.v.behind}`}
                  </span>
                  {g.v.changed > 0 ? <span>{t('uncommitted', { count: g.v.changed })}</span> : <span className="ov-clean">{t('noUncommitted')}</span>}
                </>
              ) : (
                <span className="ov-clean">{t('notAGitRepo')}</span>
              )}
            </div>
            <div className="ov-proj-tools">
              {p.tools.slice(0, 4).map((k) => (
                <ToolBadge key={k} tool={k} size={16} />
              ))}
            </div>
            <div className="ov-proj-acts" onClick={(e) => e.stopPropagation()}>
              {!!g?.v?.changed && (
                <button className="btn small" onClick={() => showChanges(p.hostId, (p.direct ?? p.latest).s.id, p.cwd)}>
                  {t('changes')}
                </button>
              )}
              {up(p.hostId) && (
                <button className="btn small" onClick={() => openNewSession({ hostId: p.hostId, cwd: p.cwd })}>
                  {t('newSession2')}
                </button>
              )}
            </div>
          </div>
        );
      })}
    </section>
  );
}

// ---------- Activity ----------

function feedText(f: FeedItem) {
  switch (f.kind) {
    case 'permission':
      return t('feedPermission', { v: f.text ?? '' });
    case 'question':
      return t('feedQuestion');
    case 'rejected':
      return t('rejected', { v: f.text ?? '' });
    case 'error':
      return t('feedError');
    case 'limit':
      return f.resumeAt ? t('feedLimitAt', { v: clock(f.resumeAt) }) : t('feedLimit');
    default:
      return f.files ? t('feedDoneFiles', { count: f.files }) : t('feedDone');
  }
}

const FEED_ICON: Record<FeedItem['kind'], [string, string]> = {
  permission: ['warn', 'shield'],
  question: ['warn', 'chat'],
  done: ['ok', 'check'],
  rejected: ['err', 'x'],
  error: ['err', 'x'],
  limit: ['info', 'clock'],
};

// `now` only re-renders the "x ago" texts
export function FeedPanel({ items }: { items: Item[]; now: number }) {
  const feed = useFeed();
  const byKey = useMemo(() => new Map(items.map((x) => [`${x.hostId}::${x.s.id}`, x])), [items]);
  const list = feed.filter((f) => byKey.has(`${f.hostId}::${f.sessionId}`)).slice(0, FEED_SHOWN);
  return (
    <section className="ov-panel">
      <div className="ov-panel-h">
        {t('activity')}
        <span className="muted">{t('sinceAppOpened')}</span>
      </div>
      {list.length === 0 ? (
        <div className="ov-feed-empty muted small">{t('feedEmpty')}</div>
      ) : (
        <ul className="ov-feed">
          {list.map((f) => {
            const x = byKey.get(`${f.hostId}::${f.sessionId}`)!;
            const [cls, icon] = FEED_ICON[f.kind];
            const title = x.parent ? sideChatTitle(x.s) : x.s.title || t('newSession');
            const parentTitle = x.parent ? x.parent.title || t('newSession') : undefined;
            return (
              <li
                key={f.id}
                role="button"
                tabIndex={0}
                title={parentTitle ? `← ${parentTitle}` : undefined}
                onClick={() => navigate({ kind: 'session', hostId: f.hostId, sessionId: f.sessionId })}
                onKeyDown={(e) => e.key === 'Enter' && navigate({ kind: 'session', hostId: f.hostId, sessionId: f.sessionId })}
              >
                <span className={`ov-ic ${cls}`}>
                  <Icon name={icon} size={11} />
                </span>
                <span className="min0">
                  {x.parent && (
                    <span className={`ov-feed-tag${x.s.review ? ' is-review' : ''}`}>
                      {x.s.review ? t('reviewTagShort') : t('sideChatBadge')}
                    </span>
                  )}
                  <b className="ov-feed-title">{title}</b> <span className="ov-feed-s">{feedText(f)}</span>
                </span>
                <span className="ov-feed-w">{timeAgo(f.at)}</span>
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}

// ---------- Usage stats (custom range, bar chart / heatmap) ----------

const OV_RANGE_KEY = 'ov-stats-range';
const OV_VIEW_KEY = 'ov-stats-view';
const tw = getT('statsWidgets');

function loadOvRange(): StatsRange {
  const saved = lsGet<StatsRange | null>(OV_RANGE_KEY, null);
  if (saved && ['7d', '30d', 'all', 'custom'].includes(saved.preset)) return saved;
  return { preset: '7d' };
}

export function WeekPanel({ hosts }: { hosts: HostEntry[] }) {
  const [, lang] = useLang();
  const ref = useRef<HTMLElement>(null);
  const inView = useInView(ref);
  const [range, setRange] = useState<StatsRange>(loadOvRange);
  const [view, setView] = useState<'bars' | 'heatmap'>(() => (lsGet<string>(OV_VIEW_KEY, 'bars') === 'heatmap' ? 'heatmap' : 'bars'));
  const [force, setForce] = useState(0);
  const [heatForce, setHeatForce] = useState(0);
  const [pickerAnchor, setPickerAnchor] = useState<DOMRect | null>(null);
  const customBtnRef = useRef<HTMLButtonElement>(null);

  const { merged, loading, errorCount } = useMultiHostStats({
    hosts,
    range,
    projectKey: null,
    enabled: inView,
    force,
  });

  const heatStats = useMultiHostStats({
    hosts,
    range: HEATMAP_RANGE,
    projectKey: null,
    enabled: inView && view === 'heatmap' && range.preset !== 'all',
    force: Math.max(force, heatForce),
  });

  const setPreset = (preset: StatsRangePreset) => {
    if (preset === 'custom') {
      setPickerAnchor(customBtnRef.current?.getBoundingClientRect() ?? null);
      return;
    }
    const next: StatsRange = { preset };
    setRange(next);
    lsSet(OV_RANGE_KEY, next);
  };

  const applyCustom = (from: string, to: string) => {
    const next: StatsRange = { preset: 'custom', from, to };
    setRange(next);
    lsSet(OV_RANGE_KEY, next);
  };

  const pickView = (v: 'bars' | 'heatmap') => {
    setView(v);
    lsSet(OV_VIEW_KEY, v);
  };

  // Cost only when every record has one: a mix (API-priced and subscription tools) would leave most bars empty
  const useCost =
    !!merged &&
    merged.daily.some((r) => r.usage.costUsd > 0) &&
    merged.daily.every((r) => r.usage.costUsd > 0 || !tokensOf(r.usage));
  const useCreditsOnly = !!merged && !useCost && merged.totalTokens === 0 && merged.totalCredits > 0;
  const metric: 'tokens' | 'credits' | 'cost' = useCost ? 'cost' : useCreditsOnly ? 'credits' : 'tokens';

  const chart = useMemo(
    () => (merged ? buildChartBuckets(merged, range, metric) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [merged, range, metric, lang],
  );
  const heatSource = range.preset === 'all' ? (merged ?? heatStats.merged) : heatStats.merged;
  const heatLoading = range.preset === 'all' ? loading : heatStats.loading;
  const heatFailed =
    !heatSource && !heatLoading && (range.preset === 'all' ? errorCount > 0 : heatStats.errorCount > 0);
  const heatUseCost =
    !!heatSource &&
    heatSource.daily.some((r) => r.usage.costUsd > 0) &&
    heatSource.daily.every((r) => r.usage.costUsd > 0 || !tokensOf(r.usage));
  const heatGrid = useMemo(
    () => (view === 'heatmap' && (heatSource || heatLoading) ? buildHeatmapGrid(heatSource, HEATMAP_DAYS) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [view, heatSource, heatLoading, lang],
  );

  const bounds = resolveRangeBounds(range);
  const customShort = formatRangeShort(range);
  const todayStr = dayKey(new Date());
  const todayInRange = bounds.all || (bounds.from !== null && todayStr >= bounds.from && todayStr <= bounds.to);
  const todaySum = Object.values(merged?.byDayTool[todayStr] ?? {}).reduce(
    (a, u) => a + (useCost ? u.costUsd : useCreditsOnly ? u.credits : tokensOf(u)),
    0,
  );
  const totalVal = merged ? (useCost ? merged.totalCostUsd : useCreditsOnly ? merged.totalCredits : merged.totalTokens) : 0;
  const fmt = (v: number) =>
    useCost ? `$${v.toFixed(2)}` : useCreditsOnly ? tw('creditsVal', { v: v.toFixed(2) }) : fmtTokens(v);
  const fmtTotal = (v: number) =>
    useCost ? `$${v.toFixed(2)}` : useCreditsOnly ? tw('creditsVal', { v: v.toFixed(2) }) : `${fmtTokens(v)} tokens`;

  return (
    <section className="ov-panel" ref={ref}>
      <div className="ov-panel-h ov-stats-h">
        <span>{t('usageStats')}</span>
        <div className="ov-week-ctrl">
          <div className="ov-week-seg">
            <button type="button" className={range.preset === '7d' ? 'on' : ''} onClick={() => setPreset('7d')}>
              {tw('preset7d')}
            </button>
            <button type="button" className={range.preset === '30d' ? 'on' : ''} onClick={() => setPreset('30d')}>
              {tw('preset30d')}
            </button>
            <button type="button" className={range.preset === 'all' ? 'on' : ''} onClick={() => setPreset('all')}>
              {tw('presetAll')}
            </button>
            <button
              ref={customBtnRef}
              type="button"
              className={range.preset === 'custom' ? 'on' : ''}
              onClick={() => setPreset('custom')}
            >
              {tw('presetCustom')}
            </button>
          </div>
          <div className="ov-week-seg ov-week-views">
            <button
              type="button"
              className={view === 'bars' ? 'on' : ''}
              title={t('viewBars')}
              aria-label={t('viewBars')}
              onClick={() => pickView('bars')}
            >
              <Icon name="chart" size={12} />
            </button>
            <button
              type="button"
              className={view === 'heatmap' ? 'on' : ''}
              title={t('viewHeatmap')}
              aria-label={t('viewHeatmap')}
              onClick={() => pickView('heatmap')}
            >
              <Icon name="heatmap" size={12} />
            </button>
          </div>
          <button className="ov-panel-lnk" onClick={() => setForce(Date.now())} title={t('refresh')}>
            <Icon name="refresh" size={13} />
          </button>
          {hosts[0] && (
            <button className="ov-panel-lnk" onClick={() => navigate({ kind: 'stats', hostId: hosts[0].config.id })}>
              {t('stats')}
            </button>
          )}
        </div>
      </div>
      <div className="ov-week">
        {range.preset === 'custom' && customShort && (
          <button
            type="button"
            className="ov-range-chip"
            onClick={(e) => setPickerAnchor(e.currentTarget.getBoundingClientRect())}
          >
            <Icon name="calendar" size={12} />
            <span>{customShort}</span>
          </button>
        )}
        {!merged && !(view === 'heatmap' && (heatSource || heatLoading || heatFailed)) ? (
          <div className="muted small">{loading ? t('loading') : t('noUsage')}</div>
        ) : (
          <>
            <div className="ov-week-top">
              <span className="ov-big">{merged ? fmtTotal(totalVal) : '—'}</span>
              {merged && (
                <div className="ov-week-meta muted small">
                  {useCost && merged.totalTokens > 0 && <span>{`${fmtTokens(merged.totalTokens)} tokens`}</span>}
                  <span>{t('activeDaysShort', { n: merged.activeDays })}</span>
                  {merged.cacheHitRate != null && (
                    <span>{t('cacheHitShort', { v: (merged.cacheHitRate * 100).toFixed(1) })}</span>
                  )}
                  {todayInRange && <span>{t('today', { v: fmt(todaySum) })}</span>}
                </div>
              )}
            </div>
            {view === 'bars' ? (
              !merged || merged.tools.length === 0 ? (
                <div className="muted small">{loading && !merged ? t('loading') : t('noUsage')}</div>
              ) : chart ? (
                <UsageBarChart buckets={chart.buckets} max={chart.max} tools={merged.tools} metric={metric} compact />
              ) : null
            ) : heatFailed ? (
              <div className="hm-err muted small">
                <span>{tw('heatmapLoadFailed')}</span>
                <button type="button" className="link-btn small" onClick={() => setHeatForce(Date.now())}>
                  {tw('retry')}
                </button>
              </div>
            ) : heatLoading && !heatSource ? (
              heatGrid && <UsageHeatmap grid={heatGrid} compact useCost={heatUseCost} />
            ) : heatSource && heatSource.tools.length > 0 && heatGrid ? (
              <UsageHeatmap grid={heatGrid} compact useCost={heatUseCost} />
            ) : (
              <div className="muted small">{t('noUsage')}</div>
            )}
          </>
        )}
      </div>
      <DateRangePopover
        open={!!pickerAnchor}
        anchor={pickerAnchor}
        from={bounds.from ?? range.from ?? bounds.to}
        to={bounds.to}
        onApply={applyCustom}
        onClose={() => setPickerAnchor(null)}
      />
    </section>
  );
}

// ---------- Quota dialog ----------

export function QuotaDialog({ hosts, onClose }: { hosts: HostEntry[]; onClose: () => void }) {
  const [pick, setPick] = useState(hosts[0]?.config.id ?? '');
  const host = hosts.find((h) => h.config.id === pick) ?? hosts[0];
  useBack(true, onClose);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !e.defaultPrevented) {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);
  const hasTools = quotaToolsFor(host?.status.hello?.tools).length > 0;
  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal ov-quota" onClick={(e) => e.stopPropagation()}>
        <div className="modal-head">
          <h3>{t('toolQuota')}</h3>
          <button className="icon-btn" onClick={onClose} aria-label={t('close')}>
            <Icon name="x" />
          </button>
        </div>
        {hosts.length > 1 && (
          <div className="ov-seg">
            {hosts.map((h) => (
              <button key={h.config.id} className={h.config.id === host?.config.id ? 'on' : ''} onClick={() => setPick(h.config.id)}>
                {h.config.name}
              </button>
            ))}
          </div>
        )}
        <div className="ov-quota-body">
          {host && hasTools ? <QuotaCard key={host.config.id} hostId={host.config.id} /> : <div className="muted small">{t('noQuotaTools')}</div>}
        </div>
      </div>
    </div>
  );
}
