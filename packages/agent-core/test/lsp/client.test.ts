import { PassThrough } from 'node:stream';
import type { Jian, JianProcess } from '@lmcode-cli/jian';
import { describe, expect, it } from 'vitest';

import {
  LspClient,
  formatLocation,
  pathToUri,
  uriToDisplayPath,
} from '../../src/lsp/client';
import { LspRegistry } from '../../src/lsp/registry';

function frameLspMessage(message: unknown): Buffer {
  const payload = Buffer.from(JSON.stringify(message), 'utf8');
  return Buffer.concat([
    Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, 'ascii'),
    payload,
  ]);
}

interface FakeLspProcess {
  readonly proc: JianProcess;
  readonly stdin: PassThrough;
  readonly stdout: PassThrough;
  readonly stderr: PassThrough;
  exit(code: number): void;
  writtenMessages(): Array<Record<string, unknown>>;
}

function createFakeLspProcess(): FakeLspProcess {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  let exitCode: number | null = null;
  let resolveWait!: (code: number) => void;
  const waitPromise = new Promise<number>((resolve) => {
    resolveWait = resolve;
  });

  const received: Array<Record<string, unknown>> = [];
  let inBuf: Buffer<ArrayBufferLike> = Buffer.alloc(0);
  const sep = Buffer.from('\r\n\r\n', 'ascii');
  stdin.on('data', (chunk: Buffer) => {
    inBuf = Buffer.concat([inBuf, chunk]);
    while (true) {
      const idx = inBuf.indexOf(sep);
      if (idx === -1) break;
      const header = inBuf.subarray(0, idx).toString('ascii');
      const match = /Content-Length:\s*(\d+)/i.exec(header);
      if (match === null) break;
      const len = Number(match[1]);
      if (inBuf.length < idx + 4 + len) break;
      const body = inBuf.subarray(idx + 4, idx + 4 + len).toString('utf8');
      inBuf = inBuf.subarray(idx + 4 + len);
      received.push(JSON.parse(body) as Record<string, unknown>);
    }
  });

  const exit = (code: number): void => {
    if (exitCode !== null) return;
    exitCode = code;
    stdout.end();
    resolveWait(code);
  };

  const proc: JianProcess = {
    stdin,
    stdout,
    stderr,
    pid: 4242,
    get exitCode() {
      return exitCode;
    },
    wait: () => waitPromise,
    kill: async () => {
      exit(0);
    },
  };

  return {
    proc,
    stdin,
    stdout,
    stderr,
    exit,
    writtenMessages: () => received,
  };
}

function createFakeJianForLsp(spawn: () => JianProcess): Jian {
  return {
    osEnv: { osKind: 'linux' },
    realpath: async (path: string) => path,
    execWithEnv: async () => spawn(),
  } as unknown as Jian;
}

describe('pathToUri', () => {
  it('returns an existing file URI unchanged', () => {
    expect(pathToUri('file:///tmp/a.ts')).toBe('file:///tmp/a.ts');
  });

  it('converts POSIX absolute paths', () => {
    expect(pathToUri('/tmp/a.ts')).toBe('file:///tmp/a.ts');
    expect(pathToUri('/home/user/project/src/index.ts')).toBe(
      'file:///home/user/project/src/index.ts',
    );
  });

  it('converts Windows backslash paths', () => {
    expect(pathToUri('C:\\project\\a.ts')).toBe('file:///C:/project/a.ts');
    expect(pathToUri('c:\\project\\a.ts')).toBe('file:///C:/project/a.ts');
    expect(pathToUri('C:\\')).toBe('file:///C:/');
  });

  it('converts Windows forward-slash paths', () => {
    expect(pathToUri('D:/project/a.ts')).toBe('file:///D:/project/a.ts');
  });

  it('prepends a leading slash to relative paths', () => {
    expect(pathToUri('relative/path.ts')).toBe('file:///relative/path.ts');
  });
});

