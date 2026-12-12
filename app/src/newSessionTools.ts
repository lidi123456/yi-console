import type { ToolInfo, ToolKind } from './types';

export interface NewSessionToolContext {
  resumeId?: string;
  resumeTool?: ToolKind;
  handoffFrom?: ToolKind;
  handoffAvoid?: ToolKind[];
  hasOtherAcpAgent?: boolean;
  isBot?: boolean;
}

export function isAiTool(kind: ToolKind): boolean {
  return kind !== 'shell' && kind !== 'files' && kind !== 'browser';
}

export function isToolAllowedInMode(kind: ToolKind, ctx: NewSessionToolContext): boolean {
  if (ctx.resumeId) return kind === ctx.resumeTool;
  if (ctx.handoffFrom) {
    if (!isAiTool(kind)) return false;
    if (kind === ctx.handoffFrom) return kind === 'acp' && !!ctx.hasOtherAcpAgent;
    return true;
  }
  if (ctx.isBot) return isAiTool(kind) && kind !== 'acp';
  return true;
}

export function selectableTools(tools: readonly ToolInfo[], ctx: NewSessionToolContext): ToolInfo[] {
  return tools.filter((t) => t.available && isToolAllowedInMode(t.kind, ctx));
}

export function pickFallbackTool(tools: readonly ToolInfo[], ctx: NewSessionToolContext): ToolKind | null {
  const candidates = selectableTools(tools, ctx);
  if (!candidates.length) return null;
  if (ctx.handoffFrom && ctx.handoffAvoid?.length) {
    const nonAvoided = candidates.find((t) => !ctx.handoffAvoid!.includes(t.kind));
    if (nonAvoided) return nonAvoided.kind;
  }
  const ai = candidates.find((t) => isAiTool(t.kind));
  if (ai) return ai.kind;
  // In ordinary mode with no installed AI tools, default to Files rather than Terminal.
  return candidates.find((t) => t.kind === 'files')?.kind ?? candidates[0].kind;
}

export function resolveInitialTool(opts: {
  explicitTool?: ToolKind;
  lastTool: ToolKind;
  tools?: readonly ToolInfo[];
  ctx: NewSessionToolContext;
}): ToolKind {
  const { explicitTool, lastTool, tools, ctx } = opts;
  if (ctx.resumeId) return explicitTool ?? ctx.resumeTool ?? lastTool;

  let pick: ToolKind;
  if (explicitTool) {
    pick = explicitTool;
  } else if (ctx.handoffFrom && (lastTool === ctx.handoffFrom || !isAiTool(lastTool))) {
    pick = ctx.handoffFrom === 'claude' ? 'codex' : 'claude';
  } else if (ctx.isBot && !isAiTool(lastTool)) {
    // Avoid keeping a non-AI lastTool when opening Bot creation on a host without AI tools.
    pick = 'claude';
  } else {
    pick = lastTool;
  }

  if (!tools?.length) return pick;
  const candidates = selectableTools(tools, ctx);
  const avoided = !!ctx.handoffFrom && !!ctx.handoffAvoid?.includes(pick);
  if (!avoided && candidates.some((t) => t.kind === pick)) return pick;
  return pickFallbackTool(tools, ctx) ?? pick;
}

export function reconcileSelectedTool(current: ToolKind, tools: readonly ToolInfo[], ctx: NewSessionToolContext): ToolKind {
  if (ctx.resumeId || !tools.length) return current;
  const candidates = selectableTools(tools, ctx);
  // Keep any manually chosen selectable tool, including one in handoffAvoid.
  if (candidates.some((t) => t.kind === current)) return current;
  return pickFallbackTool(tools, ctx) ?? current;
}
