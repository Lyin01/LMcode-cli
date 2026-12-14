import type { Jian, JianProcess } from '@lmcode-cli/jian';

import { adaptSpawnCommandForWindows, platformFromOsKind } from '#/utils/spawn-command';
import { mergeSpawnEnv } from '#/utils/spawn-env';

export interface LspLocation {
  readonly uri: string;
  readonly range: {
    readonly start: { readonly line: number; readonly character: number };
    readonly end: { readonly line: number; readonly character: number };
  };
}

interface LspLocationLink {
  readonly targetUri: string;
  readonly targetRange?: LspLocation['range'];
  readonly targetSelectionRange?: LspLocation['range'];
}

export interface LspDiagnostic {
  readonly range: {
    readonly start: { readonly line: number; readonly character: number };
    readonly end: { readonly line: number; readonly character: number };
  };
  readonly severity?: number;
  readonly code?: string | number;
  readonly source?: string;
  readonly message: string;
}

interface JsonRpcMessage {
  readonly jsonrpc: '2.0';
  readonly id?: number;
  readonly method?: string;
  readonly params?: unknown;
  readonly result?: unknown;
  readonly error?: { readonly code: number; readonly message: string };
}

const SEVERITY_LABELS = ['Error', 'Warning', 'Information', 'Hint'];
const DEFAULT_REQUEST_TIMEOUT_MS = 120_000;
const HEADER_SEPARATOR = Buffer.from('\r\n\r\n', 'ascii');

export class LspClient {
  private process: JianProcess | undefined;
  private nextId = 1;
  private pending = new Map<
    number,
    {
      resolve: (value: unknown) => void;
      reject: (reason: Error) => void;
      timer: NodeJS.Timeout;
    }
  >();
  private collectedDiagnostics = new Map<string, LspDiagnostic[]>();
  private diagnosticWaiters = new Map<string, Set<(diagnostics: LspDiagnostic[]) => void>>();
  private buffer: Buffer<ArrayBufferLike> = Buffer.alloc(0);
  private contentLength = -1;
  private started = false;
  private exited = false;
  /** URIs currently open on the server, mapped to their last sync version. */
  private readonly openDocuments = new Map<string, number>();
  /** Last text content synced per canonical URI to skip redundant didChange notifications. */
  private readonly syncedContent = new Map<string, string>();

  constructor(
    private readonly command: string[],
    private readonly workspaceRoot: string,
    private readonly jian: Jian,
  ) {}

  /** True after the server process has exited unexpectedly or been stopped. */
  get hasExited(): boolean {
    return this.exited;
  }

  async start(): Promise<void> {
    if (this.started) return;
    this.started = true;
    this.exited = false;
    this.buffer = Buffer.alloc(0);
    this.contentLength = -1;

    if (this.command.length === 0) {
      this.started = false;
      throw new Error('LSP command is empty');
    }

    // Language servers from npm (typescript-language-server, pyright) are
    // .cmd shims on Windows, which a shell-less spawn cannot execute — wrap
    // via cmd.exe /c. Platform comes from the jian's host OS, not the local
    // process: the server runs wherever the jian executes.
    const adapted = adaptSpawnCommandForWindows(
      this.command[0]!,
      this.command.slice(1),
      platformFromOsKind(this.jian.osEnv.osKind),
    );
    let spawnedProcess: JianProcess;
    try {
      spawnedProcess = await this.jian.execWithEnv(
        [adapted.command, ...adapted.args],
        mergeSpawnEnv(),
      );
    } catch (error) {
      this.started = false;
      const message = error instanceof Error ? error.message : String(error);
      throw new Error(`Failed to start language server ${this.command[0]}: ${message}`, {
        cause: error,
      });
    }

    // stop() may overtake an asynchronous spawn. Do not publish or initialize
    // a process that was launched for a client which teardown already stopped.
    if (!this.started) {
      try {
        await spawnedProcess.kill('SIGTERM');
      } catch {
        // The child may already have exited while startup was being cancelled.
      }
      throw new Error('LSP client stopped during startup');
    }
    this.process = spawnedProcess;

    spawnedProcess.stdout.on('data', (chunk: Buffer | string) => {
      if (this.process !== spawnedProcess) return;
      const bytes = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk, 'utf8');
      this.buffer = this.buffer.length === 0 ? bytes : Buffer.concat([this.buffer, bytes]);
      this.processMessages();
    });

    spawnedProcess.stdout.once('close', () => {
      this.handleProcessExit(spawnedProcess, spawnedProcess.exitCode);
    });

    spawnedProcess.stderr.on('data', (chunk: Buffer) => {
      // Ignore stderr noise from language servers.
      void chunk;
    });

