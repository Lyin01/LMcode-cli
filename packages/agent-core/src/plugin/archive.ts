import { createWriteStream } from 'node:fs';
import { chmod, mkdir, readdir, stat } from 'node:fs/promises';
import path from 'node:path';
import { Transform } from 'node:stream';
import { pipeline } from 'node:stream/promises';
import { type Entry, fromBuffer as yauzlFromBuffer } from 'yauzl';

const DOWNLOAD_TIMEOUT_MS = 10 * 60 * 1000;
const MAX_ZIP_DOWNLOAD_BYTES = 100 * 1024 * 1024;
const MAX_ZIP_ENTRIES = 5_000;
const MAX_ZIP_UNCOMPRESSED_BYTES = 250 * 1024 * 1024;

export async function downloadZip(url: string, signal?: AbortSignal): Promise<Buffer> {
  // Combine rather than substitute: the old `signal ?? timeout` form silently
  // dropped the 10-minute cap whenever a caller passed its own signal, letting
  // a hung download block that caller forever.
  const timeoutSignal = AbortSignal.timeout(DOWNLOAD_TIMEOUT_MS);
  const effectiveSignal =
    signal === undefined ? timeoutSignal : AbortSignal.any([signal, timeoutSignal]);
  const resp = await fetch(url, { signal: effectiveSignal });
  if (!resp.ok) {
    throw new Error(`Failed to download zip: HTTP ${resp.status} ${resp.statusText}`);
  }
  const contentLength = Number.parseInt(resp.headers.get('content-length') ?? '', 10);
  if (Number.isFinite(contentLength) && contentLength > MAX_ZIP_DOWNLOAD_BYTES) {
    throw new Error(`Plugin archive exceeds ${String(MAX_ZIP_DOWNLOAD_BYTES)} byte limit`);
  }
  const buf = Buffer.from(await resp.arrayBuffer());
  if (buf.byteLength > MAX_ZIP_DOWNLOAD_BYTES) {
    throw new Error(`Plugin archive exceeds ${String(MAX_ZIP_DOWNLOAD_BYTES)} byte limit`);
  }
  return buf;
}

export async function extractZip(buffer: Buffer, destDir: string): Promise<string> {
  await mkdir(destDir, { recursive: true });
  const destDirResolved = path.resolve(destDir);
  let settled = false;
  let entryCount = 0;
  let totalUncompressedBytes = 0;

  await new Promise<void>((resolve, reject) => {
    yauzlFromBuffer(buffer, { lazyEntries: true }, (openErr, zipfile) => {
      if (openErr !== null || zipfile === undefined) {
        reject(new Error(`Failed to open zip: ${openErr?.message ?? 'unknown error'}`));
        return;
      }

      const fail = (error: Error): void => {
        if (!settled) {
          settled = true;
          reject(error);
        }
        zipfile.close();
      };

      const onEntry = (entry: Entry): void => {
        entryCount += 1;
        if (entryCount > MAX_ZIP_ENTRIES) {
          fail(new Error(`Plugin archive exceeds maximum ${String(MAX_ZIP_ENTRIES)} entries`));
          return;
        }
        totalUncompressedBytes += entry.uncompressedSize;
        if (totalUncompressedBytes > MAX_ZIP_UNCOMPRESSED_BYTES) {
          fail(
            new Error(
              `Plugin archive exceeds maximum ${String(MAX_ZIP_UNCOMPRESSED_BYTES)} uncompressed bytes`,
            ),
          );
          return;
        }

        const fileName = entry.fileName;
        const destPath = path.resolve(destDir, fileName);

        if (destPath !== destDirResolved && !destPath.startsWith(destDirResolved + path.sep)) {
          fail(new Error(`Path traversal detected in zip entry: ${fileName}`));
          return;
        }

        if (fileName.endsWith('/')) {
          mkdir(destPath, { recursive: true })
            .then(() => {
              zipfile.readEntry();
            })
            .catch((error) => {
              fail(error instanceof Error ? error : new Error(String(error)));
            });
          return;
        }

        zipfile.openReadStream(entry, (streamErr, stream) => {
          if (streamErr !== null || stream === undefined) {
            fail(
              new Error(
                `Failed to read ${fileName} from archive: ${streamErr?.message ?? 'unknown error'}`,
              ),
            );
            return;
          }

          let streamedEntryBytes = 0;
          const byteLimiter = new Transform({
            transform(chunk: Buffer, _encoding, callback) {
              streamedEntryBytes += chunk.byteLength;
              if (streamedEntryBytes > MAX_ZIP_UNCOMPRESSED_BYTES) {
                callback(
                  new Error(
                    `Plugin archive entry "${fileName}" exceeds uncompressed size limit`,
                  ),
                );
                return;
              }
              callback(null, chunk);
            },
          });

          mkdir(path.dirname(destPath), { recursive: true })
            .then(() => pipeline(stream, byteLimiter, createWriteStream(destPath)))
            .then(() => restoreFilePermissions(destPath, entry))
            .then(() => {
              zipfile.readEntry();
            })
            .catch((error) => {
              fail(error instanceof Error ? error : new Error(String(error)));
            });
        });
      };

      zipfile.on('entry', onEntry);
      zipfile.on('end', () => {
        if (!settled) {
          settled = true;
          resolve();
        }
      });
      zipfile.on('error', (err: Error) => {
        if (!settled) {
          settled = true;
          reject(err);
        }
      });
      zipfile.readEntry();
    });
  });

  return detectPluginRoot(destDir);
}

async function restoreFilePermissions(destPath: string, entry: Entry): Promise<void> {
  const mode = entry.externalFileAttributes >>> 16;
  if (mode === 0) return;
  const permissions = mode & 0o777;
  if (permissions === 0) return;
  await chmod(destPath, permissions);
}

async function detectPluginRoot(dir: string): Promise<string> {
  if (await hasManifest(dir)) return dir;

  const entries = await readdir(dir, { withFileTypes: true });
  const childDirs = entries.filter((entry) => entry.isDirectory());
  const childDir = childDirs.length === 1 ? childDirs[0] : undefined;
  if (childDir !== undefined) {
    const child = path.join(dir, childDir.name);
    if (await hasManifest(child)) return child;
  }

  return dir;
}

async function hasManifest(dir: string): Promise<boolean> {
  const rootManifest = path.join(dir, 'lmcode.plugin.json');
  const dirManifest = path.join(dir, '.lmcode-plugin', 'plugin.json');
  const claudeDirManifest = path.join(dir, '.claude-plugin', 'plugin.json');
  const skillMd = path.join(dir, 'SKILL.md');
  return (await isFile(rootManifest))
    || (await isFile(dirManifest))
    || (await isFile(claudeDirManifest))
    || (await isFile(skillMd));
}

async function isFile(p: string): Promise<boolean> {
  try {
    return (await stat(p)).isFile();
  } catch {
    return false;
  }
}
