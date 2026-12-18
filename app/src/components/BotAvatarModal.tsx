// Streamlined Bot creation dialog (Bot name + built-in avatar picker) and
// Bot avatar change dialog, hosted globally alongside ConnectAppModalHost.

import { useEffect, useMemo, useRef, useState } from 'react';
import { getAgentMru, queryAgentCatalog, recordAgentUse, resolveHostAgentCatalog } from '../agentCatalog';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, getState, notifyModelsUpdated, onModelsUpdated, toast, useStore } from '../store';
import { rpc } from '../transport';
import { isMobile, lsGet, lsSet } from '../util';
import {
  OPEN_CREATE_BOT_EVENT,
  OPEN_EDIT_BOT_AVATAR_EVENT,
  botsState,
  normSrc,
  refreshBots,
  updateBotAvatar,
  useBots,
} from '../bots';
import {
  BOT_AVATARS,
  pickNextDefaultBotAvatar,
  resolveBotAvatar,
  resolveBotAvatarId,
  type BotAvatarId,
} from '../botAvatars';
import { resolveAgentDisplay, type AgentId, type ModelOption } from '../types';
import { AgentPicker } from './AgentPicker';
import { Icon } from './Icon';
import { ModelMenu } from './ModelPicker';
import { askText, openMenu } from './Overlay';

const t = getT('bots');
const tn = getT('newSession');
const tm = getT('modelPicker');

const BOT_MODEL_PREFS_KEY = 'bot-model-prefs';

interface BotModelPref {
  model?: string;
  effort?: string;
}

function readInitialModelPref(hostId: string, tool: AgentId): { model: string; effort: string } {
  const botSaved = lsGet<Record<string, BotModelPref>>(BOT_MODEL_PREFS_KEY, {})[`${hostId}::${tool}`];
  const fallback = lsGet<Record<string, BotModelPref>>('new-session-prefs', {})[tool];
  const pref = botSaved ?? fallback;
  return {
    model: (pref?.model ?? '').split('[')[0],
    effort: pref?.effort ?? '',
  };
}

function nextDefaultBotName(hostId: string): string {
  const existing = botsState().byHost[hostId]?.list ?? [];
  const baseName: string = t('defaultBotName');
  const used = new Set(existing.map((b) => b.config.name.trim()));
  let name: string = baseName;
  for (let n = 2; used.has(name); n++) {
    name = `${baseName} ${n}`;
  }
  return name;
}

function AvatarGrid({
  selected,
  onSelect,
  disabled,
}: {
  selected: BotAvatarId;
  onSelect: (id: BotAvatarId) => void;
  disabled?: boolean;
}) {
  return (
    <div className="bot-av-grid" role="radiogroup" aria-label={t('chooseAvatar')}>
      {BOT_AVATARS.map((preset) => {
        const active = preset.id === selected;
        const label = t(preset.labelKey);
        return (
          <button
            key={preset.id}
            type="button"
            role="radio"
            aria-checked={active}
            aria-label={label}
            title={label}
            disabled={disabled}
            className={`bot-av-tile${active ? ' is-selected' : ''}`}
            onClick={() => onSelect(preset.id)}
          >
            <img src={preset.src} alt="" width={46} height={46} draggable={false} />
          </button>
        );
      })}
    </div>
  );
}

