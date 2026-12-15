/**
 * Read media from the system clipboard with graceful platform fallbacks.
 *
 * lmcode-core's LLM pipeline only accepts PNG/JPEG/GIF/WebP, and the
 * clipboard sources we query already emit those formats on supported
 * platforms — so we deliberately do not include a BMP→PNG converter.
 *
 * Lookup order:
 *   macOS file clipboard       -> osascript/AppKit file URLs
 *   macOS / Windows            -> native `@mariozechner/clipboard`
 *   Linux Wayland              -> wl-paste
 *   Linux X11                  -> xclip
 *   WSL (image not on Linux cb) -> PowerShell fallback via wslpath
 *
 * Returns `null` when no supported media is available, the format isn't
 * supported, or every fallback fails.
 */

import {
  DEFAULT_DOCUMENT_TEXT_BUDGET_BYTES,
  DOCUMENT_ATTACHMENT_LIMIT_BYTES,
  detectDocumentFormat,
  extractDocumentText,
  type DocumentSourceFormat,
} from '@lmcode-cli/lmcode-sdk';
import { spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import {
  closeSync,
  openSync,
  readFileSync,
  readSync,
  realpathSync,
  statSync,
  unlinkSync,
} from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { basename, extname, isAbsolute, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import { parseImageMeta } from '#/utils/image/image-mime';

import { clipboard, type ClipboardModule } from './clipboard-native';

export interface ClipboardImage {
  kind: 'image';
  bytes: Uint8Array;
  mimeType: string;
}

export interface ClipboardVideo {
  kind: 'video';
  mimeType: string;
  filename: string;
  sourcePath: string;
}

export interface ClipboardDocument {
  kind: 'document';
  sourceFormat: DocumentSourceFormat;
  filename: string;
  sourcePath: string;
  content: string;
  sizeBytes: number;
  truncated: boolean;
}

export type ClipboardMedia = ClipboardImage | ClipboardVideo | ClipboardDocument;

export class ClipboardMediaError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'ClipboardMediaError';
  }
}

type RunCommandOptions = { timeoutMs?: number; env?: NodeJS.ProcessEnv };
type RunCommand = (
  command: string,
  args: string[],
  options?: RunCommandOptions,
) => { stdout: Buffer; ok: boolean };

const SUPPORTED_IMAGE_MIME_TYPES = ['image/png', 'image/jpeg', 'image/webp', 'image/gif'] as const;
const MAX_VIDEO_BYTES = 100 * 1024 * 1024;

const VIDEO_MIME_BY_SUFFIX: Readonly<Record<string, string>> = Object.freeze({
  '.mp4': 'video/mp4',
  '.mpg': 'video/mpeg',
  '.mpeg': 'video/mpeg',
  '.mkv': 'video/x-matroska',
  '.avi': 'video/x-msvideo',
  '.mov': 'video/quicktime',
  '.ogv': 'video/ogg',
  '.wmv': 'video/x-ms-wmv',
  '.webm': 'video/webm',
  '.m4v': 'video/x-m4v',
  '.flv': 'video/x-flv',
  '.3gp': 'video/3gpp',
  '.3g2': 'video/3gpp2',
});

const DEFAULT_LIST_TIMEOUT_MS = 1000;
const DEFAULT_READ_TIMEOUT_MS = 3000;
const DEFAULT_POWERSHELL_TIMEOUT_MS = 5000;
const DEFAULT_MAX_BUFFER_BYTES = 50 * 1024 * 1024;

const MACOS_FILE_PATH_SCRIPT = String.raw`
ObjC.import('AppKit');
ObjC.import('Foundation');

const out = [];
const pb = $.NSPasteboard.generalPasteboard;
if (String(pb) !== '[id nil]') {
  try {
    const options = $.NSMutableDictionary.dictionary;
    options.setObjectForKey($.NSNumber.numberWithBool(true), $.NSPasteboardURLReadingFileURLsOnlyKey);
    const urls = pb.readObjectsForClassesOptions([$.NSURL], options);
    const count = urls ? urls.count : 0;
    for (let i = 0; i < count; i++) {
      const value = urls.objectAtIndex(i).path;
      const path = value ? ObjC.unwrap(value) : '';
      if (path) out.push(path);
    }
  } catch (error) {}

  if (out.length === 0) {
    try {
      const files = ObjC.deepUnwrap(pb.propertyListForType('NSFilenamesPboardType'));
      if (Array.isArray(files)) {
        for (const path of files) {
          if (path) out.push(String(path));
        }
      } else if (files) {
        out.push(String(files));
      }
    } catch (error) {}
  }
}
out.join('\n');
`.trim();

