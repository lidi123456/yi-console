import { getT } from '../../../i18n';
import type { NoteHistoryEntry, NotesSettings, VaultConfig } from '../../../notes';
import { timeAgo } from '../../../util';
import { Icon } from '../../Icon';
import type { NotesSettingsPatch } from './workspaceState';

const t = getT('notes');

export function NotesOfflineState({ onRefresh }: { onRefresh: () => void }) {
  return (
    <div className="notes-offline">
      <div className="notes-offline-card">
        <div className="notes-offline-ic">
          <Icon name="note" size={28} />
        </div>
        <h3>{t('offlineTitle')}</h3>
        <p>{t('offlineBody')}</p>
        <button type="button" className="btn soft" onClick={onRefresh}>
          <Icon name="refresh" size={14} /> {t('refresh')}
        </button>
      </div>
    </div>
  );
}

export interface NoteHistoryModalProps {
  title: string;
  loading: boolean;
  entries: NoteHistoryEntry[];
  restoringId: string | null;
  onRestore: (undoId: string) => void;
  onClose: () => void;
}

export function NoteHistoryModal({
  title,
  loading,
  entries,
  restoringId,
  onRestore,
  onClose,
}: NoteHistoryModalProps) {
  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal ui-modal notes-history-modal" onClick={(e) => e.stopPropagation()}>
        <div className="ui-modal-hd">
          <h3>{`${t('historyTitle')} · ${title}`}</h3>
          <button type="button" className="icon-btn" onClick={onClose} aria-label={t('close')}>
            <Icon name="x" size={14} />
          </button>
        </div>
        <div className="ui-modal-body nh-body">
          {loading ? (
            <div className="nh-empty">{t('historyLoading')}</div>
          ) : entries.length === 0 ? (
            <div className="nh-empty">{t('historyEmpty')}</div>
          ) : (
            <div className="nh-list">
              {entries.map((entry) => {
                const actorLabel =
                  entry.actor === 'ai'
                    ? t('historyActorAi')
                    : entry.actor === 'restore'
                      ? t('historyActorRestore')
                      : t('historyActorUser');
                const actorCls = entry.actor === 'ai' ? 'ai' : entry.actor === 'restore' ? 'restore' : 'user';
                const dateStr = new Date(entry.createdAt).toLocaleString();
                return (
                  <div key={entry.undoId} className="nh-row">
                    <div className="nh-row-main">
                      <div className="nh-row-meta">
                        <span className={`nh-actor ${actorCls}`}>{actorLabel}</span>
                        <span className="nh-time" title={dateStr}>{`${timeAgo(entry.createdAt)} · ${dateStr}`}</span>
                        <span className="nh-bytes">{`${entry.bytes} B`}</span>
                      </div>
                      <div className={`nh-preview ${entry.preview ? '' : 'empty'}`}>
                        {entry.preview || t('historyEmptySnapshot')}
                      </div>
                    </div>
                    <button
                      type="button"
                      className="btn soft xs nh-restore-btn"
                      disabled={restoringId !== null}
                      onClick={() => onRestore(entry.undoId)}
                    >
                      <Icon name="undo" size={12} />
                      <span>{t('historyRestore')}</span>
                    </button>
                  </div>
                );
              })}
            </div>
          )}
        </div>
        <div className="ui-modal-ft">
          <button type="button" className="btn primary" onClick={onClose}>
            {t('close')}
          </button>
        </div>
      </div>
    </div>
  );
}

export interface NotesSettingsModalProps {
  settings: NotesSettings;
  vaults: VaultConfig[];
  onUpdateSettings: (patch: NotesSettingsPatch) => void;
  onClose: () => void;
}

