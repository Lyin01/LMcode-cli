/**
 * 「输出文件可点击」的目标识别：判断一段行内文本是否指向可打开的本地文件。
 *
 * 支持 file://、Windows/Unix 绝对路径，以及基于当前会话工作目录解析的
 * 文件型相对路径。Windows 下也识别 Git Bash/MSYS 输出的 /c/Users/...。
 */

import { isSafeExternalHttpsUrl } from '../../shared/security'
import { isUnsafeRemoteOrUncPath } from '../../shared/open-path-guard'

export function isWindowsPath(value: string): boolean {
  return /^[A-Za-z]:[\\/]/.test(value)
}

function isWindowsBasePath(value: string): boolean {
  return isWindowsPath(value) || value.startsWith('\\\\')
}

function isAbsoluteLocalPath(value: string): boolean {
  return isWindowsBasePath(value) || value.startsWith('/')
}

const LATIN_ABBREVIATIONS = new Set([
  'e.g',
  'e.g.',
  'i.e',
  'i.e.',
  'etc',
  'etc.',
  'vs',
  'vs.',
  'cf',
  'cf.',
  'fig',
  'fig.',
  'eq',
  'eq.',
  'nb',
  'nb.',
  'aka',
  'wrt',
])

function looksLikeRelativeFilePath(value: string): boolean {
  if (value.includes('\0') || /[\r\n]/.test(value) || /^[A-Za-z][A-Za-z\d+.-]*:\/\//.test(value)) {
    return false
  }
  if (value.endsWith('.')) return false
  const lowered = value.toLowerCase()
  if (LATIN_ABBREVIATIONS.has(lowered)) return false
  if (/^\.\.?[\\/]/.test(value) || /[\\/]/.test(value)) return true
  return /^[^\s\\/]+\.[A-Za-z][A-Za-z\d._-]{0,15}$/.test(value)
}

function resolveRelativePath(baseDir: string, relativePath: string): string | null {
  const windows = isWindowsBasePath(baseDir)
  if (!windows && !baseDir.startsWith('/')) return null

  const separator = windows ? '\\' : '/'
  let prefix: string
  let floor = 0
  let baseRemainder: string

  if (isWindowsPath(baseDir)) {
    prefix = `${baseDir.slice(0, 2)}\\`
    baseRemainder = baseDir.slice(3)
  } else if (baseDir.startsWith('\\\\')) {
    prefix = '\\\\'
    baseRemainder = baseDir.slice(2)
    floor = 2
  } else {
    prefix = '/'
    baseRemainder = baseDir.slice(1)
  }

  const segments = baseRemainder.split(/[\\/]+/).filter(Boolean)
  for (const segment of relativePath.split(/[\\/]+/)) {
    if (!segment || segment === '.') continue
    if (segment === '..') {
      if (segments.length > floor) segments.pop()
      continue
    }
    segments.push(segment)
  }
  return `${prefix}${segments.join(separator)}`
}

function msysPathToWindowsPath(value: string, baseDir?: string): string | null {
  if (baseDir === undefined || !isWindowsBasePath(baseDir)) return null
  const match = /^\/([A-Za-z])(?:\/(.*))?$/.exec(value)
  if (match === null) return null
  const remainder = (match[2] ?? '').replaceAll('/', '\\')
  return `${match[1]!.toUpperCase()}:\\${remainder}`
}

/** file:///C:/a/b → C:\a\b；非 file:// 协议或无法解析时返回 null。 */
export function fileUrlToLocalPath(url: string): string | null {
  try {
    const parsed = new URL(url)
    if (parsed.protocol !== 'file:') return null
    const host = parsed.hostname.toLowerCase()
    if (host !== '' && host !== 'localhost' && host !== '127.0.0.1') return null
    const pathname = decodeURIComponent(parsed.pathname)
    if (pathname.includes('\0')) return null
    return /^\/[A-Za-z]:[\\/]/.test(pathname) ? pathname.slice(1) : pathname
  } catch {
    return null
  }
}

