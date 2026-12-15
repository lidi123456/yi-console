import { agentCaps, type Hello, type SessionInfo } from './types.ts';

/** The AI browser runs Chrome on the session's host, so any desktop OS works; Android hosts have none */
export function canUseBrowser(
  hello: (Pick<Hello, 'os'> & Partial<Pick<Hello, 'agents'>>) | undefined,
  info: Pick<SessionInfo, 'tool' | 'mode'> & Partial<Pick<SessionInfo, 'agent' | 'acpAgentId'>>,
): boolean {
  return (
    !!hello &&
    hello.os !== 'android' &&
    info.mode === 'structured' &&
    Boolean(info.agent || info.tool) &&
    agentCaps(info, hello?.agents).mcp
  );
}
