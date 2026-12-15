/**
 * Lazy PDF text extraction powered by optional `pdfjs-dist`.
 *
 * Resolves `pdfjs-dist` dynamically from the host runtime (CLI/Desktop/node_modules)
 * so core stays bundle-friendly without forcing `pdfjs-dist` into every consumer.
 */

import * as fs from 'node:fs';
import { createRequire } from 'node:module';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import type { ExtractedDocumentText } from './ooxml';
import { TextBudget } from './text-budget';

interface PdfTextItem {
  readonly str?: unknown;
  readonly hasEOL?: unknown;
}

interface PdfPage {
  getTextContent(): Promise<{ readonly items: readonly PdfTextItem[] }>;
  cleanup(): void;
}

interface PdfDocument {
  readonly numPages: number;
  getPage(index: number): Promise<PdfPage>;
}

interface PdfLoadingTask {
  readonly promise: Promise<PdfDocument>;
  destroy(): Promise<void>;
}

interface PdfjsModule {
  getDocument(params: Record<string, unknown>): PdfLoadingTask;
}

interface PdfjsRuntime {
  readonly moduleEntry: string;
  readonly cmaps: string;
  readonly standardFonts: string;
  readonly wasm: string;
}

const MAX_PDF_PAGES = 500;
const moduleDirectory = path.dirname(fileURLToPath(import.meta.url));

function resolveFromPackageDir(packageDirectory: string): PdfjsRuntime | null {
  const moduleEntry = path.join(packageDirectory, 'legacy/build/pdf.min.mjs');
  if (!fs.existsSync(moduleEntry)) return null;
  return {
    moduleEntry,
    cmaps: path.join(packageDirectory, 'cmaps'),
    standardFonts: path.join(packageDirectory, 'standard_fonts'),
    wasm: path.join(packageDirectory, 'wasm'),
  };
}

function findPdfjsRuntime(): PdfjsRuntime | null {
  // 1. Vendored desktop sibling (`out/vendor/pdfjs` next to `out/vendor/node-sdk`).
  const vendored = path.resolve(moduleDirectory, '../pdfjs');
  const vendoredEntry = path.join(vendored, 'pdf.min.mjs');
  if (fs.existsSync(vendoredEntry)) {
    return {
      moduleEntry: vendoredEntry,
      cmaps: path.join(vendored, 'cmaps'),
      standardFonts: path.join(vendored, 'standard_fonts'),
      wasm: path.join(vendored, 'wasm'),
    };
  }

  // 2. Installed `pdfjs-dist` resolvable from this module or process entry.
  const searchBases = [import.meta.url];
  if (typeof process.argv[1] === 'string' && process.argv[1].length > 0) {
    try {
      searchBases.push(pathToFileURL(path.resolve(process.argv[1])).href);
    } catch {
      // Ignore malformed argv[1]
    }
  }
  for (const base of searchBases) {
    try {
      const req = createRequire(base);
      const pkgDir = path.dirname(req.resolve('pdfjs-dist/package.json'));
      const found = resolveFromPackageDir(pkgDir);
      if (found !== null) return found;
    } catch {
      // Try next base
    }
  }
  return null;
}

let cached: { readonly pdfjs: PdfjsModule; readonly runtime: PdfjsRuntime } | null = null;

async function loadPdfjs(): Promise<{ readonly pdfjs: PdfjsModule; readonly runtime: PdfjsRuntime }> {
  if (cached !== null) return cached;
  const runtime = findPdfjsRuntime();
  if (runtime === null) {
    throw new Error('PDF 解析组件（pdfjs-dist）当前不可用');
  }
  const pdfjs = (await import(pathToFileURL(runtime.moduleEntry).href)) as PdfjsModule;
  cached = { pdfjs, runtime };
  return cached;
}

function cleanPageText(raw: string): string {
  return raw
    .replaceAll('\u00a0', ' ')
    .replace(/[ \t]+\n/g, '\n')
    .replace(/\n{3,}/g, '\n\n')
    .trim();
}

function collectPageText(items: readonly PdfTextItem[]): string {
  const parts: string[] = [];
  for (const item of items) {
    if (typeof item.str === 'string' && item.str.length > 0) parts.push(item.str);
    if (item.hasEOL === true) parts.push('\n');
  }
  return cleanPageText(parts.join(''));
}

export async function extractPdfText(
  data: Buffer,
  maxBytes: number,
): Promise<ExtractedDocumentText & { readonly pageCount: number; readonly hasText: boolean }> {
  const { pdfjs, runtime } = await loadPdfjs();
  const task = pdfjs.getDocument({
    data: new Uint8Array(data),
    disableFontFace: true,
    isEvalSupported: false,
    useSystemFonts: false,
    useWorkerFetch: false,
    cMapUrl: `${runtime.cmaps}/`,
    cMapPacked: true,
    standardFontDataUrl: `${runtime.standardFonts}/`,
    ...(fs.existsSync(runtime.wasm) ? { wasmUrl: `${runtime.wasm}/` } : {}),
    verbosity: 0,
  });

  const budget = new TextBudget(maxBytes);
  let pageCount = 0;
  let hasText = false;
  let pageLimitHit = false;
  try {
    const document = await task.promise;
    pageCount = document.numPages;
    const scanLimit = Math.min(document.numPages, MAX_PDF_PAGES);
    pageLimitHit = document.numPages > MAX_PDF_PAGES;
    for (let index = 1; index <= scanLimit; index += 1) {
      if (budget.isFull) break;
      const page = await document.getPage(index);
      try {
        const textContent = await page.getTextContent();
        const text = collectPageText(textContent.items);
        if (text.length === 0) continue;
        hasText = true;
        budget.append(`## 第 ${String(index)} 页\n`);
        budget.append(text);
        budget.append('\n\n');
      } finally {
        page.cleanup();
      }
    }
  } finally {
    await task.destroy().catch(() => undefined);
  }

  return {
    content: budget.toString().trim(),
    truncated: budget.isFull || pageLimitHit,
    pageCount,
    hasText,
  };
}
