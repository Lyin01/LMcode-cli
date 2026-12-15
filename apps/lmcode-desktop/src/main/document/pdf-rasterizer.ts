/**
 * Sandboxed Chromium PDF page rasterizer for scanned / image-only / vector-only PDFs.
 *
 * Runs pdf.js inside a hidden, zero-preload, zero-network BrowserWindow bound to an
 * ephemeral in-memory Electron session partition (`lmcode-pdf-rasterizer`) and custom
 * scheme (`lmcode-pdf://rasterizer/...`). This gives us full Chromium Skia rendering
 * (handling CCITT, JBIG2, JPEG2000, multi-strip scans, page rotations, and outlined
 * fonts) with zero native canvas dependencies and zero external network egress.
 */

import { BrowserWindow, protocol, session } from 'electron'
import { randomUUID } from 'node:crypto'
import * as fs from 'node:fs/promises'
import * as path from 'node:path'
import {
  findPdfjsRuntime,
  type PdfPageRasterizer,
  type PdfRasterizeOptions,
  type PdfjsRuntime,
  type RasterizedPdfDocument,
  type RasterizedPdfPage,
} from './pdf.js'

const RASTERIZER_SCHEME = 'lmcode-pdf'
const RASTERIZER_HOST = 'rasterizer'
const RASTERIZER_ORIGIN = `${RASTERIZER_SCHEME}://${RASTERIZER_HOST}`
const RASTERIZER_PARTITION = 'lmcode-pdf-rasterizer'
const RASTERIZER_CSP = [
  "default-src 'self'",
  "script-src 'self' 'wasm-unsafe-eval'",
  "worker-src 'self' blob:",
  "connect-src 'self'",
  "img-src 'self' data: blob:",
  "object-src 'none'",
  "base-uri 'none'",
].join('; ')

const PDF_RASTERIZE_TIMEOUT_MS = 45_000
const IDLE_DESTROY_MS = 30_000
const MAX_SINGLE_PAGE_BYTES = 2 * 1024 * 1024

const RASTERIZER_HTML = `<!doctype html>
<html>
<head><meta charset="utf-8" /></head>
<body><script type="module" src="/rasterize.mjs"></script></body>
</html>
`

const RASTERIZER_SCRIPT = `
import * as pdfjs from '/pdfjs/pdf.min.mjs';

pdfjs.GlobalWorkerOptions.workerSrc = '${RASTERIZER_ORIGIN}/pdfjs/pdf.worker.mjs';

function decodedDataUrlBytes(dataUrl) {
  const comma = dataUrl.indexOf(',');
  if (comma === -1) return 0;
  const base64 = dataUrl.slice(comma + 1);
  const padding = base64.endsWith('==') ? 2 : base64.endsWith('=') ? 1 : 0;
  return Math.max(0, Math.floor((base64.length * 3) / 4) - padding);
}

async function renderPageToJpeg(page, maxDimension, quality) {
  const baseViewport = page.getViewport({ scale: 1 });
  const longestEdge = Math.max(baseViewport.width, baseViewport.height, 1);
  const scale = Math.max(0.25, Math.min(2.0, maxDimension / longestEdge));
  const viewport = page.getViewport({ scale });
  const canvas = document.createElement('canvas');
  canvas.width = Math.max(1, Math.round(viewport.width));
  canvas.height = Math.max(1, Math.round(viewport.height));
  try {
    await page.render({ canvas, viewport, background: '#ffffff' }).promise;
    const dataUrl = canvas.toDataURL('image/jpeg', quality);
    return { dataUrl, sizeBytes: decodedDataUrlBytes(dataUrl) };
  } finally {
    canvas.width = 0;
    canvas.height = 0;
  }
}

window.__lmcodeRasterizePdf = async function rasterizePdf(options) {
  const response = await fetch('/job/' + encodeURIComponent(options.jobId));
  if (!response.ok) {
    throw new Error('Failed to load PDF payload (' + response.status + ')');
  }
  const bytes = new Uint8Array(await response.arrayBuffer());
  const loadingTask = pdfjs.getDocument({
    data: bytes,
    cMapUrl: '${RASTERIZER_ORIGIN}/pdfjs/cmaps/',
    cMapPacked: true,
    standardFontDataUrl: '${RASTERIZER_ORIGIN}/pdfjs/standard_fonts/',
    wasmUrl: '${RASTERIZER_ORIGIN}/pdfjs/wasm/',
    isEvalSupported: false,
    useSystemFonts: false,
    verbosity: 0,
  });

  try {
    const doc = await loadingTask.promise;
    const pageCount = doc.numPages;
    const limit = Math.min(pageCount, options.maxPages);
    const pages = [];
    let totalBytes = 0;
    let budgetHit = false;

    for (let pageNumber = 1; pageNumber <= limit; pageNumber += 1) {
      const page = await doc.getPage(pageNumber);
      try {
        let rendered = await renderPageToJpeg(page, options.maxDimension, options.quality);
        if (rendered.sizeBytes > ${MAX_SINGLE_PAGE_BYTES}) {
          rendered = await renderPageToJpeg(
            page,
            Math.min(options.maxDimension, 1200),
            Math.min(options.quality, 0.68),
          );
        }
        if (pages.length > 0 && totalBytes + rendered.sizeBytes > options.maxTotalBytes) {
          budgetHit = true;
          break;
        }
        totalBytes += rendered.sizeBytes;
        pages.push({
          pageNumber,
          dataUrl: rendered.dataUrl,
          sizeBytes: rendered.sizeBytes,
        });
      } finally {
        page.cleanup();
      }
    }

    return {
      pageCount,
      pages,
      truncated: pageCount > limit || budgetHit,
    };
  } finally {
    await loadingTask.destroy().catch(() => undefined);
  }
};
`

