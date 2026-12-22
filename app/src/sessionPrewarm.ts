import type { SessionInfo, SessionStatus } from './types';

export type PrewarmSessionInfo = Pick<SessionInfo, 'id' | 'mode' | 'status'>;

export interface SessionPrewarmTarget {
  hostId?: string;
  info?: PrewarmSessionInfo;
  connected: boolean;
}

export interface SessionPrewarmController {
  /** Synchronize lifecycle state when connection, viewed session, or session status changes. */
  sync: (hostId?: string, info?: Pick<SessionInfo, 'id' | 'status'>, connected?: boolean) => void;
  /** Attempt to prewarm an exited/errored structured session once until it recovers, disconnects, or switches. */
  trigger: (target: SessionPrewarmTarget) => boolean;
}

function prewarmKey(hostId?: string, sessionId?: string): string {
  return hostId && sessionId ? `${hostId}:${sessionId}` : '';
}

function isPrewarmableStatus(status?: SessionStatus): boolean {
  return status === 'exited' || status === 'error';
}

/**
 * Whether a code-review session is actively running a review turn (or cold-starting its initial turn).
 * A prewarm (`session.resume`) moves an exited review session to `status: 'starting'` without opening a
 * new turn (`turn.endedAt != null`, or `lastSeq > 0` when `turn` is absent), which must not flip the
 * findings banner, file-panel badges, or backend review sync back into an active "reviewing" state.
 */
export function isReviewSessionBusy(
  info?: Pick<SessionInfo, 'status' | 'turn' | 'lastSeq'> | null,
): boolean {
  if (!info) return false;
  if (info.status === 'running') return true;
  if (info.status !== 'starting') return false;
  return info.turn ? info.turn.endedAt == null : info.lastSeq === 0;
}

/**
 * Stateful deduplicated prewarm controller for structured chat sessions.
 * Starts an exited/errored tool process once the user begins typing, pasting, or attaching
 * so startup latency (and provider warmup such as workspace routing) runs before Enter.
 */
export function createSessionPrewarmController(
  resume: (hostId: string, sessionId: string) => Promise<unknown>,
): SessionPrewarmController {
  let warmedKey = '';
  let warmedSeq = 0;
  let nextSeq = 0;

  return {
    sync(hostId, info, connected = true) {
      const nextKey = prewarmKey(hostId, info?.id);
      if (!connected || !nextKey || warmedKey !== nextKey || !isPrewarmableStatus(info?.status)) {
        warmedKey = '';
        warmedSeq = 0;
      }
    },
    trigger({ hostId, info, connected }) {
      if (!hostId || !info || !connected || info.mode !== 'structured') return false;
      if (!isPrewarmableStatus(info.status)) return false;
      const targetKey = prewarmKey(hostId, info.id);
      if (!targetKey || warmedKey === targetKey) return false;
      const seq = ++nextSeq;
      warmedKey = targetKey;
      warmedSeq = seq;
      Promise.resolve(resume(hostId, info.id)).catch(() => {
        if (warmedKey === targetKey && warmedSeq === seq) {
          warmedKey = '';
          warmedSeq = 0;
        }
      });
      return true;
    },
  };
}
