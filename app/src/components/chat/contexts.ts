import { createContext } from 'react';
import type { ImgCtx } from '../../chatImages';
import type { GatewayEvent } from '../../gatewayFold';
import type { LimitEvent } from '../../limit';
import type { PlanState } from '../../plan';
import type { ErrorDetail } from '../../rpcError';
import type {
  BotInteractionEvent,
  ConsoleActionEvent,
  FileDiff,
  HubEvent,
  ImageRef,
  PermissionOption,
  Question,
  QuestionAnswer,
  SessionInfo,
  Usage,
} from '../../types';

export const SubagentCtx = createContext<{ hostId?: string; sessionId?: string; tool?: SessionInfo['tool']; inSubagentView?: boolean }>({});

/** Host and session for screenshots inside tool rows */
export const DesktopCtx = createContext<{ hostId: string; sessionId: string } | null>(null);

/** Which host and directory images in replies are loaded from (chatImages.ts) */
export const ImgContext = createContext<ImgCtx | null>(null);

export type Item =
  | { k: 'desktop'; key: string; seq?: number; ev: GatewayEvent }
  | { k: 'user'; key: string; seq: number; text: string; ts: number; images: ImageRef[]; origin?: string }
  | { k: 'text'; key: string; seq?: number; ts?: number; text: string; id?: string; ask?: AsyncAsk; streaming?: boolean; truncated?: boolean }
  | { k: 'thinking'; key: string; seq?: number; ts?: number; text: string; streaming?: boolean; truncated?: boolean }
  | {
      k: 'tool';
      key: string;
      seq?: number;
      /** The tool call id */
      id: string;
      ts: number;
      name: string;
      title: string;
      input: unknown;
      diffs: FileDiff[];
      result?: { output: string; isError: boolean };
      /** The gateway's record of this desktop tool call: status and screenshots */
      desktop?: GatewayEvent;
    }
  | {
      k: 'perm';
      key: string;
      seq?: number;
      requestId: string;
      title: string;
      titleDetail?: ErrorDetail | null;
      toolName: string;
      input: unknown;
      options: PermissionOption[];
      resolved?: string;
      questions?: Question[];
      answers?: QuestionAnswer[];
    }
  | { k: 'plan'; key: string; seq?: number; plan: PlanState }
  | { k: 'note'; key: string; seq?: number; text: string; tone: 'err' | 'muted'; retry?: boolean }
  | { k: 'bgdone'; key: string; seq?: number; status: 'done' | 'failed' | 'stopped' | 'other'; label: string; what: string; subagent?: boolean; taskId?: string }
  | { k: 'compact'; key: string; seq?: number; ev: HubEvent & { kind: 'compact' } }
  /** One usage-limit episode: the hit plus the latest decision about the automatic continue */
  | { k: 'limit'; key: string; seq?: number; hit?: LimitEvent; last: LimitEvent }
  | { k: 'handoff'; key: string; ev: HubEvent & { kind: 'handoff' } }
  | { k: 'account_switched'; key: string; ev: HubEvent & { kind: 'account_switched' } }
  | { k: 'memory'; key: string; ev: HubEvent & { kind: 'memory' } }
  | { k: 'console_action'; key: string; seq?: number; ev: ConsoleActionEvent }
  | { k: 'connector_offer'; key: string; ev: HubEvent & { kind: 'connector_offer' } }
  | { k: 'bot_memory_receipt'; key: string; ev: HubEvent & { kind: 'bot_memory_receipt' } }
  | { k: 'bot_interaction'; key: string; seq?: number; ev: BotInteractionEvent }
  | {
      k: 'turn';
      key: string;
      seq: number;
      ms: number | null;
      ts: number;
      usage: Usage | null;
      tools: number;
      model?: string | null;
      reason?: string;
      text: string;
    };

export type RunItem = Item & ({ k: 'tool' } | { k: 'thinking' });

export interface UserReeditTarget {
  seq: number;
  ts: number;
  rawText: string;
  images: readonly ImageRef[];
}

/** A non-blocking question (Codex request_user_input_async); `answer` is the first user message after it */
export type AsyncAsk = { id: string; questions: Question[]; answer?: string };