const pendingJobs = new Map<string, Buffer>()
let protocolRegistered = false
let rasterizerWindow: BrowserWindow | null = null
let rasterizerReady: Promise<BrowserWindow> | null = null
let idleTimer: NodeJS.Timeout | null = null
let jobQueue: Promise<unknown> = Promise.resolve()

/** Must be called before `app.whenReady()` so `lmcode-pdf://` supports ES modules, workers, fetch & WASM. */
export function registerPdfRasterizerScheme(): void {
  protocol.registerSchemesAsPrivileged([
    {
      scheme: RASTERIZER_SCHEME,
      privileges: {
        standard: true,
        secure: true,
        supportFetchAPI: true,
        stream: true,
      },
    },
  ])
}

function mimeTypeForPath(filePath: string): string {
  const ext = path.extname(filePath).toLowerCase()
  if (ext === '.mjs' || ext === '.js') return 'text/javascript; charset=utf-8'
  if (ext === '.wasm') return 'application/wasm'
  if (ext === '.html') return 'text/html; charset=utf-8'
  return 'application/octet-stream'
}

function resolveContainedPath(rootDir: string, relativeParts: readonly string[]): string | null {
  if (relativeParts.length === 0) return null
  for (const part of relativeParts) {
    if (part.length === 0 || part === '.' || part === '..' || part.includes('\0')) {
      return null
    }
  }
  const resolvedRoot = path.resolve(rootDir)
  const candidate = path.resolve(resolvedRoot, ...relativeParts)
  const prefix = resolvedRoot.endsWith(path.sep) ? resolvedRoot : `${resolvedRoot}${path.sep}`
  const normalizedCandidate =
    process.platform === 'win32' ? candidate.toLowerCase() : candidate
  const normalizedPrefix = process.platform === 'win32' ? prefix.toLowerCase() : prefix
  if (!normalizedCandidate.startsWith(normalizedPrefix)) return null
  return candidate
}

function resolvePdfjsAssetPath(runtime: PdfjsRuntime, assetPath: string): string | null {
  const parts = assetPath.split('/').filter((segment) => segment.length > 0)
  if (parts.length === 0) return null
  if (parts.length === 1 && parts[0] === 'pdf.min.mjs') return runtime.moduleEntry
  if (parts.length === 1 && parts[0] === 'pdf.worker.mjs') return runtime.workerEntry
  const [dir, ...rest] = parts
  if (dir === 'cmaps') return resolveContainedPath(runtime.cmaps, rest)
  if (dir === 'standard_fonts') return resolveContainedPath(runtime.standardFonts, rest)
  if (dir === 'wasm') return resolveContainedPath(runtime.wasm, rest)
  return null
}