function isWaylandSession(env: NodeJS.ProcessEnv): boolean {
  return Boolean(env['WAYLAND_DISPLAY']) || env['XDG_SESSION_TYPE'] === 'wayland';
}

function isWSL(env: NodeJS.ProcessEnv): boolean {
  if (env['WSL_DISTRO_NAME'] !== undefined || env['WSLENV'] !== undefined) return true;
  try {
    return /microsoft|wsl/i.test(readFileSync('/proc/version', 'utf-8'));
  } catch {
    return false;
  }
}

function baseMimeType(raw: string): string {
  return raw.split(';')[0]?.trim().toLowerCase() ?? raw.toLowerCase();
}

function isSupportedImageMimeType(mime: string): boolean {
  const base = baseMimeType(mime);
  return (SUPPORTED_IMAGE_MIME_TYPES as readonly string[]).includes(base);
}

function selectPreferredImageMimeType(candidates: string[]): string | null {
  const normalized = candidates
    .map((t) => t.trim())
    .filter((t) => t.length > 0)
    .map((raw) => ({ raw, base: baseMimeType(raw) }));

  for (const preferred of SUPPORTED_IMAGE_MIME_TYPES) {
    const match = normalized.find((t) => t.base === preferred);
    if (match !== undefined) return match.raw;
  }
  const anyImage = normalized.find((t) => t.base.startsWith('image/'));
  return anyImage?.raw ?? null;
}

function videoMimeFromPath(path: string): string | null {
  const dot = path.lastIndexOf('.');
  if (dot < 0) return null;
  const suffix = path.slice(dot).toLowerCase();
  return VIDEO_MIME_BY_SUFFIX[suffix] ?? null;
}

