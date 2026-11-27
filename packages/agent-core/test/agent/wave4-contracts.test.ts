import { PassThrough } from 'node:stream';
import { describe, expect, it, vi } from 'vitest';
import type { Jian, JianProcess } from '@lmcode-cli/jian';

import type { Agent } from '../../src/agent';
import { PlanMode } from '../../src/agent/plan';
import { ToolAccesses } from '../../src/loop/tool-access';
import { LspClient } from '../../src/lsp/client';
import { AgentTool } from '../../src/tools/builtin/collaboration/agent';
import type { SessionSubagentHost } from '../../src/session/subagent-host';

function encodeLspFrame(payload: unknown): Buffer {
  const json = JSON.stringify(payload);
  return Buffer.from(`Content-Length: ${Buffer.byteLength(json, 'utf8')}\r\n\r\n${json}`, 'utf8');
}

function createMockJianProcess(): {
  proc: JianProcess;
  written: () => string[];
  pushStdout: (payload: unknown) => void;
} {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const chunks: string[] = [];
  stdin.on('data', (chunk: Buffer) => chunks.push(chunk.toString('utf8')));
  let resolveWait!: (code: number) => void;
  const waitPromise = new Promise<number>((resolve) => {
    resolveWait = resolve;
  });
  const proc: JianProcess = {
    pid: 4242,
    stdin,
    stdout,
    stderr,
    exitCode: null,
    wait: () => waitPromise,
    kill: async () => {
      resolveWait(0);
    },
  };
  return {
    proc,
    written: () => chunks,
    pushStdout: (payload: unknown) => {
      stdout.write(encodeLspFrame(payload));
    },
  };
}

describe('Wave 4 agent-core contracts', () => {
  it('PlanMode delegates active state and planFilePath to parent PlanMode for subagents', async () => {
    const baseAgent = {
      type: 'main',
      homedir: undefined,
      jian: { mkdir: vi.fn(async () => {}), writeText: vi.fn(async () => {}), gethome: () => '/home' },
      records: { logRecord: vi.fn() },
      replayBuilder: { push: vi.fn() },
      emitEvent: vi.fn(),
      emitStatusUpdated: vi.fn(),
      rpc: {},
      config: { cwd: '/repo' },
    };
    const parentAgent = baseAgent as unknown as Agent;
    const childAgent = {
      ...baseAgent,
      type: 'sub',
    } as unknown as Agent;

    const parentPlan = new PlanMode(parentAgent);
    const childPlan = new PlanMode(childAgent, parentPlan);

    expect(childPlan.isActive).toBe(false);
    await parentPlan.enter();
    expect(parentPlan.isActive).toBe(true);
    expect(childPlan.isActive).toBe(true);
    expect(childPlan.planFilePath).toBe(parentPlan.planFilePath);

    parentPlan.exit();
    expect(childPlan.isActive).toBe(false);
  });

  it('AgentTool declares readTree for explore/plan profiles and readWriteTree for mutating profiles', () => {
    const host = {
      spawn: vi.fn(),
      resume: vi.fn(),
    } as unknown as SessionSubagentHost;

    const tool = new AgentTool(host, undefined, undefined, {
      getCwd: () => '/workspace/project',
    });

    const exploreExec = tool.resolveExecution({
      prompt: 'find files',
      description: 'explore repo',
      subagent_type: 'explore',
    });
    expect('accesses' in exploreExec && exploreExec.accesses).toEqual(
      ToolAccesses.readTree('/workspace/project'),
    );

    const coderExec = tool.resolveExecution({
      prompt: 'edit files',
      description: 'implement fix',
      subagent_type: 'coder',
    });
    expect('accesses' in coderExec && coderExec.accesses).toEqual(
      ToolAccesses.readWriteTree('/workspace/project'),
    );
  });

  it('LspClient responds to server-to-client requests and skips redundant didChange when unchanged', async () => {
    const mock = createMockJianProcess();
    const jian = {
      osEnv: { osKind: 'linux', shell: '/bin/sh' },
      execWithEnv: vi.fn(async () => mock.proc),
    } as unknown as Jian;

    const client = new LspClient(['fake-lsp'], '/repo', jian);
    const startPromise = client.start();
    // Wait a tick for initialize request, then reply to initialize + send server-to-client request
    await new Promise((r) => setTimeout(r, 10));
    mock.pushStdout({ jsonrpc: '2.0', id: 1, result: { capabilities: {} } });
    await startPromise;

    // Server sends workspace/configuration request (has both id and method)
    mock.pushStdout({ jsonrpc: '2.0', id: 99, method: 'workspace/configuration', params: { items: [] } });
    await new Promise((r) => setTimeout(r, 10));
    const joined = mock.written().join('');
    expect(joined).toContain('"id":99');
    expect(joined).toContain('"result":[]');

    // First didOpen returns true (changed)
    expect(client.didOpen('/repo/a.ts', 'const a = 1;', 'typescript')).toBe(true);
    // Second didOpen with identical text returns false (no redundant didChange)
    expect(client.didOpen('/repo/a.ts', 'const a = 1;', 'typescript')).toBe(false);
    // Third didOpen with changed text returns true
    expect(client.didOpen('/repo/a.ts', 'const a = 2;', 'typescript')).toBe(true);

    // Publish diagnostics and verify waitForFresh=false returns cached immediately
    mock.pushStdout({
      jsonrpc: '2.0',
      method: 'textDocument/publishDiagnostics',
      params: {
        uri: 'file:///repo/a.ts',
        diagnostics: [
          {
            range: { start: { line: 0, character: 0 }, end: { line: 0, character: 5 } },
            severity: 1,
            message: 'boom',
          },
        ],
      },
    });
    await new Promise((r) => setTimeout(r, 10));
    const diags = await client.diagnostics('/repo/a.ts', 50, { waitForFresh: false });
    expect(diags).toHaveLength(1);
    expect(diags[0]?.message).toBe('boom');
  });
});
