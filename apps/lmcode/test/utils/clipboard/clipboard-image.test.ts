import { mkdtempSync, rmSync, truncateSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

import { describe, expect, it, vi } from 'vitest';

import {
  ClipboardMediaError,
  readAttachmentsFromPastedText,
  readClipboardMedia,
} from '#/utils/clipboard/clipboard-image';
import type { ClipboardModule } from '#/utils/clipboard/clipboard-native';

function png(width: number, height: number): Uint8Array {
  const bytes = new Uint8Array(24);
  bytes.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a], 0);
  bytes.set([0x00, 0x00, 0x00, 0x0d], 8);
  bytes.set([0x49, 0x48, 0x44, 0x52], 12);
  bytes[16] = (width >>> 24) & 0xff;
  bytes[17] = (width >>> 16) & 0xff;
  bytes[18] = (width >>> 8) & 0xff;
  bytes[19] = width & 0xff;
  bytes[20] = (height >>> 24) & 0xff;
  bytes[21] = (height >>> 16) & 0xff;
  bytes[22] = (height >>> 8) & 0xff;
  bytes[23] = height & 0xff;
  return bytes;
}

function fakeClipboard(overrides: Partial<ClipboardModule>): ClipboardModule {
  return {
    hasImage: vi.fn(() => false),
    getImageBinary: vi.fn(async () => []),
    ...overrides,
  };
}

function noMacOsPaths(): { stdout: Buffer; ok: boolean } {
  return { stdout: Buffer.alloc(0), ok: false };
}