export function NotesSettingsModal({
  settings,
  vaults,
  onUpdateSettings,
  onClose,
}: NotesSettingsModalProps) {
  const artifactControlsDisabled = !settings.mcpEnabled || !(settings.artifactEnabled ?? true);
  const artifactWriteDisabled = artifactControlsDisabled || settings.writePolicy === 'readonly';

  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal ui-modal notes-settings-modal" onClick={(e) => e.stopPropagation()}>
        <div className="ui-modal-hd">
          <h3>{t('settingsTitle')}</h3>
          <button type="button" className="icon-btn" onClick={onClose} aria-label={t('close')}>
            <Icon name="x" size={14} />
          </button>
        </div>
        <div className="ui-modal-body notes-set-bd">
          <label className="notes-set-toggle">
            <input
              type="checkbox"
              checked={settings.mcpEnabled}
              onChange={(e) => onUpdateSettings({ mcpEnabled: e.target.checked })}
            />
            <div className="notes-set-toggle-copy">
              <div className="notes-set-lbl">{t('mcpEnabledLabel')}</div>
              <div className="muted small">{t('mcpEnabledHint')}</div>
            </div>
          </label>

          <label className={`notes-set-toggle ${!settings.mcpEnabled ? 'disabled' : ''}`}>
            <input
              type="checkbox"
              disabled={!settings.mcpEnabled}
              checked={settings.writePolicy !== 'readonly'}
              onChange={(e) => onUpdateSettings({ writePolicy: e.target.checked ? 'direct' : 'readonly' })}
            />
            <div className="notes-set-toggle-copy">
              <div className="notes-set-lbl">{t('allowAiWriteLabel')}</div>
              <div className="muted small">{t('allowAiWriteHint')}</div>
            </div>
          </label>

          <div className="notes-set-section">
            <div className="notes-set-section-hd">{t('artifactsSectionTitle')}</div>

            <label className={`notes-set-toggle ${!settings.mcpEnabled ? 'disabled' : ''}`}>
              <input
                type="checkbox"
                disabled={!settings.mcpEnabled}
                checked={settings.artifactEnabled ?? true}
                onChange={(e) => onUpdateSettings({ artifactEnabled: e.target.checked })}
              />
              <div className="notes-set-toggle-copy">
                <div className="notes-set-lbl">{t('artifactEnabledLabel')}</div>
                <div className="muted small">{t('artifactEnabledHint')}</div>
              </div>
            </label>

            <div className={`notes-set-field ${artifactControlsDisabled ? 'disabled' : ''}`}>
              <label className="notes-set-field-lbl" htmlFor="notes-set-art-vault">
                {t('artifactVaultLabel')}
              </label>
              <select
                id="notes-set-art-vault"
                className="notes-set-select"
                disabled={artifactControlsDisabled}
                value={settings.artifactVaultId ?? ''}
                onChange={(e) => onUpdateSettings({ artifactVaultId: e.target.value || null })}
              >
                <option value="">{t('artifactVaultDefault')}</option>
                {vaults.map((v) => (
                  <option key={v.id} value={v.id}>
                    {v.name}
                  </option>
                ))}
              </select>
            </div>

            <div className={`notes-set-field ${artifactControlsDisabled ? 'disabled' : ''}`}>
              <label className="notes-set-field-lbl" htmlFor="notes-set-art-folder">
                {t('artifactFolderLabel')}
              </label>
              <input
                id="notes-set-art-folder"
                type="text"
                className="notes-set-input"
                disabled={artifactControlsDisabled}
                defaultValue={settings.artifactFolder ?? 'AI Artifacts'}
                key={`af-${settings.artifactFolder ?? 'AI Artifacts'}`}
                placeholder={t('artifactFolderPlaceholder')}
                onBlur={(e) => {
                  const next = e.target.value.trim() || 'AI Artifacts';
                  if (next === (settings.artifactFolder ?? 'AI Artifacts')) return;
                  onUpdateSettings({ artifactFolder: next });
                }}
              />
            </div>

            <div className={`notes-set-field ${artifactControlsDisabled ? 'disabled' : ''}`}>
              <label className="notes-set-field-lbl" htmlFor="notes-set-art-group">
                {t('artifactGroupByLabel')}
              </label>
              <select
                id="notes-set-art-group"
                className="notes-set-select"
                disabled={artifactControlsDisabled}
                value={settings.artifactGroupBy ?? 'project'}
                onChange={(e) => onUpdateSettings({ artifactGroupBy: e.target.value })}
              >
                <option value="project">{t('artifactGroupByProject')}</option>
                <option value="date">{t('artifactGroupByDate')}</option>
                <option value="flat">{t('artifactGroupByFlat')}</option>
              </select>
            </div>

            <div className={`notes-set-field ${artifactWriteDisabled ? 'disabled' : ''}`}>
              <label className="notes-set-field-lbl" htmlFor="notes-set-art-wmode">
                {t('artifactWriteModeLabel')}
              </label>
              <select
                id="notes-set-art-wmode"
                className="notes-set-select"
                disabled={artifactWriteDisabled}
                value={settings.artifactWriteMode ?? 'direct'}
                onChange={(e) => onUpdateSettings({ artifactWriteMode: e.target.value })}
              >
                <option value="direct">{t('artifactWriteModeDirect')}</option>
                <option value="followPolicy">{t('artifactWriteModeFollowPolicy')}</option>
              </select>
              <div className="muted small">{t('artifactWriteModeHint')}</div>
            </div>

            <label className={`notes-set-toggle ${artifactWriteDisabled ? 'disabled' : ''}`}>
              <input
                type="checkbox"
                disabled={artifactWriteDisabled}
                checked={settings.allowArtifactsInPlan ?? true}
                onChange={(e) => onUpdateSettings({ allowArtifactsInPlan: e.target.checked })}
              />
              <div className="notes-set-toggle-copy">
                <div className="notes-set-lbl">{t('allowArtifactsInPlanLabel')}</div>
                <div className="muted small">{t('allowArtifactsInPlanHint')}</div>
              </div>
            </label>
          </div>
        </div>
        <div className="ui-modal-ft">
          <button type="button" className="btn primary" onClick={onClose}>
            {t('close')}
          </button>
        </div>
      </div>
    </div>
  );
}
