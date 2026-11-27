import { lstat, realpath, stat } from 'node:fs/promises'
import { basename, dirname, join } from 'node:path'
import {
  canonicalizeShellOpenBasename,
  isUnsafeRemoteOrUncPath,
  isUnsafeShellOpenPath,
} from '../shared/open-path-guard.js'

const EXECUTABLE_SIBLING_EXTENSIONS = [
  '.exe',
  '.com',
  '.cmd',
  '.bat',
  '.lnk',
  '.pif',
  '.scr',
  '.vbs',
  '.vbe',
  '.js',
  '.jse',
  '.wsf',
  '.wsh',
  '.ps1',
  '.msc',
  '.msi',
] as const

export type ShellOpenTargetCheck =
  | { readonly ok: true }
  | { readonly ok: false; readonly reason: string }

/**
 * `shell.openPath` resolves extensionless paths through the Windows shell,
 * which appends `.exe` (verified: `C:\Windows\System32\whoami` launches
 * whoami.exe). A path taken from model output must therefore not become a
 * one-click executable just because it has no extension or hides behind a
 * symlink pointing to an executable / UNC share. Probe the filesystem here
 * before handing the target to the shell.
 */
export async function checkShellOpenTarget(
  target: string,
  platform: NodeJS.Platform = process.platform,
): Promise<ShellOpenTargetCheck> {
  let linkInfo
  try {
    linkInfo = await lstat(target)
  } catch {
    return { ok: false, reason: '路径不存在或无法访问' }
  }

  let effectiveTarget = target
  let info = linkInfo
  if (linkInfo.isSymbolicLink()) {
    let resolved: string
    try {
      resolved = await realpath(target)
    } catch {
      return { ok: false, reason: '符号链接目标不存在或无法访问' }
    }
    if (isUnsafeRemoteOrUncPath(resolved) || isUnsafeShellOpenPath(resolved)) {
      return {
        ok: false,
        reason: '符号链接指向不可直接打开的目标，已阻止；请用「在资源管理器中显示」',
      }
    }
    effectiveTarget = resolved
    try {
      info = await stat(resolved)
    } catch {
      return { ok: false, reason: '路径不存在或无法访问' }
    }
  }

  if (info.isDirectory()) return { ok: true }
  if (!info.isFile()) return { ok: false, reason: '仅支持打开普通文件或目录' }
  if (platform !== 'win32') return { ok: true }

  for (const candidate of effectiveTarget === target ? [target] : [target, effectiveTarget]) {
    const canonical = canonicalizeShellOpenBasename(basename(candidate))
    const dot = canonical.lastIndexOf('.')
    if (dot > 0 && dot < canonical.length - 1) continue

    const probeBase = join(dirname(candidate), canonical)
    for (const extension of EXECUTABLE_SIBLING_EXTENSIONS) {
      try {
        const sibling = await stat(`${probeBase}${extension}`)
        if (sibling.isFile()) {
          return {
            ok: false,
            reason: '无扩展名路径会命中同名可执行文件，已阻止；请用「在资源管理器中显示」',
          }
        }
      } catch {
        // No such sibling — keep probing the remaining extensions.
      }
    }
  }
  return { ok: true }
}