    void spawnedProcess.wait().then(
      (code) => {
        this.handleProcessExit(spawnedProcess, code);
      },
      () => {
        this.handleProcessExit(spawnedProcess, spawnedProcess.exitCode);
      },
    );

    try {
      await this.request('initialize', {
        processId: process.pid,
        rootUri: pathToUri(this.workspaceRoot),
        capabilities: {},
      });
    } catch (error) {
      await this.stop();
      throw error;
    }
    if (!this.started) throw new Error('LSP client stopped during startup');
    this.notify('initialized', {});
  }

  async stop(): Promise<void> {
    this.started = false;
    this.exited = true;
    const proc = this.process;
    this.process = undefined;
    this.resetSessionState('LSP client stopped');

    if (proc === undefined) return;
    try {
      this.writeMessage(proc, { method: 'shutdown', params: {} });
      this.writeMessage(proc, { method: 'exit', params: {} });
      await proc.kill('SIGTERM');
    } catch {
      // Already exited or not killable.
    }
  }

  didOpen(path: string, content: string, languageId: string): boolean {
    // The LSP forbids sending didOpen twice for the same document. Track
    // opened URIs and last synced content: when content is unchanged, skip
    // emitting a redundant didChange (so servers that do not re-publish
    // diagnostics on no-op edits won't stall `diagnostics()` for 5 seconds).
    const uri = pathToUri(path);
    const uriKey = canonicalUriKey(uri);
    const version = this.openDocuments.get(uri);
    if (version === undefined) {
      this.openDocuments.set(uri, 1);
      this.syncedContent.set(uriKey, content);
      this.collectedDiagnostics.delete(uriKey);
      this.notify('textDocument/didOpen', {
        textDocument: {
          uri,
          languageId,
          version: 1,
          text: content,
        },
      });
      return true;
    }
    if (this.syncedContent.get(uriKey) === content) {
      return false;
    }
    const next = version + 1;
    this.openDocuments.set(uri, next);
    this.syncedContent.set(uriKey, content);
    this.collectedDiagnostics.delete(uriKey);
    this.notify('textDocument/didChange', {
      textDocument: { uri, version: next },
      // Full-document replacement (no range) — the servers we support all
      // accept TextDocumentSyncKind.Full.
      contentChanges: [{ text: content }],
    });
    return true;
  }

  async references(
    path: string,
    line: number,
    character: number,
    includeDeclaration: boolean,
    signal?: AbortSignal,
  ): Promise<LspLocation[]> {
    const result = (await this.request(
      'textDocument/references',
      {
        textDocument: { uri: pathToUri(path) },
        position: { line, character },
        context: { includeDeclaration },
      },
      signal,
    )) as LspLocation[] | null;
    return result ?? [];
  }

  async definition(
    path: string,
    line: number,
    character: number,
    signal?: AbortSignal,
  ): Promise<LspLocation[]> {
    const result = (await this.request(
      'textDocument/definition',
      {
        textDocument: { uri: pathToUri(path) },
        position: { line, character },
      },
      signal,
    )) as LspLocation | LspLocationLink | Array<LspLocation | LspLocationLink> | null;
    if (result === null) return [];
    const items = Array.isArray(result) ? result : [result];
    return items.flatMap((item): LspLocation[] => {
      if ('uri' in item && item.range !== undefined) {
        return [item];
      }
      if ('targetUri' in item) {
        const range = item.targetSelectionRange ?? item.targetRange;
        if (range !== undefined) {
          return [{ uri: item.targetUri, range }];
        }
      }
      return [];
    });
  }

  async diagnostics(
    path: string,
    timeoutMs = 5000,
    options?: { waitForFresh?: boolean; signal?: AbortSignal },
  ): Promise<LspDiagnostic[]> {
    const uriKey = canonicalUriKey(pathToUri(path));
    if (!this.started || this.process === undefined) return [];
    if (options?.waitForFresh !== true && this.collectedDiagnostics.has(uriKey)) {
      return this.collectedDiagnostics.get(uriKey) ?? [];
    }
    if (options?.waitForFresh === true) {
      this.collectedDiagnostics.delete(uriKey);
    }
    const signal = options?.signal;
    if (signal?.aborted === true) {
      throw new DOMException('The operation was aborted.', 'AbortError');
    }

    return new Promise<LspDiagnostic[]>((resolve, reject) => {
      let settled = false;
      const cleanup = (): void => {
        clearTimeout(timer);
        signal?.removeEventListener('abort', onAbort);
        const waiters = this.diagnosticWaiters.get(uriKey);
        if (waiters !== undefined) {
          waiters.delete(finish);
          if (waiters.size === 0) {
            this.diagnosticWaiters.delete(uriKey);
          }
        }
      };
      const finish = (diagnostics: LspDiagnostic[]): void => {
        if (settled) return;
        settled = true;
        cleanup();
        resolve(diagnostics);
      };
      const onAbort = (): void => {
        if (settled) return;
        settled = true;
        cleanup();
        reject(new DOMException('The operation was aborted.', 'AbortError'));
      };

      const timer = setTimeout(() => {
        finish(this.collectedDiagnostics.get(uriKey) ?? []);
      }, timeoutMs);
      signal?.addEventListener('abort', onAbort, { once: true });

      let waiters = this.diagnosticWaiters.get(uriKey);
      if (waiters === undefined) {
        waiters = new Set();
        this.diagnosticWaiters.set(uriKey, waiters);
      }
      waiters.add(finish);
    });
  }

  private notify(method: string, params: unknown): void {
    this.send({ method, params });
  }

  private request(method: string, params: unknown, signal?: AbortSignal): Promise<unknown> {
    if (!this.started || this.process === undefined) {
      return Promise.reject(new Error(`LSP client is not running for request '${method}'`));
    }
    if (signal?.aborted === true) {
      return Promise.reject(new DOMException('The operation was aborted.', 'AbortError'));
    }
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      const onAbort = (): void => {
        const entry = this.pending.get(id);
        if (entry === undefined) return;
        clearTimeout(entry.timer);
        this.pending.delete(id);
        this.notify('$/cancelRequest', { id });
        reject(new DOMException('The operation was aborted.', 'AbortError'));
      };
      const timer = setTimeout(() => {
        signal?.removeEventListener('abort', onAbort);
        this.pending.delete(id);
        reject(new Error(`LSP request '${method}' timed out after ${DEFAULT_REQUEST_TIMEOUT_MS}ms`));
      }, DEFAULT_REQUEST_TIMEOUT_MS);

      signal?.addEventListener('abort', onAbort, { once: true });
      this.pending.set(id, {
        resolve: (value) => {
          signal?.removeEventListener('abort', onAbort);
          resolve(value);
        },
        reject: (error) => {
          signal?.removeEventListener('abort', onAbort);
          reject(error);
        },
        timer,
      });
      if (!this.send({ id, method, params })) {
        clearTimeout(timer);
        signal?.removeEventListener('abort', onAbort);
        this.pending.delete(id);
        reject(new Error(`Failed to send LSP request '${method}': language server stdin is closed`));
      }
    });
  }

  private send(message: Omit<JsonRpcMessage, 'jsonrpc'>): boolean {
    if (this.process === undefined) return false;
    return this.writeMessage(this.process, message);
  }

  private writeMessage(proc: JianProcess, message: Omit<JsonRpcMessage, 'jsonrpc'>): boolean {
    if (proc.stdin.destroyed || proc.stdin.writableEnded) return false;
    const payload = JSON.stringify({ jsonrpc: '2.0', ...message });
    const data = `Content-Length: ${Buffer.byteLength(payload, 'utf8')}\r\n\r\n${payload}`;
    try {
      proc.stdin.write(data);
      return true;
    } catch {
      return false;
    }
  }

  private handleProcessExit(proc: JianProcess, code: number | null): void {
    if (this.process !== proc) return;
    this.process = undefined;
    this.started = false;
    this.exited = true;
    const suffix = code === null ? '' : ` (code ${code})`;
    this.resetSessionState(`LSP language server exited unexpectedly${suffix}`);
  }

  private resetSessionState(reason: string): void {
    this.openDocuments.clear();
    this.syncedContent.clear();
    this.buffer = Buffer.alloc(0);
    this.contentLength = -1;
    for (const { reject, timer } of this.pending.values()) {
      clearTimeout(timer);
      reject(new Error(reason));
    }
    this.pending.clear();
    const pendingWaiters = Array.from(this.diagnosticWaiters.values());
    this.diagnosticWaiters.clear();
    for (const waiters of pendingWaiters) {
      for (const resolve of waiters) {
        resolve([]);
      }
    }
  }

  private processMessages(): void {
    while (true) {
      if (this.contentLength === -1) {
        const headerEnd = this.buffer.indexOf(HEADER_SEPARATOR);
        if (headerEnd === -1) return;
        const header = this.buffer.subarray(0, headerEnd).toString('ascii');
        const match = /Content-Length:\s*(\d+)/i.exec(header);
        if (match === null) {
          this.buffer = this.buffer.subarray(headerEnd + HEADER_SEPARATOR.length);
          continue;
        }
        this.contentLength = Number(match[1]);
        this.buffer = this.buffer.subarray(headerEnd + HEADER_SEPARATOR.length);
      }

      if (this.buffer.length < this.contentLength) return;
      const raw = this.buffer.subarray(0, this.contentLength).toString('utf8');
      this.buffer = this.buffer.subarray(this.contentLength);
      this.contentLength = -1;

      try {
        const message = JSON.parse(raw) as JsonRpcMessage;
        this.handleMessage(message);
      } catch {
        // Ignore malformed messages.
      }
    }
  }

  private handleMessage(message: JsonRpcMessage): void {
    if (message.id !== undefined) {
      // Server-to-client request (carries both `id` and `method`, e.g.
      // `workspace/configuration`, `client/registerCapability`,
      // `window/workDoneProgress/create`). Always respond so language servers
      // like pyright/rust-analyzer never deadlock waiting for a reply.
      if (message.method !== undefined) {
        let result: unknown = null;
        if (message.method === 'workspace/configuration') {
          const items = (message.params as { items?: unknown } | undefined)?.items;
          result = Array.isArray(items) ? items.map(() => null) : [];
        }
        this.send({ id: message.id, result });
        return;
      }
      const pending = this.pending.get(message.id);
      if (pending === undefined) return;
      clearTimeout(pending.timer);
      this.pending.delete(message.id);
      if (message.error !== undefined) {
        pending.reject(new Error(message.error.message));
      } else {
        pending.resolve(message.result);
      }
      return;
    }

    if (message.method === 'textDocument/publishDiagnostics' && message.params !== undefined) {
      const params = message.params as { uri: string; diagnostics: LspDiagnostic[] };
      const uriKey = canonicalUriKey(params.uri);
      this.collectedDiagnostics.set(uriKey, params.diagnostics);
      const waiters = this.diagnosticWaiters.get(uriKey);
      if (waiters !== undefined) {
        this.diagnosticWaiters.delete(uriKey);
        for (const resolve of waiters) {
          resolve(params.diagnostics);
        }
      }
    }
  }
}

