import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { getT } from '../../i18n';
import { errorToast, invalidateSnippets, redetectTools, toast } from '../../store';
import { rpc } from '../../transport';
import type { DaemonSettings } from '../../types';
import { DEFAULT_STATUS_LINE, invalidateStatusLine } from '../StatusLine';
import { reconcileDraft, sameJson } from './reconcileDraft';

const t = getT('settingsView');

export interface HostSettingsCtxValue {
  hostId: string;
  connected: boolean;
  loading: boolean;
  /** Committed settings on the daemon */
  saved: DaemonSettings | null;
  /** Working draft (committed + unsaved form edits) */
  draft: DaemonSettings | null;
  /** True when draft differs from saved (e.g. unsaved text inputs) */
  dirty: boolean;
  /** True while persisting either immediate or manual save */
  saving: boolean;
  /** Timestamp (ms) of last successful auto-save, for subtle feedback pill */
  lastAutoSavedAt: number;
  /** Update draft without saving yet (for text inputs / multi-field edits) */
  setDraft: (updater: (cur: DaemonSettings) => DaemonSettings) => void;
  /** Save discrete changes (toggles, selects, segments, MCP list) immediately */
  saveImmediate: (
    updater: (cur: DaemonSettings) => DaemonSettings,
    opts?: { redetect?: boolean; rethrow?: boolean },
  ) => Promise<boolean>;
  /** Commit pending draft edits to daemon */
  commitDraft: () => Promise<boolean>;
  /** Discard unsaved draft edits */
  discardDraft: () => void;
}

const HostSettingsContext = createContext<HostSettingsCtxValue | null>(null);

function normalizeSettings(v: DaemonSettings): DaemonSettings {
  const mergedOverrides = { ...(v.tools ?? {}), ...(v.agents ?? {}) };
  return {
    ...v,
    tools: mergedOverrides,
    agents: { ...mergedOverrides },
    statusLine: { ...DEFAULT_STATUS_LINE, ...(v.statusLine ?? {}) },
    snippets: v.snippets ?? [],
  };
}

function cleanForSend(s: DaemonSettings): DaemonSettings {
  const filterOverrides = (m?: Record<string, { command: string; extraArgs: string[] }>) =>
    Object.fromEntries(
      Object.entries(m ?? {}).filter(([, v]) => v.command.trim() || v.extraArgs.length),
    );
  const tools = filterOverrides(s.tools);
  const agents = s.agents !== undefined ? filterOverrides(s.agents) : { ...tools };
  const snippets = (s.snippets ?? [])
    .filter((x) => x.name.trim() && x.text.trim())
    .map((x) => ({ name: x.name.trim(), text: x.text }));
  return { ...s, tools, agents, snippets };
}