describe('readClipboardMedia', () => {
  it('reads a copied image file from its real path instead of the Finder preview icon', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'lmcode-clip-'));
    try {
      const imagePath = join(dir, 'photo.png');
      const imageBytes = png(12, 34);
      writeFileSync(imagePath, imageBytes);
      const getImageBinary = vi.fn(async () => Array.from(png(1, 1)));
      const clip = fakeClipboard({
        availableFormats: vi.fn(() => ['public.file-url', 'public.png']),
        hasImage: vi.fn(() => true),
        getImageBinary,
      });
      const runCommand = vi.fn(() => ({ stdout: Buffer.from(`${imagePath}\n`), ok: true }));

      const media = await readClipboardMedia({ platform: 'darwin', clipboard: clip, runCommand });

      expect(media).toEqual({
        kind: 'image',
        bytes: imageBytes,
        mimeType: 'image/png',
      });
      expect(getImageBinary).not.toHaveBeenCalled();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('prefers a video file URL over an available image preview', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'lmcode-clip-'));
    try {
      const videoPath = join(dir, 'sample.mov');
      writeFileSync(videoPath, new Uint8Array([0, 1, 2]));
      const getImageBinary = vi.fn(async () => [0x89, 0x50, 0x4e, 0x47]);
      const clip = fakeClipboard({
        availableFormats: vi.fn(() => ['public.file-url', 'public.png']),
        hasText: vi.fn(() => true),
        getText: vi.fn(async () => pathToFileURL(videoPath).toString()),
        hasImage: vi.fn(() => true),
        getImageBinary,
      });

      const media = await readClipboardMedia({
        platform: 'darwin',
        clipboard: clip,
        runCommand: noMacOsPaths,
      });

      expect(media?.kind).toBe('video');
      expect(media).toMatchObject({
        mimeType: 'video/quicktime',
        filename: 'sample.mov',
        sourcePath: videoPath,
      });
      expect(getImageBinary).not.toHaveBeenCalled();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('falls back to native image bytes when no video file is present', async () => {
    const clip = fakeClipboard({
      availableFormats: vi.fn(() => ['public.png']),
      hasText: vi.fn(() => false),
      hasImage: vi.fn(() => true),
      getImageBinary: vi.fn(async () => [0x89, 0x50, 0x4e, 0x47]),
    });

    const media = await readClipboardMedia({
      platform: 'darwin',
      clipboard: clip,
      runCommand: noMacOsPaths,
    });

    expect(media).toEqual({
      kind: 'image',
      bytes: new Uint8Array([0x89, 0x50, 0x4e, 0x47]),
      mimeType: 'image/png',
    });
  });

  it('does not consume file-like clipboard image previews when no real file path is readable', async () => {
    const getImageBinary = vi.fn(async () => Array.from(png(1, 1)));
    const clip = fakeClipboard({
      availableFormats: vi.fn(() => ['public.file-url', 'public.png']),
      hasImage: vi.fn(() => true),
      getImageBinary,
    });

    const media = await readClipboardMedia({
      platform: 'darwin',
      clipboard: clip,
      runCommand: noMacOsPaths,
    });

    expect(media).toBeNull();
    expect(getImageBinary).not.toHaveBeenCalled();
  });

  it('rejects pasted videos larger than 100 MB', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'lmcode-clip-'));
    try {
      const videoPath = resolve(dir, 'too-big.mp4');
      writeFileSync(videoPath, new Uint8Array([0]));
      truncateSync(videoPath, 101 * 1024 * 1024);
      const clip = fakeClipboard({
        availableFormats: vi.fn(() => ['public.file-url']),
        hasText: vi.fn(() => true),
        getText: vi.fn(async () => pathToFileURL(videoPath).toString()),
      });

      await expect(
        readClipboardMedia({
          platform: 'darwin',
          clipboard: clip,
          runCommand: noMacOsPaths,
        }),
      ).rejects.toThrow(ClipboardMediaError);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

function exifJpegWithSofPast64Bytes(width: number, height: number): Uint8Array {
  // SOI (2) + APP1 EXIF segment (2 + 2 + 200 payload) + SOF0 (2 + 11) + EOI (2)
  const exifPayloadLen = 200;
  const app1SegmentLen = 2 + exifPayloadLen;
  const bytes = new Uint8Array(2 + 2 + app1SegmentLen + 2 + 11 + 2);
  let pos = 0;
  // SOI
  bytes[pos++] = 0xff;
  bytes[pos++] = 0xd8;
  // APP1
  bytes[pos++] = 0xff;
  bytes[pos++] = 0xe1;
  bytes[pos++] = (app1SegmentLen >>> 8) & 0xff;
  bytes[pos++] = app1SegmentLen & 0xff;
  pos += exifPayloadLen;
  // SOF0
  bytes[pos++] = 0xff;
  bytes[pos++] = 0xc0;
  bytes[pos++] = 0x00;
  bytes[pos++] = 0x0b; // length 11
  bytes[pos++] = 0x08; // precision
  bytes[pos++] = (height >>> 8) & 0xff;
  bytes[pos++] = height & 0xff;
  bytes[pos++] = (width >>> 8) & 0xff;
  bytes[pos++] = width & 0xff;
  bytes[pos++] = 0x01; // components
  bytes[pos++] = 0x01;
  bytes[pos++] = 0x11;
  bytes[pos++] = 0x00;
  // EOI
  bytes[pos++] = 0xff;
  bytes[pos++] = 0xd9;
  return bytes;
}

function minimalStoredDocx(text: string): Buffer {
  const entryName = Buffer.from('word/document.xml', 'utf8');
  const xml = Buffer.from(
    `<?xml version="1.0"?><w:document><w:body><w:p><w:r><w:t>${text}</w:t></w:r></w:p></w:body></w:document>`,
    'utf8',
  );
  const localHeader = Buffer.alloc(30);
  localHeader.writeUInt32LE(0x04034b50, 0);
  localHeader.writeUInt16LE(20, 4);
  localHeader.writeUInt32LE(xml.length, 18);
  localHeader.writeUInt32LE(xml.length, 22);
  localHeader.writeUInt16LE(entryName.length, 26);

  const centralOffset = localHeader.length + entryName.length + xml.length;
  const centralHeader = Buffer.alloc(46);
  centralHeader.writeUInt32LE(0x02014b50, 0);
  centralHeader.writeUInt16LE(20, 4);
  centralHeader.writeUInt16LE(20, 6);
  centralHeader.writeUInt32LE(xml.length, 20);
  centralHeader.writeUInt32LE(xml.length, 24);
  centralHeader.writeUInt16LE(entryName.length, 28);

  const centralSize = centralHeader.length + entryName.length;
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(1, 8);
  eocd.writeUInt16LE(1, 10);
  eocd.writeUInt32LE(centralSize, 12);
  eocd.writeUInt32LE(centralOffset, 16);

  return Buffer.concat([localHeader, entryName, xml, centralHeader, entryName, eocd]);
}

describe('readAttachmentsFromPastedText', () => {
  it('accepts EXIF JPEGs whose SOF0 marker sits past the 64-byte sniff prefix', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'lmcode-paste-'));
    try {
      const jpegPath = join(dir, 'camera.jpg');
      const jpegBytes = exifJpegWithSofPast64Bytes(640, 480);
      writeFileSync(jpegPath, jpegBytes);

      const attachments = await readAttachmentsFromPastedText(`"${jpegPath}"`);

      expect(attachments).toHaveLength(1);
      expect(attachments?.[0]).toEqual({
        kind: 'image',
        bytes: jpegBytes,
        mimeType: 'image/jpeg',
      });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('extracts quoted OOXML .docx paths as document attachments', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'lmcode-paste-'));
    try {
      const docxPath = join(dir, 'brief.docx');
      writeFileSync(docxPath, minimalStoredDocx('Pasted Spec'));

      const attachments = await readAttachmentsFromPastedText(`'${docxPath}'`);

      expect(attachments).toHaveLength(1);
      expect(attachments?.[0]).toMatchObject({
        kind: 'document',
        sourceFormat: 'docx',
        filename: 'brief.docx',
        content: 'Pasted Spec',
        truncated: false,
      });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('rejects sensitive paths (.env) and remote UNC paths', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'lmcode-paste-'));
    try {
      const envPath = join(dir, '.env');
      writeFileSync(envPath, png(4, 4));

      expect(await readAttachmentsFromPastedText(envPath)).toBeNull();
      expect(await readAttachmentsFromPastedText('\\\\fileserver\\share\\photo.png')).toBeNull();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