function normalizeRawClipboardPath(rawLine: string): string {
  let line = rawLine.trim();
  if (line.length === 0 || line.startsWith('#')) return '';
  if (
    line.length >= 2 &&
    ((line.startsWith('"') && line.endsWith('"')) ||
      (line.startsWith("'") && line.endsWith("'")))
  ) {
    line = line.slice(1, -1).trim();
  }
  if (line.startsWith('file://')) {
    try {
      return fileURLToPath(line);
    } catch {
      return '';
    }
  }
  // Terminals (macOS/Linux drag-and-drop) escape spaces & shell punctuation with `\`.
  if (process.platform !== 'win32' && !line.includes('://') && line.includes('\\')) {
    line = line.replace(/\\([ ()[\]{}'"&;!#$@+,~])/g, '$1');
  }
  return line;
}

export function parseClipboardPaths(text: string): string[] {
  return splitClipboardPathLines(text)
    .map(normalizeRawClipboardPath)
    .filter((line) => line.length > 0 && isAbsolute(line));
}

function splitClipboardPathLines(text: string): string[] {
  const lines: string[] = [];
  let start = 0;
  for (let i = 0; i < text.length; i += 1) {
    const char = text[i];
    if (char === '\r' || char === '\n' || text.codePointAt(i) === 0) {
      lines.push(text.slice(start, i));
      start = i + 1;
    }
  }
  lines.push(text.slice(start));
  return lines;
}

const MAX_CLIPBOARD_IMAGE_BYTES = 20 * 1024 * 1024;
const IMAGE_SNIFF_HEADER_BYTES = 16;
const SENSITIVE_HOME_DIRS = ['.ssh', '.gnupg', '.aws', '.azure', '.kube', '.docker'];
const SENSITIVE_EXTENSIONS = new Set(['.pem', '.key', '.p12', '.pfx', '.kdbx']);
const SENSITIVE_BASENAMES = new Set(['.netrc', '.npmrc', '.pypirc', '.git-credentials']);

function isUnsafeRemoteOrUncPath(filePath: string): boolean {
  if (/^\\\\(?![?.]\\)/.test(filePath) || /^\/\/(?!\/)/.test(filePath)) return true;
  if (/^\\\\\?\\unc\\/i.test(filePath)) return true;
  return false;
}

function hasWindowsAdsSuffix(filePath: string): boolean {
  if (process.platform !== 'win32') return false;
  const stripped = filePath.replace(/^\\\\\?\\(?=[a-z]:)/i, '');
  const rest = /^[a-z]:/i.test(stripped) ? stripped.slice(2) : stripped;
  return rest.includes(':');
}

function isSensitivePath(filePath: string): boolean {
  const resolved = resolve(filePath.replace(/^\\\\\?\\(?=[a-z]:)/i, ''));
  const target = process.platform === 'win32' ? resolved.toLowerCase() : resolved;
  const home = process.platform === 'win32' ? resolve(homedir()).toLowerCase() : resolve(homedir());
  const base = basename(target).replace(/[. ]+$/, '').toLowerCase();
  if (base === '.env' || base.startsWith('.env.') || SENSITIVE_BASENAMES.has(base)) return true;
  if (SENSITIVE_EXTENSIONS.has(extname(base))) return true;
  if (base.includes('cookie')) return true;
  const lmcodeRoot = join(home, '.lmcode');
  if (target === lmcodeRoot || target.startsWith(`${lmcodeRoot}${process.platform === 'win32' ? '\\' : '/'}`)) {
    if (
      base === 'device_id' ||
      base.startsWith('config.toml') ||
      base === 'mcp.json' ||
      base === 'remote-config.json'
    ) {
      return true;
    }
  }
  const sep = process.platform === 'win32' ? '\\' : '/';
  for (const dir of SENSITIVE_HOME_DIRS) {
    if (target.startsWith(`${join(home, dir)}${sep}`)) return true;
  }
  return false;
}

function resolveSafeAttachmentPath(filePath: string): { realPath: string; size: number } | null {
  if (
    filePath.length === 0 ||
    filePath.includes('\0') ||
    isUnsafeRemoteOrUncPath(filePath) ||
    hasWindowsAdsSuffix(filePath) ||
    isSensitivePath(filePath)
  ) {
    return null;
  }
  let realPath: string;
  let size: number;
  try {
    realPath = realpathSync(filePath);
    if (
      isUnsafeRemoteOrUncPath(realPath) ||
      hasWindowsAdsSuffix(realPath) ||
      isSensitivePath(realPath)
    ) {
      return null;
    }
    const st = statSync(realPath);
    if (!st.isFile()) return null;
    size = st.size;
  } catch {
    return null;
  }
  return { realPath, size };
}

function readFileHeaderBytes(filePath: string, maxBytes: number): Buffer | null {
  let fd: number | undefined;
  try {
    fd = openSync(filePath, 'r');
    const buf = Buffer.alloc(maxBytes);
    const n = readSync(fd, buf, 0, buf.length, 0);
    return buf.subarray(0, n);
  } catch {
    return null;
  } finally {
    if (fd !== undefined) {
      try {
        closeSync(fd);
      } catch {
        /* ignore */
      }
    }
  }
}

/**
 * Fast 12-byte magic signature sniff so real-world EXIF JPEGs (whose SOF0
 * dimension marker often sits past 64 KB) are not prematurely rejected before
 * reading the full file.
 */
function hasSupportedImageMagic(header: Uint8Array): boolean {
  if (
    header.length >= 8 &&
    header[0] === 0x89 &&
    header[1] === 0x50 &&
    header[2] === 0x4e &&
    header[3] === 0x47 &&
    header[4] === 0x0d &&
    header[5] === 0x0a &&
    header[6] === 0x1a &&
    header[7] === 0x0a
  ) {
    return true;
  }
  if (header.length >= 3 && header[0] === 0xff && header[1] === 0xd8 && header[2] === 0xff) {
    return true;
  }
  if (
    header.length >= 6 &&
    header[0] === 0x47 &&
    header[1] === 0x49 &&
    header[2] === 0x46 &&
    header[3] === 0x38 &&
    (header[4] === 0x37 || header[4] === 0x39) &&
    header[5] === 0x61
  ) {
    return true;
  }
  if (
    header.length >= 12 &&
    header[0] === 0x52 &&
    header[1] === 0x49 &&
    header[2] === 0x46 &&
    header[3] === 0x46 &&
    header[8] === 0x57 &&
    header[9] === 0x45 &&
    header[10] === 0x42 &&
    header[11] === 0x50
  ) {
    return true;
  }
  return false;
}

function readImagePath(path: string): ClipboardImage | null {
  const safe = resolveSafeAttachmentPath(path);
  if (safe === null || safe.size === 0 || safe.size > MAX_CLIPBOARD_IMAGE_BYTES) return null;

  const headerBytes = readFileHeaderBytes(
    safe.realPath,
    Math.min(IMAGE_SNIFF_HEADER_BYTES, safe.size),
  );
  if (headerBytes === null || !hasSupportedImageMagic(headerBytes)) return null;

  let bytes: Buffer;
  try {
    bytes = readFileSync(safe.realPath);
  } catch {
    return null;
  }
  if (bytes.length === 0 || bytes.length > MAX_CLIPBOARD_IMAGE_BYTES) return null;

  const meta = parseImageMeta(bytes);
  if (meta === null) return null;
  return { kind: 'image', bytes: new Uint8Array(bytes), mimeType: meta.mime };
}

function readVideoPath(path: string): ClipboardVideo | null {
  const mimeType = videoMimeFromPath(path);
  if (mimeType === null) return null;
  const safe = resolveSafeAttachmentPath(path);
  if (safe === null) return null;
  if (safe.size > MAX_VIDEO_BYTES) {
    throw new ClipboardMediaError(
      `视频大小为 ${(safe.size / 1024 / 1024).toFixed(1)} MB；最大支持 100 MB。`,
    );
  }
  return {
    kind: 'video',
    mimeType,
    filename: basename(safe.realPath),
    sourcePath: safe.realPath,
  };
}

async function readDocumentPath(path: string): Promise<ClipboardDocument | null> {
  const safe = resolveSafeAttachmentPath(path);
  if (safe === null || safe.size === 0) return null;
  const header = readFileHeaderBytes(safe.realPath, Math.min(16, safe.size));
  if (header === null) return null;
  const detected = detectDocumentFormat(basename(safe.realPath), header);
  if (detected === null) return null;
  if (detected.kind === 'legacy') {
    throw new ClipboardMediaError(
      '暂不支持旧版 Office 二进制格式（.doc / .xls / .ppt），请另存为 .docx / .xlsx 后重试',
    );
  }
  if (detected.kind === 'mismatch') {
    throw new ClipboardMediaError('文件内容与扩展名不一致，无法识别为文档');
  }
  if (safe.size > DOCUMENT_ATTACHMENT_LIMIT_BYTES) {
    throw new ClipboardMediaError(
      `文档超过 ${String(DOCUMENT_ATTACHMENT_LIMIT_BYTES / (1024 * 1024))} MB 限制`,
    );
  }
  try {
    const extracted = await extractDocumentText(
      safe.realPath,
      detected.format,
      DEFAULT_DOCUMENT_TEXT_BUDGET_BYTES,
    );
    return {
      kind: 'document',
      sourceFormat: detected.format,
      filename: basename(safe.realPath),
      sourcePath: safe.realPath,
      content: extracted.content,
      sizeBytes: safe.size,
      truncated: extracted.truncated,
    };
  } catch (error) {
    throw new ClipboardMediaError(
      error instanceof Error ? error.message : '无法解析该文档',
    );
  }
}

async function readMediaPath(path: string): Promise<ClipboardMedia | null> {
  // Video files are never opened as images.
  const video = readVideoPath(path);
  if (video !== null) return video;
  const image = readImagePath(path);
  if (image !== null) return image;
  return await readDocumentPath(path);
}

async function readMediaFromPaths(paths: readonly string[]): Promise<ClipboardMedia | null> {
  for (const path of paths) {
    const media = await readMediaPath(path);
    if (media !== null) return media;
  }
  return null;
}

async function readMediaFromText(text: string): Promise<ClipboardMedia | null> {
  return await readMediaFromPaths(parseClipboardPaths(text));
}

/**
 * Inspect bracketed-paste / drag-and-drop text. If every non-empty line is an
 * existing local image, video, or Office/PDF document path, read and return all
 * attachments so the TUI can insert placeholders instead of raw file paths.
 * Returns `null` for ordinary text pastes.
 */
export async function readAttachmentsFromPastedText(
  text: string,
): Promise<ClipboardMedia[] | null> {
  const nonEmptyLines = splitClipboardPathLines(text)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  if (nonEmptyLines.length === 0 || nonEmptyLines.length > 8) return null;

  const paths = nonEmptyLines.map(normalizeRawClipboardPath);
  if (paths.some((p) => p.length === 0 || !isAbsolute(p))) return null;

  const results: ClipboardMedia[] = [];
  for (const p of paths) {
    const media = await readMediaPath(p);
    if (media === null) return null;
    results.push(media);
  }
  return results.length > 0 ? results : null;
}

function runCommand(
  command: string,
  args: string[],
  options?: RunCommandOptions,
): { stdout: Buffer; ok: boolean } {
  const result = spawnSync(command, args, {
    timeout: options?.timeoutMs ?? DEFAULT_READ_TIMEOUT_MS,
    maxBuffer: DEFAULT_MAX_BUFFER_BYTES,
    env: options?.env,
    windowsHide: true,
  });
  if (result.error !== undefined || result.status !== 0) {
    return { ok: false, stdout: Buffer.alloc(0) };
  }
  const stdout = Buffer.isBuffer(result.stdout) ? result.stdout : Buffer.from(result.stdout ?? '');
  return { ok: true, stdout };
}

function parseTargetList(output: Buffer): string[] {
  return output
    .toString('utf-8')
    .split(/\r?\n/)
    .map((t) => t.trim())
    .filter((t) => t.length > 0);
}

async function readClipboardFileMediaViaWlPaste(): Promise<ClipboardMedia | null> {
  const list = runCommand('wl-paste', ['--list-types'], {
    timeoutMs: DEFAULT_LIST_TIMEOUT_MS,
  });
  if (!list.ok) return null;

  const types = parseTargetList(list.stdout);
  const uriType = types.find((t) => baseMimeType(t) === 'text/uri-list');
  if (uriType === undefined) return null;

  const uris = runCommand('wl-paste', ['--type', uriType, '--no-newline']);
  return uris.ok ? await readMediaFromText(uris.stdout.toString('utf-8')) : null;
}

function readClipboardImageViaWlPaste(): ClipboardImage | null {
  const list = runCommand('wl-paste', ['--list-types'], {
    timeoutMs: DEFAULT_LIST_TIMEOUT_MS,
  });
  if (!list.ok) return null;

  const selected = selectPreferredImageMimeType(parseTargetList(list.stdout));
  if (selected === null) return null;

  const data = runCommand('wl-paste', ['--type', selected, '--no-newline']);
  if (!data.ok || data.stdout.length === 0) return null;
  return { kind: 'image', bytes: data.stdout, mimeType: baseMimeType(selected) };
}

async function readClipboardFileMediaViaXclip(): Promise<ClipboardMedia | null> {
  const targets = runCommand('xclip', ['-selection', 'clipboard', '-t', 'TARGETS', '-o'], {
    timeoutMs: DEFAULT_LIST_TIMEOUT_MS,
  });
  if (!targets.ok) return null;

  const candidates = parseTargetList(targets.stdout);
  const uriType = candidates.find((t) => baseMimeType(t) === 'text/uri-list');
  if (uriType === undefined) return null;

  const uris = runCommand('xclip', ['-selection', 'clipboard', '-t', uriType, '-o']);
  return uris.ok ? await readMediaFromText(uris.stdout.toString('utf-8')) : null;
}

function readClipboardImageViaXclip(): ClipboardImage | null {
  const targets = runCommand('xclip', ['-selection', 'clipboard', '-t', 'TARGETS', '-o'], {
    timeoutMs: DEFAULT_LIST_TIMEOUT_MS,
  });

  const candidates = targets.ok ? parseTargetList(targets.stdout) : [];
  const preferred = candidates.length > 0 ? selectPreferredImageMimeType(candidates) : null;
  const tryTypes =
    preferred !== null
      ? [preferred, ...SUPPORTED_IMAGE_MIME_TYPES]
      : [...SUPPORTED_IMAGE_MIME_TYPES];

  for (const mime of tryTypes) {
    const data = runCommand('xclip', ['-selection', 'clipboard', '-t', mime, '-o']);
    if (data.ok && data.stdout.length > 0) {
      return { kind: 'image', bytes: data.stdout, mimeType: baseMimeType(mime) };
    }
  }
  return null;
}

/**
 * Windows clipboard images (Win+Shift+S) don't bridge into the WSL
 * Linux clipboard. PowerShell reaches the Windows clipboard directly;
 * we round-trip via a temp PNG because binary stdout is unreliable
 * across the WSL interop boundary.
 */
function readClipboardImageViaPowerShell(): ClipboardImage | null {
  const tmpFile = join(tmpdir(), `lmcode-wsl-clip-${randomUUID()}.png`);
  try {
    const winPathResult = runCommand('wslpath', ['-w', tmpFile], {
      timeoutMs: DEFAULT_LIST_TIMEOUT_MS,
    });
    if (!winPathResult.ok) return null;
    const winPath = winPathResult.stdout.toString('utf-8').trim();
    if (winPath.length === 0) return null;

    const psScript = [
      'Add-Type -AssemblyName System.Windows.Forms',
      'Add-Type -AssemblyName System.Drawing',
      '$path = $env:LMCODE_WSL_CLIPBOARD_IMAGE_PATH',
      '$img = [System.Windows.Forms.Clipboard]::GetImage()',
      "if ($img) { $img.Save($path, [System.Drawing.Imaging.ImageFormat]::Png); Write-Output 'ok' } else { Write-Output 'empty' }",
    ].join('; ');

    const result = runCommand('powershell.exe', ['-NoProfile', '-Command', psScript], {
      timeoutMs: DEFAULT_POWERSHELL_TIMEOUT_MS,
      env: { ...process.env, LMCODE_WSL_CLIPBOARD_IMAGE_PATH: winPath },
    });
    if (!result.ok) return null;
    if (result.stdout.toString('utf-8').trim() !== 'ok') return null;

    const bytes = readFileSync(tmpFile);
    if (bytes.length === 0) return null;
    return { kind: 'image', bytes: new Uint8Array(bytes), mimeType: 'image/png' };
  } catch {
    return null;
  } finally {
    try {
      unlinkSync(tmpFile);
    } catch {
      // ignore cleanup errors
    }
  }
}

function readClipboardFilePathsViaWindows(run: RunCommand): string[] {
  const script = [
    '$OutputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)',
    'Add-Type -AssemblyName System.Windows.Forms',
    '$files = [System.Windows.Forms.Clipboard]::GetFileDropList()',
    'if ($files) { $files | ForEach-Object { Write-Output $_ } }',
  ].join('; ');
  const result = run('powershell.exe', ['-NoProfile', '-NonInteractive', '-STA', '-Command', script], {
    timeoutMs: 2500,
  });
  if (!result.ok || result.stdout.length === 0) return [];
  return parseClipboardPaths(result.stdout.toString('utf-8'));
}

function readClipboardImageViaWindowsPowerShell(run: RunCommand): ClipboardImage | null {
  const tmpFile = join(tmpdir(), `lmcode-win-clip-${randomUUID()}.png`);
  try {
    const script = [
      'Add-Type -AssemblyName System.Windows.Forms',
      'Add-Type -AssemblyName System.Drawing',
      '$path = $env:LMCODE_WIN_CLIPBOARD_IMAGE_PATH',
      '$img = [System.Windows.Forms.Clipboard]::GetImage()',
      "if ($img) { $img.Save($path, [System.Drawing.Imaging.ImageFormat]::Png); Write-Output 'ok' } else { Write-Output 'empty' }",
    ].join('; ');
    const result = run('powershell.exe', ['-NoProfile', '-NonInteractive', '-STA', '-Command', script], {
      timeoutMs: DEFAULT_POWERSHELL_TIMEOUT_MS,
      env: { ...process.env, LMCODE_WIN_CLIPBOARD_IMAGE_PATH: tmpFile },
    });
    if (!result.ok || result.stdout.toString('utf-8').trim() !== 'ok') return null;
    const bytes = readFileSync(tmpFile);
    if (bytes.length === 0) return null;
    return { kind: 'image', bytes: new Uint8Array(bytes), mimeType: 'image/png' };
  } catch {
    return null;
  } finally {
    try {
      unlinkSync(tmpFile);
    } catch {
      // ignore cleanup errors
    }
  }
}

function readClipboardFilePathsViaMacOs(run: RunCommand): string[] {
  const result = run('osascript', ['-l', 'JavaScript', '-e', MACOS_FILE_PATH_SCRIPT], {
    timeoutMs: DEFAULT_LIST_TIMEOUT_MS,
  });
  if (!result.ok || result.stdout.length === 0) return [];
  return parseClipboardPaths(result.stdout.toString('utf-8'));
}

function isFileLikeNativeFormat(format: string): boolean {
  const f = format.toLowerCase();
  const base = baseMimeType(format);
  return (
    f.includes('file-url') ||
    f.includes('file url') ||
    f.includes('nsfilenames') ||
    f.includes('com.apple.finder') ||
    base === 'text/uri-list' ||
    base === 'public.url'
  );
}

function safeAvailableFormats(clip: ClipboardModule | null): string[] {
  if (clip?.availableFormats === undefined) return [];
  try {
    return clip.availableFormats();
  } catch {
    return [];
  }
}

async function readClipboardFileMediaViaNativeText(
  clip: ClipboardModule | null,
): Promise<{ media: ClipboardMedia | null; lookedFileLike: boolean }> {
  if (clip === null) return { media: null, lookedFileLike: false };

  const formats = safeAvailableFormats(clip);
  const lookedFileLike = formats.some(isFileLikeNativeFormat);
  if (!lookedFileLike || clip.getText === undefined) {
    return { media: null, lookedFileLike };
  }

  try {
    return { media: await readMediaFromText(await clip.getText()), lookedFileLike };
  } catch (error) {
    if (error instanceof ClipboardMediaError) throw error;
    return { media: null, lookedFileLike };
  }
}

async function readClipboardImageViaNative(
  clip: ClipboardModule | null = clipboard,
): Promise<ClipboardImage | null> {
  if (clip === null) return null;

  let hasImage = false;
  try {
    hasImage = clip.hasImage();
  } catch {
    return null;
  }
  if (!hasImage) return null;

  try {
    const data = await clip.getImageBinary();
    if (data.length === 0) return null;
    return { kind: 'image', bytes: Uint8Array.from(data), mimeType: 'image/png' };
  } catch {
    return null;
  }
}

export async function readClipboardMedia(options?: {
  env?: NodeJS.ProcessEnv;
  platform?: NodeJS.Platform;
  clipboard?: ClipboardModule | null;
  runCommand?: RunCommand;
}): Promise<ClipboardMedia | null> {
  const env = options?.env ?? process.env;
  const platform = options?.platform ?? process.platform;
  const clip = options?.clipboard ?? clipboard;
  const run = options?.runCommand ?? runCommand;

  // Termux on Android has no desktop clipboard; skip early rather than
  // churn through every fallback.
  if (env['TERMUX_VERSION'] !== undefined) return null;

  let image: ClipboardImage | null = null;
  if (platform === 'linux') {
    const wayland = isWaylandSession(env);
    const wsl = isWSL(env);

    if (wayland || wsl) {
      const fileMedia =
        (await readClipboardFileMediaViaWlPaste()) ?? (await readClipboardFileMediaViaXclip());
      if (fileMedia !== null) return fileMedia;
      image = readClipboardImageViaWlPaste() ?? readClipboardImageViaXclip();
    }
    if (image === null && wsl) {
      image = readClipboardImageViaPowerShell();
    }
    if (image === null && !wayland) {
      const nativeFileMedia = await readClipboardFileMediaViaNativeText(clip);
      if (nativeFileMedia.media !== null) return nativeFileMedia.media;
      if (nativeFileMedia.lookedFileLike) return null;
      image = await readClipboardImageViaNative(clip);
    }
  } else {
    if (platform === 'darwin') {
      const fileMedia = await readMediaFromPaths(readClipboardFilePathsViaMacOs(run));
      if (fileMedia !== null) return fileMedia;
    } else if (platform === 'win32') {
      const fileMedia = await readMediaFromPaths(readClipboardFilePathsViaWindows(run));
      if (fileMedia !== null) return fileMedia;
    }

    const nativeFileMedia = await readClipboardFileMediaViaNativeText(clip);
    if (nativeFileMedia.media !== null) return nativeFileMedia.media;

    // Finder exposes file icons/thumbnails as image data. If the clipboard
    // looks file-like but we could not read a real file path, do not consume
    // that icon as an image attachment.
    if (platform === 'darwin' && nativeFileMedia.lookedFileLike) {
      return null;
    }

    image = await readClipboardImageViaNative(clip);
    if (image === null && platform === 'win32') {
      image = readClipboardImageViaWindowsPowerShell(run);
    }
  }

  if (image === null) return null;
  if (!isSupportedImageMimeType(image.mimeType)) return null;
  return image;
}