/**
 * Normalize file URIs so `file:///E:/a.ts` and `file:///e%3A/a.ts` (as emitted
 * by TypeScript/Pyright LSP servers on Windows) share the same cache/waiter key.
 */
export function canonicalUriKey(uri: string): string {
  if (!uri.startsWith('file://')) return uri;
  let decoded = uri.slice(7);
  try {
    decoded = decodeURIComponent(decoded);
  } catch {
    // Keep raw path if percent-encoding is malformed.
  }
  if (/^\/[A-Za-z]:\//.test(decoded)) {
    return `file://${decoded.toLowerCase()}`;
  }
  return `file://${decoded}`;
}

export function pathToUri(path: string): string {
  if (path.startsWith('file://')) return path;

  const encodeSegment = (segment: string): string => encodeURIComponent(segment);
  const windowsDriveMatch = /^([A-Za-z]):[\\/]/.exec(path);
  if (windowsDriveMatch !== null) {
    const drive = windowsDriveMatch[1]!.toUpperCase();
    const rest = path
      .slice(windowsDriveMatch[0].length)
      .replaceAll('\\', '/')
      .split('/')
      .map(encodeSegment)
      .join('/');
    return `file:///${drive}:${rest.startsWith('/') ? rest : `/${rest}`}`;
  }

  const absolute = path.startsWith('/') ? path : `/${path}`;
  const encoded = absolute
    .split('/')
    .map((segment, index) => (index === 0 ? segment : encodeSegment(segment)))
    .join('/');
  return `file://${encoded}`;
}

export function uriToDisplayPath(uri: string): string {
  if (!uri.startsWith('file://')) return uri;
  const raw = uri.slice(7);
  let decoded = raw;
  try {
    decoded = decodeURIComponent(raw);
  } catch {
    // Keep raw path when percent-encoding is malformed.
  }
  if (/^\/[A-Za-z]:\//.test(decoded)) {
    return decoded.slice(1);
  }
  return decoded;
}

export function formatLocation(location: LspLocation): string {
  const uri = uriToDisplayPath(location.uri);
  const { start } = location.range;
  return `- ${uri}:${start.line + 1}:${start.character + 1}`;
}

export function formatDiagnostic(diagnostic: LspDiagnostic): string {
  const { start } = diagnostic.range;
  const severity =
    diagnostic.severity !== undefined ? SEVERITY_LABELS[diagnostic.severity - 1] ?? 'Unknown' : 'Diagnostic';
  return `- ${severity} at ${start.line + 1}:${start.character + 1}: ${diagnostic.message}`;
}
