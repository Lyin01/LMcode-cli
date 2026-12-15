/**
 * Shared Office / PDF document detection and text extraction for agent-core,
 * CLI, and SDK consumers.
 */

import * as fs from 'node:fs/promises';
import * as path from 'node:path';

import { extractDocxText, extractXlsxText, type ExtractedDocumentText } from './ooxml';
import { extractPdfText } from './pdf';
import { openZipArchive, type ZipArchive } from './zip';

export type DocumentSourceFormat = 'xlsx' | 'docx' | 'pdf';

export type DocumentDetection =
  | { readonly kind: 'document'; readonly format: DocumentSourceFormat }
  | { readonly kind: 'legacy' }
  | { readonly kind: 'mismatch' }
  | null;

export type { ExtractedDocumentText };

export const DOCUMENT_ATTACHMENT_LIMIT_BYTES = 32 * 1024 * 1024;
export const DEFAULT_DOCUMENT_TEXT_BUDGET_BYTES = 256 * 1024;

const DOCX_EXTENSIONS = new Set(['.docx', '.docm', '.dotx', '.dotm']);
const XLSX_EXTENSIONS = new Set(['.xlsx', '.xlsm', '.xltx', '.xltm']);
const PDF_EXTENSIONS = new Set(['.pdf']);
const LEGACY_OFFICE_EXTENSIONS = new Set(['.doc', '.xls', '.ppt', '.dot', '.xlt', '.pot', '.pps']);

const ZIP_LOCAL_MAGIC = Buffer.from([0x50, 0x4b, 0x03, 0x04]);
const ZIP_EMPTY_MAGIC = Buffer.from([0x50, 0x4b, 0x05, 0x06]);
const PDF_MAGIC = Buffer.from('%PDF-', 'latin1');

function startsWithMagic(header: Uint8Array, prefix: Buffer): boolean {
  if (header.length < prefix.length) return false;
  for (let i = 0; i < prefix.length; i += 1) {
    if (header[i] !== prefix[i]) return false;
  }
  return true;
}

function looksLikeZip(header: Uint8Array): boolean {
  return startsWithMagic(header, ZIP_LOCAL_MAGIC) || startsWithMagic(header, ZIP_EMPTY_MAGIC);
}

/** Detect attachable / readable Office & PDF documents from extension + magic bytes. */
export function detectDocumentFormat(fileName: string, header: Uint8Array): DocumentDetection {
  const extension = path.extname(fileName).toLowerCase();

  if (LEGACY_OFFICE_EXTENSIONS.has(extension)) return { kind: 'legacy' };
  if (PDF_EXTENSIONS.has(extension)) {
    return startsWithMagic(header, PDF_MAGIC)
      ? { kind: 'document', format: 'pdf' }
      : { kind: 'mismatch' };
  }
  if (DOCX_EXTENSIONS.has(extension) || XLSX_EXTENSIONS.has(extension)) {
    if (!looksLikeZip(header)) return { kind: 'mismatch' };
    return {
      kind: 'document',
      format: DOCX_EXTENSIONS.has(extension) ? 'docx' : 'xlsx',
    };
  }
  return null;
}

function resolveOoxmlPart(
  archive: ZipArchive,
  format: DocumentSourceFormat,
): DocumentSourceFormat {
  if (format === 'docx') {
    if (archive.has('word/document.xml')) return 'docx';
    if (archive.has('xl/workbook.xml')) return 'xlsx';
    throw new Error('无法解析该文档（未找到 Word 正文或 Excel 工作簿结构）');
  }
  if (archive.has('xl/workbook.xml')) return 'xlsx';
  if (archive.has('word/document.xml')) return 'docx';
  throw new Error('无法解析该文档（未找到 Excel 工作簿或 Word 正文结构）');
}

export async function extractDocumentTextFromBuffer(
  buffer: Buffer,
  format: DocumentSourceFormat,
  maxBytes: number = DEFAULT_DOCUMENT_TEXT_BUDGET_BYTES,
): Promise<ExtractedDocumentText> {
  if (buffer.length > DOCUMENT_ATTACHMENT_LIMIT_BYTES) {
    throw new Error(`文档超过 ${String(DOCUMENT_ATTACHMENT_LIMIT_BYTES / (1024 * 1024))} MB 限制`);
  }

  if (format === 'pdf') {
    const result = await extractPdfText(buffer, maxBytes);
    if (!result.hasText) {
      throw new Error(
        '该 PDF 未包含可提取的文字（可能是扫描件；请在桌面端附加以自动转图，或先转为图片后用 ReadMediaFile 查看）',
      );
    }
    return { content: result.content, truncated: result.truncated };
  }

  let archive: ZipArchive;
  try {
    archive = openZipArchive(buffer);
  } catch {
    throw new Error('无法解析该文档（文件可能已损坏）');
  }

  const resolved = resolveOoxmlPart(archive, format);
  const result =
    resolved === 'docx'
      ? extractDocxText(archive, maxBytes)
      : extractXlsxText(archive, maxBytes);
  if (result.content.length === 0) {
    throw new Error('未能从该文档中提取到文字内容');
  }
  return result;
}

export async function extractDocumentText(
  filePath: string,
  format: DocumentSourceFormat,
  maxBytes: number = DEFAULT_DOCUMENT_TEXT_BUDGET_BYTES,
): Promise<ExtractedDocumentText> {
  const stat = await fs.stat(filePath);
  if (stat.size > DOCUMENT_ATTACHMENT_LIMIT_BYTES) {
    throw new Error(`文档超过 ${String(DOCUMENT_ATTACHMENT_LIMIT_BYTES / (1024 * 1024))} MB 限制`);
  }
  const buffer = await fs.readFile(filePath);
  return extractDocumentTextFromBuffer(buffer, format, maxBytes);
}