function ensureProtocolRegistered(): void {
  if (protocolRegistered) return
  protocolRegistered = true

  const rasterSession = session.fromPartition(RASTERIZER_PARTITION)

  // Block every network or local request outside our synthetic origin.
  rasterSession.webRequest.onBeforeRequest((details, callback) => {
    const allowed =
      details.url.startsWith(`${RASTERIZER_ORIGIN}/`) ||
      details.url.startsWith('blob:') ||
      details.url.startsWith('data:')
    callback({ cancel: !allowed })
  })

  rasterSession.protocol.handle(RASTERIZER_SCHEME, async (request) => {
    let url: URL
    try {
      url = new URL(request.url)
    } catch {
      return new Response('Bad request', { status: 400 })
    }
    if (url.hostname !== RASTERIZER_HOST) {
      return new Response('Forbidden', { status: 403 })
    }

    const pathname = url.pathname
    if (pathname === '/' || pathname === '/index.html') {
      return new Response(RASTERIZER_HTML, {
        status: 200,
        headers: {
          'content-type': 'text/html; charset=utf-8',
          'content-security-policy': RASTERIZER_CSP,
        },
      })
    }

    if (pathname === '/rasterize.mjs') {
      return new Response(RASTERIZER_SCRIPT, {
        status: 200,
        headers: {
          'content-type': 'text/javascript; charset=utf-8',
          'content-security-policy': RASTERIZER_CSP,
        },
      })
    }

    if (pathname.startsWith('/job/')) {
      const jobId = decodeURIComponent(pathname.slice('/job/'.length))
      const payload = pendingJobs.get(jobId)
      if (payload === undefined) {
        return new Response('Not found', { status: 404 })
      }
      pendingJobs.delete(jobId)
      return new Response(new Uint8Array(payload), {
        status: 200,
        headers: {
          'content-type': 'application/pdf',
          'cache-control': 'no-store',
        },
      })
    }

    if (pathname.startsWith('/pdfjs/')) {
      const runtime = findPdfjsRuntime()
      if (runtime === null) {
        return new Response('PDF runtime unavailable', { status: 503 })
      }
      let decodedRel: string
      try {
        decodedRel = decodeURIComponent(pathname.slice('/pdfjs/'.length))
      } catch {
        return new Response('Bad request', { status: 400 })
      }
      const filePath = resolvePdfjsAssetPath(runtime, decodedRel)
      if (filePath === null) {
        return new Response('Not found', { status: 404 })
      }
      try {
        const bytes = await fs.readFile(filePath)
        return new Response(new Uint8Array(bytes), {
          status: 200,
          headers: {
            'content-type': mimeTypeForPath(filePath),
            'content-security-policy': RASTERIZER_CSP,
          },
        })
      } catch {
        return new Response('Not found', { status: 404 })
      }
    }

    return new Response('Not found', { status: 404 })
  })
}

function clearIdleTimer(): void {
  if (idleTimer !== null) {
    clearTimeout(idleTimer)
    idleTimer = null
  }
}

function destroyWindow(): void {
  clearIdleTimer()
  rasterizerReady = null
  const win = rasterizerWindow
  rasterizerWindow = null
  if (win !== null && !win.isDestroyed()) {
    win.destroy()
  }
}

function scheduleIdleDestroy(): void {
  clearIdleTimer()
  idleTimer = setTimeout(() => {
    idleTimer = null
    if (pendingJobs.size === 0) destroyWindow()
  }, IDLE_DESTROY_MS)
  idleTimer.unref()
}

function ensureRasterizerWindow(): Promise<BrowserWindow> {
  clearIdleTimer()
  if (rasterizerWindow !== null && !rasterizerWindow.isDestroyed() && rasterizerReady !== null) {
    return rasterizerReady
  }
  ensureProtocolRegistered()
  const win = new BrowserWindow({
    show: false,
    width: 800,
    height: 800,
    paintWhenInitiallyHidden: true,
    webPreferences: {
      sandbox: true,
      contextIsolation: true,
      nodeIntegration: false,
      webSecurity: true,
      allowRunningInsecureContent: false,
      webviewTag: false,
      navigateOnDragDrop: false,
      backgroundThrottling: false,
      partition: RASTERIZER_PARTITION,
    },
  })
  win.webContents.setWindowOpenHandler(() => ({ action: 'deny' }))
  win.webContents.on('will-navigate', (event, targetUrl) => {
    if (targetUrl !== `${RASTERIZER_ORIGIN}/index.html`) {
      event.preventDefault()
    }
  })
  win.on('closed', () => {
    if (rasterizerWindow === win) {
      rasterizerWindow = null
      rasterizerReady = null
    }
  })
  win.webContents.on('render-process-gone', () => {
    if (rasterizerWindow === win) {
      destroyWindow()
    }
  })
  rasterizerWindow = win
  const ready = win
    .loadURL(`${RASTERIZER_ORIGIN}/index.html`)
    .then(async () => {
      // Wait for module script registration of `window.__lmcodeRasterizePdf`.
      const ok: unknown = await win.webContents.executeJavaScript(
        `new Promise((resolve, reject) => {
          const deadline = Date.now() + 10000;
          const check = () => {
            if (typeof window.__lmcodeRasterizePdf === 'function') return resolve(true);
            if (Date.now() > deadline) return reject(new Error('PDF rasterizer failed to initialize'));
            setTimeout(check, 20);
          };
          check();
        })`,
      )
      if (ok !== true) throw new Error('PDF 渲染器初始化失败')
      return win
    })
    .catch((error: unknown) => {
      if (rasterizerWindow === win) destroyWindow()
      throw error
    })
  rasterizerReady = ready
  return ready
}