/** 从绝对路径取出文件名，供产物卡片展示。 */
export function fileBasename(path: string): string {
  const segments = path.split(/[\\/]/).filter((segment) => segment.length > 0)
  return segments.at(-1) ?? path
}

/**
 * Markdown / HTML href：本地文件（含相对路径、file://）解析成可打开路径；
 * http(s)、mailto、锚点交给原来的链接逻辑。
 */
export function resolveHrefOpenTarget(href: string, baseDir?: string): string | null {
  const trimmed = href.trim()
  if (trimmed.length === 0) return null
  if (trimmed.startsWith('#') || trimmed.startsWith('mailto:')) return null
  if (isWindowsPath(trimmed)) return resolveOpenTarget(trimmed, baseDir)
  if (/^[A-Za-z][A-Za-z\d+.-]*:/.test(trimmed) && !trimmed.startsWith('file:')) return null
  return resolveOpenTarget(trimmed, baseDir)
}

/** HTTPS only — javascript:/data:/file:/http: never go through openExternal. */
export function isSafeExternalHref(href: string): boolean {
  return isSafeExternalHttpsUrl(href)
}

const SAFE_INLINE_RASTER_IMAGE_DATA_URL_RE =
  /^data:image\/(?:png|jpeg|jpg|gif|webp);base64,[A-Za-z0-9+/=]+$/i

/** Only inline base64 raster data URLs may render in `<img>` elements (blocks SSRF/SMB/SVG). */
export function isSafeInlineRasterImageUrl(value: string): boolean {
  const trimmed = value.trim()
  return trimmed.length > 0 && SAFE_INLINE_RASTER_IMAGE_DATA_URL_RE.test(trimmed)
}

/**
 * react-markdown v10 drops `file:` by default. Allow local file URLs and
 * Windows drive-letter paths through to MarkdownLink; restrict `src` strictly
 * to inline raster data URLs and strip script/data/remote-UNC targets.
 */
export function markdownUrlTransform(value: string, key?: string): string {
  const trimmed = value.trim()
  if (trimmed.length === 0) return ''
  if (key === 'src') {
    return isSafeInlineRasterImageUrl(trimmed) ? trimmed : ''
  }
  // WHATWG URL parsing strips ASCII C0 controls (including tabs/CR/LF) before
  // resolving schemes; strip them here so `java\tscript:` or `\x01data:` cannot
  // bypass the scheme blocklist.
  const schemeNormalized = trimmed.replace(/\p{Cc}+/gu, '').toLowerCase()
  if (
    schemeNormalized.startsWith('javascript:') ||
    schemeNormalized.startsWith('vbscript:') ||
    schemeNormalized.startsWith('data:') ||
    schemeNormalized.startsWith('//')
  ) {
    return ''
  }
  if (schemeNormalized.startsWith('file:')) {
    const local = fileUrlToLocalPath(trimmed)
    if (local === null || isUnsafeRemoteOrUncPath(local)) return ''
    return trimmed
  }
  if (isUnsafeRemoteOrUncPath(trimmed)) return ''
  return trimmed
}

/** 命中则返回可交给 Electron 打开的绝对本地路径，否则 null。 */
export function resolveOpenTarget(raw: string, baseDir?: string): string | null {
  const trimmed = raw.trim()
  if (trimmed.length === 0 || trimmed.includes('\0')) return null
  if (trimmed.startsWith('file://')) {
    const local = fileUrlToLocalPath(trimmed)
    if (local === null || isUnsafeRemoteOrUncPath(local)) return null
    return local
  }
  const windowsShellPath = msysPathToWindowsPath(trimmed, baseDir)
  if (windowsShellPath !== null) {
    return isUnsafeRemoteOrUncPath(windowsShellPath) ? null : windowsShellPath
  }
  if (isAbsoluteLocalPath(trimmed)) {
    return isUnsafeRemoteOrUncPath(trimmed) ? null : trimmed
  }
  if (baseDir === undefined || !looksLikeRelativeFilePath(trimmed)) return null
  return resolveRelativePath(baseDir.trim(), trimmed)
}
