import { randomBytes } from 'node:crypto';
import { createWriteStream } from 'node:fs';
import { lstat, mkdir, readdir, rename, unlink } from 'node:fs/promises';
import { dirname, join, relative, resolve } from 'pathe';
import type { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';

import type { ExportSessionManifest } from '#/rpc/core-api';
import { ZipFile } from 'yazl';

export async function collectFilesRecursive(root: string): Promise<string[]> {
  try {
    const entries = await readdir(root, { recursive: true, withFileTypes: true });
    return entries
      .filter((entry) => entry.isFile())
      .map((entry) => join(entry.parentPath, entry.name))
      .toSorted((a, b) => a.localeCompare(b));
  } catch {
    return [];
  }
}

export type ExtraZipEntry =
  | {
      /** Absolute path on disk. */
      readonly source: string;
      /** zip-relative target path. */
      readonly target: string;
    }
  | {
      readonly data: Buffer;
      /** zip-relative target path. */
      readonly target: string;
    };

async function isRegularFileNoFollow(filePath: string): Promise<boolean> {
  try {
    const stat = await lstat(filePath);
    return stat.isFile() && !stat.isSymbolicLink();
  } catch {
    return false;
  }
}

async function assertOutputNotSymlink(outputPath: string): Promise<void> {
  try {
    const stat = await lstat(outputPath);
    if (stat.isSymbolicLink()) {
      throw new Error(`Refusing to overwrite symlink at export path: ${outputPath}`);
    }
    if (stat.isDirectory()) {
      throw new Error(`Export output path is a directory: ${outputPath}`);
    }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return;
    throw error;
  }
}

export async function writeExportZip(args: {
  readonly outputPath: string;
  readonly manifest: ExportSessionManifest;
  readonly sessionDir: string;
  readonly sessionFiles: readonly string[];
  readonly extraEntries?: readonly ExtraZipEntry[];
}): Promise<readonly string[]> {
  const resolvedOutput = resolve(args.outputPath);
  const outDir = dirname(resolvedOutput);
  await mkdir(outDir, { recursive: true });
  await assertOutputNotSymlink(resolvedOutput);

  const entries: string[] = ['manifest.json'];
  const seenTargets = new Set<string>(entries);
  const zip = new ZipFile();
  zip.addBuffer(Buffer.from(JSON.stringify(args.manifest, null, 2), 'utf-8'), 'manifest.json');

  for (const abs of args.sessionFiles) {
    const resolvedAbs = resolve(abs);
    if (resolvedAbs === resolvedOutput) continue;
    const rel = relative(args.sessionDir, abs).split(/[\\/]/).join('/');
    if (rel.length === 0 || rel.startsWith('../') || rel === '..' || seenTargets.has(rel)) {
      continue;
    }
    if (!(await isRegularFileNoFollow(resolvedAbs))) continue;
    zip.addFile(resolvedAbs, rel);
    entries.push(rel);
    seenTargets.add(rel);
  }

  for (const extra of args.extraEntries ?? []) {
    if (seenTargets.has(extra.target)) continue;
    try {
      if ('data' in extra) {
        zip.addBuffer(extra.data, extra.target);
        entries.push(extra.target);
        seenTargets.add(extra.target);
      } else {
        const resolvedSource = resolve(extra.source);
        if (resolvedSource === resolvedOutput) continue;
        if (!(await isRegularFileNoFollow(resolvedSource))) continue;
        zip.addFile(resolvedSource, extra.target);
        entries.push(extra.target);
        seenTargets.add(extra.target);
      }
    } catch {
      // missing source is not fatal — caller decided it should be opt-in;
      // do not abort the whole export.
    }
  }

  zip.end();
  const tmpPath = join(outDir, `.lmcode-export-${randomBytes(8).toString('hex')}.tmp`);
  try {
    await pipeline(
      zip.outputStream as unknown as Readable,
      createWriteStream(tmpPath, { flags: 'wx', mode: 0o600 }),
    );
    await assertOutputNotSymlink(resolvedOutput);
    await rename(tmpPath, resolvedOutput);
  } catch (error) {
    await unlink(tmpPath).catch(() => {});
    throw error;
  }
  return entries;
}
