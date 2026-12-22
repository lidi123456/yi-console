import { useCallback, useEffect, useRef } from 'react';
import {
  createSessionPrewarmController,
  type PrewarmSessionInfo,
  type SessionPrewarmController,
} from '../sessionPrewarm';
import { rpc } from '../transport';

/**
 * Start an exited/errored structured session's tool process as soon as the user begins typing,
 * pasting, or attaching files into the composer, so startup and provider warmup finish before Send.
 */
export function useSessionPrewarm(
  hostId: string | undefined,
  info: PrewarmSessionInfo | undefined,
  connected: boolean,
): () => void {
  const ctrlRef = useRef<SessionPrewarmController | null>(null);
  if (!ctrlRef.current) {
    ctrlRef.current = createSessionPrewarmController((h, sessionId) =>
      rpc(h, 'session.resume', { sessionId }),
    );
  }
  const latestRef = useRef({ hostId, info, connected });
  latestRef.current = { hostId, info, connected };

  useEffect(() => {
    ctrlRef.current?.sync(hostId, info, connected);
  }, [hostId, info?.id, info?.status, connected]);

  return useCallback(() => {
    ctrlRef.current?.trigger(latestRef.current);
  }, []);
}
