import type { ApprovalRequest } from '@lmcode-cli/lmcode-sdk';
import { describe, expect, it, vi } from 'vitest';

import { ApprovalController } from '#/tui/reverse-rpc/approval/controller';
import { createApprovalRequestHandler } from '#/tui/reverse-rpc/approval/handler';

function approvalEvent(overrides: Partial<ApprovalRequest> = {}): ApprovalRequest {
  return {
    toolCallId: 'tc-1',
    toolName: 'Bash',
    action: 'run command',
    display: {
      kind: 'generic',
      summary: 'run command',
      detail: {
        command: 'rm -rf /tmp/cache',
        cwd: '/tmp',
      },
    },
    ...overrides,
  };
}

describe('approval reverse-rpc', () => {
  it('auto-approves queued requests with the same action when the current is approved for session', async () => {
    const controller = new ApprovalController();
    const panel = (id: string, action: string) => ({
      id,
      tool_call_id: id,
      tool_name: 'Bash',
      action,
      description: '',
      display: [],
      choices: [],
    });

    const first = controller.show(panel('tc-1', 'run command: ls'));
    const second = controller.show(panel('tc-2', 'run command: ls'));
    const third = controller.show(panel('tc-3', 'edit src/x.ts'));
    const fourth = controller.show(panel('tc-4', 'run command: ls'));

    controller.respond({ decision: 'approved', scope: 'session', feedback: 'ok' });

    await expect(first).resolves.toEqual({
      decision: 'approved',
      scope: 'session',
      feedback: 'ok',
    });
    // Queued same-action requests inherit a session-scoped approval without
    // surfacing another panel. The user's feedback is not carried over —
    // it described the first request only.
    await expect(second).resolves.toEqual({ decision: 'approved', scope: 'session' });
    await expect(fourth).resolves.toEqual({ decision: 'approved', scope: 'session' });
    // A different-action request still waits for an explicit decision.
    expect(controller.hasPending()).toBe(true);

    controller.respond({ decision: 'rejected' });
    await expect(third).resolves.toEqual({ decision: 'rejected' });
  });

  it('does not auto-approve queued requests when only approved-once is chosen', async () => {
    const controller = new ApprovalController();
    const panel = (id: string) => ({
      id,
      tool_call_id: id,
      tool_name: 'Bash',
      action: 'run command: ls',
      description: '',
      display: [],
      choices: [],
    });

    const first = controller.show(panel('tc-1'));
    const second = controller.show(panel('tc-2'));

    controller.respond({ decision: 'approved' });

    await expect(first).resolves.toEqual({ decision: 'approved' });
    // The second same-action request must NOT be auto-resolved — approve-once
    // is a one-shot decision, not a session rule.
    expect(controller.hasPending()).toBe(true);
    controller.respond({ decision: 'approved' });
    await expect(second).resolves.toEqual({ decision: 'approved' });
  });

  it('ApprovalController cancels pending requests with a cancelled response', async () => {
    const controller = new ApprovalController();
    const pending = controller.show({
      id: 'req-1',
      tool_call_id: 'tc-1',
      tool_name: 'Bash',
      action: 'run',
      description: '',
      display: [],
      choices: [],
    });

    controller.cancelAll('closed');

    await expect(pending).resolves.toEqual({
      decision: 'cancelled',
      feedback: 'closed',
    });
  });

  it('adapts approval payloads through the handler and falls back on failure', async () => {
    const controller = new ApprovalController();
    const show = vi.spyOn(controller, 'show').mockResolvedValue({
      decision: 'approved',
      scope: 'session',
      feedback: 'looks good',
    });
    const handler = createApprovalRequestHandler(controller);

    await expect(handler(approvalEvent())).resolves.toEqual({
      decision: 'approved',
      scope: 'session',
      feedback: 'looks good',
    });
    expect(show).toHaveBeenCalledWith(
      expect.objectContaining({
        id: 'tc-1',
        tool_call_id: 'tc-1',
        tool_name: 'Bash',
        display: [
          expect.objectContaining({
            type: 'shell',
            command: 'rm -rf /tmp/cache',
            cwd: '/tmp',
            danger: '递归删除',
          }),
        ],
      }),
    );

    show.mockRejectedValueOnce(new Error('boom'));
    await expect(handler(approvalEvent())).resolves.toEqual({
      decision: 'cancelled',
      feedback: 'approval handler failed',
    });
  });

  it('does not session-auto-approve queued MCP calls with distinct arguments or opaque empty display', async () => {
    const controller = new ApprovalController();
    const first = controller.show({
      id: 'tc-mcp-1',
      tool_call_id: 'tc-mcp-1',
      tool_name: 'mcp__db__query',
      action: 'call tool',
      description: '',
      display: [{ type: 'brief', text: 'SELECT 1' }],
      choices: [],
    });
    const second = controller.show({
      id: 'tc-mcp-2',
      tool_call_id: 'tc-mcp-2',
      tool_name: 'mcp__db__query',
      action: 'call tool',
      description: '',
      display: [{ type: 'brief', text: 'DROP TABLE users' }],
      choices: [],
    });

    controller.respond({ decision: 'approved', scope: 'session' });
    await expect(first).resolves.toEqual({ decision: 'approved', scope: 'session' });
    // Distinct display payload must NOT inherit session auto-approval.
    expect(controller.hasPending()).toBe(true);
    controller.respond({ decision: 'rejected' });
    await expect(second).resolves.toEqual({ decision: 'rejected' });

    const opaque1 = controller.show({
      id: 'tc-opaque-1',
      tool_call_id: 'tc-opaque-1',
      tool_name: 'mcp__ops__run',
      action: 'call tool',
      description: '',
      display: [],
      choices: [],
    });
    const opaque2 = controller.show({
      id: 'tc-opaque-2',
      tool_call_id: 'tc-opaque-2',
      tool_name: 'mcp__ops__run',
      action: 'call tool',
      description: '',
      display: [],
      choices: [],
    });
    controller.respond({ decision: 'approved', scope: 'session' });
    await expect(opaque1).resolves.toEqual({ decision: 'approved', scope: 'session' });
    expect(controller.hasPending()).toBe(true);
    controller.respond({ decision: 'rejected' });
    await expect(opaque2).resolves.toEqual({ decision: 'rejected' });
  });
});