function validateRasterizedDocument(raw: unknown): RasterizedPdfDocument {
  if (typeof raw !== 'object' || raw === null) {
    throw new Error('PDF 扫描件渲染结果无效')
  }
  const record = raw as Record<string, unknown>
  const pageCount = record['pageCount']
  const rawPages = record['pages']
  const truncated = record['truncated']
  if (
    typeof pageCount !== 'number' ||
    !Number.isInteger(pageCount) ||
    pageCount < 0 ||
    !Array.isArray(rawPages) ||
    typeof truncated !== 'boolean'
  ) {
    throw new Error('PDF 扫描件渲染结果无效')
  }
  const pages: RasterizedPdfPage[] = []
  for (const item of rawPages) {
    if (typeof item !== 'object' || item === null) continue
    const entry = item as Record<string, unknown>
    const pageNumber = entry['pageNumber']
    const dataUrl = entry['dataUrl']
    const sizeBytes = entry['sizeBytes']
    if (
      typeof pageNumber !== 'number' ||
      !Number.isInteger(pageNumber) ||
      pageNumber < 1 ||
      typeof dataUrl !== 'string' ||
      !dataUrl.startsWith('data:image/jpeg;base64,') ||
      typeof sizeBytes !== 'number' ||
      !Number.isFinite(sizeBytes) ||
      sizeBytes <= 0
    ) {
      throw new Error('PDF 扫描件页面图片无效')
    }
    pages.push({ pageNumber, dataUrl, sizeBytes })
  }
  if (pages.length === 0) {
    throw new Error('未能从该 PDF 渲染出有效页面图像')
  }
  return { pageCount, pages, truncated }
}

async function runSingleJob(
  data: Buffer,
  options: PdfRasterizeOptions,
): Promise<RasterizedPdfDocument> {
  const jobId = randomUUID()
  pendingJobs.set(jobId, data)
  let timer: NodeJS.Timeout | null = null
  try {
    const win = await ensureRasterizerWindow()
    const payload = JSON.stringify({
      jobId,
      maxPages: options.maxPages,
      maxDimension: options.maxDimension,
      quality: options.quality,
      maxTotalBytes: options.maxTotalBytes,
    })
    const execution = win.webContents.executeJavaScript(
      `window.__lmcodeRasterizePdf(${payload})`,
      false,
    )
    const timeout = new Promise<never>((_resolve, reject) => {
      timer = setTimeout(() => {
        destroyWindow()
        reject(new Error('渲染扫描件 PDF 超时'))
      }, PDF_RASTERIZE_TIMEOUT_MS)
      timer.unref()
    })
    const result = await Promise.race([execution, timeout])
    return validateRasterizedDocument(result)
  } catch (error) {
    // Destroy the helper window on unexpected crashes so the next PDF starts fresh.
    if (rasterizerWindow === null || rasterizerWindow.isDestroyed()) {
      destroyWindow()
    }
    throw error
  } finally {
    if (timer !== null) clearTimeout(timer)
    pendingJobs.delete(jobId)
    scheduleIdleDestroy()
  }
}

export function createElectronPdfRasterizer(): PdfPageRasterizer {
  return (data: Buffer, options: PdfRasterizeOptions): Promise<RasterizedPdfDocument> => {
    const next = jobQueue.then(
      () => runSingleJob(data, options),
      () => runSingleJob(data, options),
    )
    jobQueue = next.catch(() => undefined)
    return next
  }
}

export function disposeElectronPdfRasterizer(): void {
  pendingJobs.clear()
  destroyWindow()
}