describe('uriToDisplayPath and formatLocation', () => {
  it('formats POSIX, Windows drive, and percent-encoded CJK URIs cleanly', () => {
    expect(uriToDisplayPath('file:///tmp/a.ts')).toBe('/tmp/a.ts');
    expect(uriToDisplayPath('file:///E:/project/src/index.ts')).toBe('E:/project/src/index.ts');
    expect(uriToDisplayPath('file:///E:/%E9%A1%B9%E7%9B%AE/my%20file.ts')).toBe(
      'E:/项目/my file.ts',
    );
    expect(
      formatLocation({
        uri: 'file:///E:/%E9%A1%B9%E7%9B%AE/app.ts',
        range: { start: { line: 9, character: 3 }, end: { line: 9, character: 8 } },
      }),
    ).toBe('- E:/项目/app.ts:10:4');
  });
});

describe('LspClient UTF-8 byte-length framing and crash recovery', () => {
  it('decodes consecutive multibyte UTF-8 messages split across arbitrary byte boundaries', async () => {
    const fake = createFakeLspProcess();
    const client = new LspClient(
      ['mock-lsp'],
      '/workspace',
      createFakeJianForLsp(() => fake.proc),
    );

    const startPromise = client.start();
    // Wait until initialize request (id: 1) has been sent.
    await new Promise<void>((resolve) => setTimeout(resolve, 10));
    fake.stdout.write(frameLspMessage({ jsonrpc: '2.0', id: 1, result: { capabilities: {} } }));
    await startPromise;

    const def1 = client.definition('/workspace/中文.ts', 0, 0);
    const def2 = client.definition('/workspace/app.ts', 1, 2);
    await new Promise<void>((resolve) => setTimeout(resolve, 10));

    // Combine two messages containing CJK + 4-byte emoji (UTF-8 byte length >> UTF-16 length)
    // and split right inside a multi-byte character to exercise byte-accurate framing.
    const msg1 = frameLspMessage({
      jsonrpc: '2.0',
      id: 2,
      result: {
        uri: 'file:///workspace/中文目录/🚀模块.ts',
        range: { start: { line: 4, character: 1 }, end: { line: 4, character: 9 } },
      },
    });
    const msg2 = frameLspMessage({
      jsonrpc: '2.0',
      id: 3,
      result: [
        {
          uri: 'file:///workspace/second.ts',
          range: { start: { line: 10, character: 0 }, end: { line: 10, character: 5 } },
        },
      ],
    });
    const combined = Buffer.concat([msg1, msg2]);
    // Split mid-message right through multi-byte UTF-8 sequences.
    const split1 = Math.floor(msg1.length * 0.65);
    const split2 = msg1.length + 7;
    fake.stdout.write(combined.subarray(0, split1));
    fake.stdout.write(combined.subarray(split1, split2));
    fake.stdout.write(combined.subarray(split2));

    const [r1, r2] = await Promise.all([def1, def2]);
    expect(r1).toHaveLength(1);
    expect(r1[0]?.uri).toBe('file:///workspace/中文目录/🚀模块.ts');
    expect(r2).toHaveLength(1);
    expect(r2[0]?.uri).toBe('file:///workspace/second.ts');

    await client.stop();
  });

  it('wakes diagnostics immediately on publishDiagnostics without polling delay', async () => {
    const fake = createFakeLspProcess();
    const client = new LspClient(
      ['mock-lsp'],
      '/workspace',
      createFakeJianForLsp(() => fake.proc),
    );

    const startPromise = client.start();
    await new Promise<void>((resolve) => setTimeout(resolve, 10));
    fake.stdout.write(frameLspMessage({ jsonrpc: '2.0', id: 1, result: {} }));
    await startPromise;

    const startedAt = Date.now();
    const diagPromise = client.diagnostics('/workspace/a.ts', 5_000);
    setTimeout(() => {
      fake.stdout.write(
        frameLspMessage({
          jsonrpc: '2.0',
          method: 'textDocument/publishDiagnostics',
          params: {
            uri: 'file:///workspace/a.ts',
            diagnostics: [
              {
                range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } },
                severity: 1,
                message: '类型错误：缺少属性',
              },
            ],
          },
        }),
      );
    }, 10);

    const diags = await diagPromise;
    expect(diags).toHaveLength(1);
    expect(diags[0]?.message).toBe('类型错误：缺少属性');
    expect(Date.now() - startedAt).toBeLessThan(1_000);

    await client.stop();
  });

  it('rejects in-flight requests on unexpected exit and lets LspRegistry respawn a healthy server', async () => {
    let spawnCount = 0;
    const spawned: FakeLspProcess[] = [];
    const jian = createFakeJianForLsp(() => {
      spawnCount += 1;
      const fake = createFakeLspProcess();
      spawned.push(fake);
      // Auto-reply to initialize for every spawned server.
      fake.stdin.on('data', () => {
        const initReq = fake.writtenMessages().find((m) => m['method'] === 'initialize');
        if (initReq !== undefined && typeof initReq['id'] === 'number') {
          fake.stdout.write(frameLspMessage({ jsonrpc: '2.0', id: initReq['id'], result: {} }));
        }
      });
      return fake.proc;
    });

    const registry = new LspRegistry(jian);
    const firstClient = await registry.getClient('/workspace/a.ts', '/workspace');
    expect(firstClient).toBeDefined();
    expect(spawnCount).toBe(1);

    const pendingDef = firstClient!.definition('/workspace/a.ts', 0, 0);
    const pendingDiags = firstClient!.diagnostics('/workspace/a.ts', 5_000);
    // Simulate unexpected language server crash.
    spawned[0]!.exit(139);

    await expect(pendingDef).rejects.toThrow(/exited unexpectedly/i);
    await expect(pendingDiags).resolves.toEqual([]);
    expect(firstClient!.hasExited).toBe(true);

    // Next getClient() transparently discards the dead client and spawns a new one.
    const respawnedClient = await registry.getClient('/workspace/a.ts', '/workspace');
    expect(respawnedClient).toBeDefined();
    expect(respawnedClient).not.toBe(firstClient);
    expect(spawnCount).toBe(2);

    await registry.stopAll();
  });

  it('matches Windows publishDiagnostics with percent-encoded lowercase drive URI and normalizes LocationLink', async () => {
    const fake = createFakeLspProcess();
    const client = new LspClient(
      ['mock-lsp'],
      'E:\\repo',
      createFakeJianForLsp(() => fake.proc),
    );

    const startPromise = client.start();
    await new Promise<void>((resolve) => setTimeout(resolve, 10));
    fake.stdout.write(frameLspMessage({ jsonrpc: '2.0', id: 1, result: { capabilities: {} } }));
    await startPromise;

    const diagPromise = client.diagnostics('E:\\repo\\app.ts', 5_000);
    // Language servers on Windows (tsserver/pyright) commonly emit lowercase drive + %3A.
    fake.stdout.write(
      frameLspMessage({
        jsonrpc: '2.0',
        method: 'textDocument/publishDiagnostics',
        params: {
          uri: 'file:///e%3A/repo/app.ts',
          diagnostics: [
            {
              range: { start: { line: 2, character: 1 }, end: { line: 2, character: 5 } },
              severity: 1,
              message: 'Cannot find name foo',
            },
          ],
        },
      }),
    );
    const diags = await diagPromise;
    expect(diags).toHaveLength(1);
    expect(diags[0]?.message).toBe('Cannot find name foo');

    const defPromise = client.definition('E:\\repo\\app.ts', 0, 0);
    await new Promise<void>((resolve) => setTimeout(resolve, 10));
    fake.stdout.write(
      frameLspMessage({
        jsonrpc: '2.0',
        id: 2,
        result: [
          {
            targetUri: 'file:///E:/repo/lib.ts',
            targetRange: { start: { line: 4, character: 0 }, end: { line: 6, character: 1 } },
            targetSelectionRange: { start: { line: 4, character: 7 }, end: { line: 4, character: 10 } },
          },
        ],
      }),
    );
    const locs = await defPromise;
    expect(locs).toEqual([
      {
        uri: 'file:///E:/repo/lib.ts',
        range: { start: { line: 4, character: 7 }, end: { line: 4, character: 10 } },
      },
    ]);

    await client.stop();
  });
});
