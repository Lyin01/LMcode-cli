import { mkdir, mkdtemp, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';

import { LocalJian } from '../src/local';

const tempDirs: string[] = [];

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await rm(dir, { recursive: true, force: true }).catch(() => {});
  }
});

describe('LocalJian glob performance and pruning contracts', () => {
  it('prunes dist/target/.turbo by default during ** traversal unless explicitly targeted', async () => {
    const root = await mkdtemp(join(tmpdir(), 'lmcode-jian-glob-'));
    tempDirs.push(root);

    await mkdir(join(root, 'src'), { recursive: true });
    await mkdir(join(root, 'dist'), { recursive: true });
    await mkdir(join(root, 'target', 'debug'), { recursive: true });
    await mkdir(join(root, '.turbo'), { recursive: true });
    await writeFile(join(root, 'src', 'app.ts'), 'export const x = 1;\n');
    await writeFile(join(root, 'dist', 'app.ts'), 'export const x = 1;\n');
    await writeFile(join(root, 'target', 'debug', 'app.ts'), 'export const x = 1;\n');
    await writeFile(join(root, '.turbo', 'app.ts'), 'export const x = 1;\n');

    const jian = (await LocalJian.create()).withCwd(root);
    const defaultMatches: string[] = [];
    for await (const match of jian.glob(root, '**/*.ts')) {
      defaultMatches.push(match);
    }
    expect(defaultMatches.map((m) => m.replaceAll('\\', '/'))).toEqual([
      join(root, 'src', 'app.ts').replaceAll('\\', '/'),
    ]);

    const explicitDistMatches: string[] = [];
    for await (const match of jian.glob(root, '**/dist/*.ts')) {
      explicitDistMatches.push(match);
    }
    expect(explicitDistMatches.map((m) => m.replaceAll('\\', '/'))).toEqual([
      join(root, 'dist', 'app.ts').replaceAll('\\', '/'),
    ]);
  });

  it('does not recurse into symlinked directories during ** traversal', async () => {
    const root = await mkdtemp(join(tmpdir(), 'lmcode-jian-symlink-'));
    tempDirs.push(root);

    await mkdir(join(root, 'real'), { recursive: true });
    await writeFile(join(root, 'real', 'file.ts'), 'export {};\n');
    let symlinkCreated = false;
    try {
      await symlink(join(root, 'real'), join(root, 'real', 'loop'), 'junction');
      symlinkCreated = true;
    } catch {
      // Symlink creation may require privileges on some Windows configs.
    }

    const jian = (await LocalJian.create()).withCwd(root);
    const matches: string[] = [];
    for await (const match of jian.glob(root, '**/*.ts')) {
      matches.push(match);
    }
    if (symlinkCreated) {
      expect(matches).toHaveLength(1);
    }
    expect(matches[0]?.replaceAll('\\', '/')).toBe(
      join(root, 'real', 'file.ts').replaceAll('\\', '/'),
    );
  });
});
