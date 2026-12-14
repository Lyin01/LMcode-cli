import type { ApprovalResponse } from '@lmcode-cli/lmcode-sdk';

import { ReverseRpcController } from '#/tui/reverse-rpc/base-controller';
import type { ApprovalPanelData } from '#/tui/reverse-rpc/types';

function approvalMatchKey(payload: ApprovalPanelData): string | undefined {
  const toolName = payload.tool_name;
  if (!toolName) return undefined;
  const tailSuffix =
    payload.display.length > 1 ? `\0${JSON.stringify(payload.display.slice(1))}` : '';
  for (const block of payload.display) {
    if (block.type === 'shell') {
      return `shell:${toolName}\0${block.cwd ?? ''}\0${block.command}${tailSuffix}`;
    }
    if (block.type === 'diff' || block.type === 'file_content' || block.type === 'file_op') {
      return `file:${toolName}\0${block.path}${tailSuffix}`;
    }
    if (block.type === 'url_fetch') {
      return `url:${toolName}\0${block.method ?? ''}\0${block.url}${tailSuffix}`;
    }
    if (block.type === 'search') {
      return `search:${toolName}\0${block.scope ?? ''}\0${block.query}${tailSuffix}`;
    }
    if (block.type === 'invocation') {
      return `invoke:${toolName}\0${block.kind}\0${block.name}\0${block.description ?? ''}${tailSuffix}`;
    }
  }
  if (toolName.startsWith('mcp__') && payload.display.length === 0) {
    // Opaque MCP approval without visible arguments must never auto-approve
    // queued calls with potentially unrelated arguments.
    return undefined;
  }
  if (!payload.action) return undefined;
  return `generic:${toolName}\0${payload.action}\0${payload.description}\0${JSON.stringify(payload.display)}`;
}

export class ApprovalController extends ReverseRpcController<
  ApprovalPanelData,
  ApprovalResponse
> {
  protected createCancelResponse(reason: string): ApprovalResponse {
    return { decision: 'cancelled', feedback: reason };
  }

  protected override autoResolveFor(
    resolvedPayload: ApprovalPanelData,
    response: ApprovalResponse,
    queuedPayload: ApprovalPanelData,
  ): ApprovalResponse | undefined {
    if (response.decision !== 'approved') return undefined;
    if (response.scope !== 'session') return undefined;
    if (resolvedPayload.tool_name !== queuedPayload.tool_name) return undefined;
    const resolvedKey = approvalMatchKey(resolvedPayload);
    const queuedKey = approvalMatchKey(queuedPayload);
    if (resolvedKey === undefined || resolvedKey !== queuedKey) return undefined;
    // Inherit the session-scoped approval. Drop `feedback` and
    // `selectedLabel` — those described the user's interaction with the
    // first request only and would be misleading on auto-resolved ones.
    return { decision: 'approved', scope: 'session' };
  }
}