export function useHostSettingsState(hostId: string, connected: boolean): HostSettingsCtxValue {
  const [loading, setLoading] = useState(false);
  const [saved, setSaved] = useState<DaemonSettings | null>(null);
  const [draft, setDraftState] = useState<DaemonSettings | null>(null);
  const [saving, setSaving] = useState(false);
  const [lastAutoSavedAt, setLastAutoSavedAt] = useState(0);
  const savedRef = useRef<DaemonSettings | null>(null);
  const draftRef = useRef<DaemonSettings | null>(null);
  const epochRef = useRef(0);
  const writeQueueRef = useRef<Promise<unknown>>(Promise.resolve());
  const savingCountRef = useRef(0);
  savedRef.current = saved;
  draftRef.current = draft;

  useEffect(() => {
    const myEpoch = ++epochRef.current;
    writeQueueRef.current = Promise.resolve();
    savingCountRef.current = 0;
    savedRef.current = null;
    draftRef.current = null;
    setSaving(false);
    setSaved(null);
    setDraftState(null);
    setLastAutoSavedAt(0);
    if (!hostId || !connected) {
      setLoading(false);
      return;
    }
    setLoading(true);
    rpc<DaemonSettings>(hostId, 'settings.get')
      .then((v) => {
        if (epochRef.current !== myEpoch) return;
        const norm = normalizeSettings(v);
        savedRef.current = norm;
        draftRef.current = norm;
        setSaved(norm);
        setDraftState(norm);
      })
      .catch((e) => {
        if (epochRef.current === myEpoch) errorToast(e);
      })
      .finally(() => {
        if (epochRef.current === myEpoch) setLoading(false);
      });
    return () => {
      epochRef.current += 1;
    };
  }, [hostId, connected]);

  const dirty = useMemo(() => {
    if (!saved || !draft) return false;
    return JSON.stringify(saved) !== JSON.stringify(draft);
  }, [saved, draft]);

  const setDraft = useCallback((updater: (cur: DaemonSettings) => DaemonSettings) => {
    if (draftRef.current) draftRef.current = updater(draftRef.current);
    setDraftState((cur) => (cur ? updater(cur) : cur));
  }, []);

  const enqueueWrite = useCallback(
    (
      task: (
        myEpoch: number,
        myHost: string,
      ) => Promise<boolean>,
    ): Promise<boolean> => {
      if (!hostId || !connected) return Promise.resolve(false);
      const myEpoch = epochRef.current;
      const myHost = hostId;
      savingCountRef.current += 1;
      setSaving(true);
      const run = writeQueueRef.current.then(async () => {
        if (epochRef.current !== myEpoch) return false;
        try {
          return await task(myEpoch, myHost);
        } finally {
          if (epochRef.current === myEpoch) {
            savingCountRef.current = Math.max(0, savingCountRef.current - 1);
            setSaving(savingCountRef.current > 0);
          }
        }
      });
      writeQueueRef.current = run.catch(() => false);
      return run;
    },
    [hostId, connected],
  );

  const persistTask = useCallback(
    async (
      myEpoch: number,
      myHost: string,
      next: DaemonSettings,
      prev: DaemonSettings,
      mode: 'auto' | 'manual',
      forceRedetect?: boolean,
      rethrow?: boolean,
    ): Promise<boolean> => {
      if (epochRef.current !== myEpoch) return false;
      try {
        const payload = cleanForSend(next);
        const cleanPrev = cleanForSend(prev);
        const toolsChanged =
          forceRedetect ||
          !sameJson(cleanPrev.tools, payload.tools) ||
          !sameJson(cleanPrev.agents, payload.agents);
        const snippetsChanged = !sameJson(prev.snippets, payload.snippets);
        const statusChanged = !sameJson(prev.statusLine, payload.statusLine);
        const res = await rpc<DaemonSettings>(myHost, 'settings.set', { ...payload });
        if (epochRef.current !== myEpoch) return false;
        // Replace both maps explicitly so cleared overrides (omitted empty `agents`) never resurrect from `payload`
        const resTools = res.tools ?? {};
        const resAgents = res.agents ?? resTools;
        const norm = normalizeSettings({ ...payload, ...res, tools: resTools, agents: resAgents });
        savedRef.current = norm;
        setSaved(norm);
        setDraftState((cur) => {
          const merged = reconcileDraft(cur, prev, next, norm);
          draftRef.current = merged;
          return merged;
        });
        if (snippetsChanged) invalidateSnippets(myHost);
        if (statusChanged) invalidateStatusLine(myHost);
        if (toolsChanged) {
          await redetectTools(myHost).catch((e) => {
            if (epochRef.current === myEpoch) errorToast(e);
          });
        }
        if (epochRef.current !== myEpoch) return false;
        if (mode === 'auto') setLastAutoSavedAt(Date.now());
        else toast(t('saved'));
        return true;
      } catch (e) {
        if (epochRef.current === myEpoch) {
          if (!rethrow) errorToast(e);
          setDraftState((cur) => {
            const reverted = reconcileDraft(cur, prev, next, prev);
            draftRef.current = reverted;
            return reverted;
          });
        }
        if (rethrow) throw e;
        return false;
      }
    },
    [],
  );

  const saveImmediate = useCallback(
    async (
      updater: (cur: DaemonSettings) => DaemonSettings,
      opts?: { redetect?: boolean; rethrow?: boolean },
    ): Promise<boolean> => {
      if (!savedRef.current) return false;
      if (draftRef.current) draftRef.current = updater(draftRef.current);
      setDraftState((cur) => (cur ? updater(cur) : cur));
      return enqueueWrite(async (myEpoch, myHost) => {
        const base = savedRef.current;
        if (!base || epochRef.current !== myEpoch) return false;
        const nextSaved = updater(base);
        if (sameJson(nextSaved, base) && !opts?.redetect) return true;
        return persistTask(myEpoch, myHost, nextSaved, base, 'auto', opts?.redetect, opts?.rethrow);
      });
    },
    [enqueueWrite, persistTask],
  );

  const commitDraft = useCallback(async () => {
    if (!draftRef.current || !savedRef.current) return false;
    return enqueueWrite(async (myEpoch, myHost) => {
      const snap = draftRef.current;
      const base = savedRef.current;
      if (!snap || !base || epochRef.current !== myEpoch) return false;
      return persistTask(myEpoch, myHost, snap, base, 'manual');
    });
  }, [enqueueWrite, persistTask]);

  const discardDraft = useCallback(() => {
    if (savedRef.current) {
      draftRef.current = savedRef.current;
      setDraftState(savedRef.current);
    }
  }, []);

  return useMemo(
    () => ({
      hostId,
      connected,
      loading,
      saved,
      draft,
      dirty,
      saving,
      lastAutoSavedAt,
      setDraft,
      saveImmediate,
      commitDraft,
      discardDraft,
    }),
    [hostId, connected, loading, saved, draft, dirty, saving, lastAutoSavedAt, setDraft, saveImmediate, commitDraft, discardDraft],
  );
}

export const HostSettingsProvider = HostSettingsContext.Provider;

export function useHostSettings(): HostSettingsCtxValue {
  const ctx = useContext(HostSettingsContext);
  if (!ctx) throw new Error('useHostSettings must be used inside HostSettingsProvider');
  return ctx;
}