function CreateBotModal({
  initialHostId,
  initialTool,
  onCreate,
  onClose,
}: {
  initialHostId?: string;
  initialTool?: AgentId;
  onCreate: (opts: {
    hostId: string;
    name: string;
    avatar: BotAvatarId;
    tool: AgentId;
    model?: string;
    effort?: string;
    onStarted?: () => void;
  }) => Promise<boolean>;
  onClose: () => void;
}) {
  const [, lang] = useLang();
  const hosts = useStore((s) => s.hosts);
  const byHost = useBots((s) => s.byHost);
  const inputRef = useRef<HTMLInputElement>(null);
  const mountedRef = useRef(true);
  const draftModelPrefsRef = useRef<Record<string, { model: string; effort: string }>>({});

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const botHostIds = useMemo(() => {
    const connectedIds = new Set(hosts.filter((h) => h.status.status === 'connected').map((h) => h.config.id));
    const list = Object.keys(byHost).filter((id) => connectedIds.has(id) && byHost[id]?.list !== null);
    if (list.length > 0) {
      return list.sort((a, b) => (a === 'local' ? -1 : b === 'local' ? 1 : a.localeCompare(b)));
    }
    return hosts.filter((h) => h.status.status === 'connected').map((h) => h.config.id);
  }, [hosts, byHost]);

  const [hostId, setHostId] = useState<string>(() => {
    if (initialHostId && botHostIds.includes(initialHostId)) return initialHostId;
    return botHostIds[0] ?? 'local';
  });

  const hostEntry = hosts.find((h) => h.config.id === hostId);
  const hostConnected = hostEntry?.status.status === 'connected';
  const hostHello = hostConnected ? hostEntry.status.hello : undefined;
  const hostTools = hostHello?.tools ?? [];
  const hostAgents = hostHello?.agents;
  const botCandidates = useMemo(
    () => queryAgentCatalog(resolveHostAgentCatalog(hostHello), { isBot: true }).flat,
    [hostHello],
  );
  const visibleTools = useMemo(() => botCandidates.map((x) => x.id), [botCandidates]);

  const resolveToolForHost = (hid: string, preferred?: AgentId): AgentId => {
    const h = getState().hosts.find((x) => x.config.id === hid);
    const hello = h?.status.status === 'connected' ? h.status.hello : undefined;
    const vis = queryAgentCatalog(resolveHostAgentCatalog(hello), { isBot: true }).flat.map((x) => x.id);
    if (preferred && (vis.length === 0 || vis.includes(preferred))) return preferred;
    const lastBot = lsGet<AgentId>('last-bot-tool', '');
    if (lastBot && vis.includes(lastBot)) return lastBot;
    const mruHit = getAgentMru().find((id) => vis.includes(id));
    if (mruHit) return mruHit;
    const lastTool = lsGet<AgentId>('last-tool', '');
    if (lastTool && vis.includes(lastTool)) return lastTool;
    return vis[0] ?? (lastBot || lastTool || 'claude');
  };

  const [tool, setTool] = useState<AgentId>(() => resolveToolForHost(hostId, initialTool));
  const [model, setModel] = useState<string>(() => readInitialModelPref(hostId, tool).model);
  const [effort, setEffort] = useState<string>(() => readInitialModelPref(hostId, tool).effort);
  const [models, setModels] = useState<ModelOption[] | null>(null);
  const [modelsReloadTick, setModelsReloadTick] = useState(0);
  const [name, setName] = useState<string>(() => nextDefaultBotName(hostId));
  const [nameTouched, setNameTouched] = useState(false);
  const [avatar, setAvatar] = useState<BotAvatarId>(() =>
    pickNextDefaultBotAvatar((botsState().byHost[hostId]?.list ?? []).map((b) => ({ id: b.config.id, avatar: b.config.avatar }))),
  );
  const [avatarTouched, setAvatarTouched] = useState(false);
  const [busy, setBusy] = useState(false);

  const loadPrefFor = (hid: string, tk: AgentId) =>
    draftModelPrefsRef.current[`${hid}::${tk}`] ?? readInitialModelPref(hid, tk);

  // Keep available models synced for the selected (hostId, tool)
  const modelsScopeRef = useRef('');
  useEffect(() => {
    const scope = `${hostId}::${tool}`;
    if (modelsScopeRef.current !== scope) {
      modelsScopeRef.current = scope;
      setModels(null);
    }
    if (!hostId || !hostConnected || (hostTools.length > 0 && visibleTools.length === 0)) return;
    let alive = true;
    rpc<ModelOption[]>(hostId, 'agents.models', { agent: tool, tool })
      .then((m) => alive && setModels(Array.isArray(m) ? m : []))
      .catch(() => alive && setModels([]));
    return () => {
      alive = false;
    };
  }, [hostId, tool, hostConnected, hostTools.length, visibleTools.length, modelsReloadTick]);

  useEffect(() => {
    if (!hostId || !hostConnected) return;
    return onModelsUpdated((h, updatedAgent) => {
      if (h === hostId && (!updatedAgent || updatedAgent === tool)) {
        setModelsReloadTick((n) => n + 1);
      }
    });
  }, [hostId, tool, hostConnected]);

  const modelList = useMemo(() => {
    if (!models) return null;
    if (models.some((m) => m.id === 'default')) return models;
    return [{ id: '', name: tn('toolDefault'), efforts: models[0]?.efforts, defaultEffort: models[0]?.defaultEffort }, ...models];
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [models, lang]);
  const curModel = modelList?.find((x) => x.id === model) ?? (!model ? modelList?.[0] : undefined);
  const effortList = curModel?.efforts ?? [];
  const sendEffort = effort && (models === null || effortList.includes(effort)) ? effort : '';

  const refreshModels = async () => {
    const reqHostId = hostId;
    const reqTool = tool;
    const reqScope = `${reqHostId}::${reqTool}`;
    const before = new Set((models ?? []).map((m) => m.id));
    const r = await rpc<{ models: ModelOption[]; added?: number; changed?: boolean } | ModelOption[]>(
      reqHostId,
      'agents.models',
      { agent: reqTool, tool: reqTool, refresh: true },
    );
    if (Array.isArray(r)) throw new Error(tm('needsNewerDaemonForModels'));
    const next = Array.isArray(r.models) ? r.models : [];
    notifyModelsUpdated(reqHostId, reqTool);
    if (mountedRef.current && modelsScopeRef.current === reqScope) {
      setModels(next);
    }
    return {
      added: r.added ?? next.filter((m) => !before.has(m.id)).length,
      changed: r.changed ?? JSON.stringify(next) !== JSON.stringify(models ?? []),
    };
  };

  useBack(true, () => {
    if (busy) return false;
    onClose();
  });

  useEffect(() => {
    const el = inputRef.current;
    if (!el || isMobile()) return;
    el.focus();
    el.select();
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Escape' && !busy && !document.querySelector('.dlg-bg, .ctx-menu, [data-model-pane], [data-agent-picker]')) {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [busy, onClose]);

  const switchTool = (nextTool: AgentId) => {
    if (nextTool === tool) return;
    draftModelPrefsRef.current[`${hostId}::${tool}`] = { model, effort };
    const nextPref = loadPrefFor(hostId, nextTool);
    setTool(nextTool);
    setModel(nextPref.model);
    setEffort(nextPref.effort);
  };

  const switchHost = (nextHid: string) => {
    if (nextHid === hostId) return;
    draftModelPrefsRef.current[`${hostId}::${tool}`] = { model, effort };
    const nextTool = resolveToolForHost(nextHid);
    const nextPref = loadPrefFor(nextHid, nextTool);
    setHostId(nextHid);
    setTool(nextTool);
    setModel(nextPref.model);
    setEffort(nextPref.effort);
    if (!nameTouched) setName(nextDefaultBotName(nextHid));
    if (!avatarTouched) {
      setAvatar(
        pickNextDefaultBotAvatar(
          (botsState().byHost[nextHid]?.list ?? []).map((b) => ({ id: b.config.id, avatar: b.config.avatar })),
        ),
      );
    }
  };

  const hostNameOf = (hid: string) => hosts.find((h) => h.config.id === hid)?.config.name ?? hid;
  const trimmedName = name.trim();
  const canSubmit =
    !busy &&
    hostConnected &&
    trimmedName.length > 0 &&
    trimmedName.length <= 40 &&
    !(hostTools.length > 0 && visibleTools.length === 0);

  const submit = async () => {
    if (!canSubmit) return;
    setBusy(true);
    let closedEarly = false;
    try {
      lsSet('last-bot-tool', tool);
      const saved = lsGet<Record<string, BotModelPref>>(BOT_MODEL_PREFS_KEY, {});
      saved[`${hostId}::${tool}`] = { model, effort: sendEffort };
      lsSet(BOT_MODEL_PREFS_KEY, saved);
      const ok = await onCreate({
        hostId,
        name: trimmedName,
        avatar,
        tool,
        model: model || undefined,
        effort: sendEffort || undefined,
        onStarted: () => {
          closedEarly = true;
          onClose();
        },
      });
      if (ok) {
        recordAgentUse(tool);
        if (!closedEarly && mountedRef.current) onClose();
      }
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const heroPreset = resolveBotAvatar(avatar);
  const showHostPicker = botHostIds.length > 1 || (!hostConnected && botHostIds.length > 0);
  const showToolPicker = visibleTools.length > 1;
  const showModelPicker = hostConnected && (visibleTools.length > 0 || hostTools.length === 0);

  return (
    <div className="modal-bg bot-av-modal-bg" onClick={() => !busy && onClose()}>
      <div
        className="modal bot-av-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby="bot-create-title"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="bot-av-modal-head">
          <h3 id="bot-create-title">{t('createBotTitle')}</h3>
          <button
            type="button"
            className="icon-btn"
            title={t('close')}
            aria-label={t('close')}
            disabled={busy}
            onClick={onClose}
          >
            <Icon name="x" size={16} />
          </button>
        </div>

        <div className="bot-av-modal-body">
          <div className="bot-av-hero">
            <img src={heroPreset.src} alt="" width={84} height={84} draggable={false} />
          </div>

          <input
            ref={inputRef}
            type="text"
            className="bot-av-name-input"
            value={name}
            maxLength={40}
            placeholder={t('createBotNamePlaceholder')}
            aria-label={t('name')}
            disabled={busy}
            onChange={(e) => {
              setNameTouched(true);
              setName(e.target.value);
            }}
            onKeyDown={(e) => {
              if (e.nativeEvent.isComposing || e.keyCode === 229) return;
              if (e.key === 'Enter') {
                e.preventDefault();
                void submit();
              }
            }}
          />

          <div className="bot-av-section-label">{t('chooseAvatar')}</div>
          <AvatarGrid
            selected={avatar}
            disabled={busy}
            onSelect={(id) => {
              setAvatarTouched(true);
              setAvatar(id);
            }}
          />
          {!hostConnected && (
            <div className="bot-av-status-err" role="alert">
              {t('selectedHostDisconnected')}
            </div>
          )}
        </div>

        <div className="bot-av-modal-foot">
          <div className={`bot-av-foot-meta${busy ? ' is-busy' : ''}`}>
            {showHostPicker && (
              <button
                type="button"
                className="bot-av-meta-chip"
                disabled={busy}
                title={t('host')}
                onClick={(e) => {
                  const r = e.currentTarget.getBoundingClientRect();
                  openMenu(
                    { clientX: r.left, clientY: r.bottom + 4 },
                    botHostIds.map((hid) => ({
                      label: hostNameOf(hid),
                      icon: hid === 'local' ? 'laptop' : 'server',
                      active: hid === hostId,
                      run: () => switchHost(hid),
                    })),
                  );
                }}
              >
                <span className="truncate">{hostNameOf(hostId)}</span>
                <Icon name="down" size={11} />
              </button>
            )}
            {showToolPicker && (
              <AgentPicker
                items={botCandidates}
                value={tool}
                disabled={busy}
                onSelect={(tk) => switchTool(tk)}
                renderTrigger={({ open, toggle, ref }) => (
                  <button
                    ref={ref}
                    type="button"
                    className={`bot-av-meta-chip${open ? ' active' : ''}`}
                    disabled={busy}
                    title={t('tool')}
                    aria-expanded={open}
                    aria-haspopup="dialog"
                    onClick={toggle}
                  >
                    <span className="truncate">{resolveAgentDisplay(tool, hostAgents).label}</span>
                    <Icon name="down" size={11} />
                  </button>
                )}
              />
            )}
            {showModelPicker && (
              <ModelMenu
                tool={tool}
                agents={hostAgents}
                model={model}
                effort={sendEffort}
                models={modelList}
                resetKey={`${hostId}/${tool}`}
                portal
                onOpen={() => {
                  if (models && models.length === 0) setModelsReloadTick((n) => n + 1);
                }}
                onRefresh={refreshModels}
                onModel={(id) => {
                  setModel(id);
                  const m = modelList?.find((x) => x.id === id);
                  if (effort && m && !(m.efforts ?? []).includes(effort)) setEffort('');
                }}
                onEffort={setEffort}
                onCustom={async () => {
                  const v = (
                    await askText({
                      title: tn('model'),
                      value: model,
                      placeholder: tn('leaveEmptyForToolDefault'),
                    })
                  )?.trim();
                  if (v !== undefined) setModel(v);
                }}
              />
            )}
          </div>
          <div className="bot-av-foot-actions">
            <button type="button" className="btn" disabled={busy} onClick={onClose}>
              {t('cancel')}
            </button>
            <button type="button" className="btn primary" disabled={!canSubmit} onClick={() => void submit()}>
              {t('createBotSubmit')}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

function EditBotAvatarModal({
  hostId,
  botId,
  botName,
  currentAvatar,
  onClose,
}: {
  hostId: string;
  botId: string;
  botName: string;
  currentAvatar?: string | null;
  onClose: () => void;
}) {
  useLang();
  const initialId = resolveBotAvatarId(currentAvatar, botId);
  const [selected, setSelected] = useState<BotAvatarId>(initialId);
  const [busy, setBusy] = useState(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useBack(true, () => {
    if (busy) return false;
    onClose();
  });

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Escape' && !busy) {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [busy, onClose]);

  const save = async () => {
    if (busy) return;
    if (selected === currentAvatar) {
      onClose();
      return;
    }
    setBusy(true);
    try {
      await updateBotAvatar(hostId, botId, selected);
      toast(t('saved'), 'info');
      onClose();
    } catch (e) {
      errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const heroPreset = resolveBotAvatar(selected);

  return (
    <div className="modal-bg bot-av-modal-bg" onClick={() => !busy && onClose()}>
      <div
        className="modal bot-av-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby="bot-avatar-edit-title"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="bot-av-modal-head">
          <h3 id="bot-avatar-edit-title">{t('changeAvatar')}</h3>
          <button
            type="button"
            className="icon-btn"
            title={t('close')}
            aria-label={t('close')}
            disabled={busy}
            onClick={onClose}
          >
            <Icon name="x" size={16} />
          </button>
        </div>

        <div className="bot-av-modal-body">
          <div className="bot-av-hero">
            <img src={heroPreset.src} alt="" width={84} height={84} draggable={false} />
          </div>
          <div className="bot-av-edit-name truncate" title={botName}>
            {botName}
          </div>

          <div className="bot-av-section-label">{t('chooseAvatar')}</div>
          <AvatarGrid selected={selected} disabled={busy} onSelect={setSelected} />
        </div>

        <div className="bot-av-modal-foot">
          <span />
          <div className="bot-av-foot-actions">
            <button type="button" className="btn" disabled={busy} onClick={onClose}>
              {t('cancel')}
            </button>
            <button type="button" className="btn primary" disabled={busy} onClick={() => void save()}>
              {busy && <span className="spinner mini" aria-hidden="true" />}
              <span>{t('save')}</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

/** Global host mounted alongside ConnectAppModalHost so any view can open Create Bot or Change Avatar dialogs. */
export function BotAvatarModalHost({
  onCreateBot,
}: {
  onCreateBot: (opts: {
    hostId: string;
    name: string;
    avatar: BotAvatarId;
    tool: AgentId;
    model?: string;
    effort?: string;
    onStarted?: () => void;
  }) => Promise<boolean>;
}) {
  useLang();
  const [createReq, setCreateReq] = useState<{ hostId?: string; tool?: AgentId; seq: number } | null>(null);
  const [editReq, setEditReq] = useState<{ hostId: string; botId: string; seq: number; loading: boolean } | null>(null);
  const seqRef = useRef(0);

  useEffect(() => {
    const onCreate = (e: Event) => {
      const d = (e as CustomEvent<{ hostId?: string; tool?: AgentId }>).detail;
      setEditReq(null);
      setCreateReq({ hostId: d?.hostId ? normSrc(d.hostId) : undefined, tool: d?.tool, seq: ++seqRef.current });
    };
    const onEdit = (e: Event) => {
      const d = (e as CustomEvent<{ hostId?: string; botId?: string }>).detail;
      if (!d?.botId) return;
      const hostId = normSrc(d.hostId);
      const botId = d.botId;
      const seq = ++seqRef.current;
      const needsFetch = !botsState().byHost[hostId]?.list;
      setCreateReq(null);
      setEditReq({ hostId, botId, seq, loading: needsFetch });
      if (needsFetch) {
        void refreshBots(hostId).then(() => {
          const entry = botsState().byHost[hostId];
          const found = entry?.list?.some((b) => b.config.id === botId) ?? false;
          if (found) {
            setEditReq((cur) => (cur?.seq === seq ? { ...cur, loading: false } : cur));
          } else {
            setEditReq((cur) => (cur?.seq === seq ? null : cur));
            if (entry?.error) toast(entry.error, 'error');
            else if (!entry?.list) toast(t('noHostForBot'), 'error');
          }
        });
      }
    };
    window.addEventListener(OPEN_CREATE_BOT_EVENT, onCreate);
    window.addEventListener(OPEN_EDIT_BOT_AVATAR_EVENT, onEdit);
    return () => {
      window.removeEventListener(OPEN_CREATE_BOT_EVENT, onCreate);
      window.removeEventListener(OPEN_EDIT_BOT_AVATAR_EVENT, onEdit);
    };
  }, []);

  const editHostState = useBots((s) => (editReq ? (s.byHost[editReq.hostId] ?? null) : null));
  const editHostBots = editHostState?.list ?? null;
  const editHostError = editHostState?.error ?? null;
  const editBot = editReq && editHostBots ? editHostBots.find((b) => b.config.id === editReq.botId) : undefined;

  useEffect(() => {
    if (!editReq || editReq.loading) return;
    if ((editHostBots !== null && !editBot) || (editHostBots === null && editHostError)) {
      setEditReq((cur) => (cur?.seq === editReq.seq ? null : cur));
    }
  }, [editReq, editHostBots, editHostError, editBot]);

  return (
    <>
      {createReq && (
        <CreateBotModal
          key={`create-${createReq.seq}`}
          initialHostId={createReq.hostId}
          initialTool={createReq.tool}
          onCreate={onCreateBot}
          onClose={() => setCreateReq(null)}
        />
      )}
      {editReq && editBot && (
        <EditBotAvatarModal
          key={`edit-${editReq.hostId}-${editReq.botId}-${editReq.seq}`}
          hostId={editReq.hostId}
          botId={editBot.config.id}
          botName={editBot.config.name || t('untitledBot')}
          currentAvatar={editBot.config.avatar}
          onClose={() => setEditReq(null)}
        />
      )}
    </>
  );
}
