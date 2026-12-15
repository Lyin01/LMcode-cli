import { describe, expect, it } from 'vitest';

import { extractUserInput } from '#/cli/run-stream-json';

describe('extractUserInput', () => {
  it('returns plain string for text-only array content', () => {
    const input = extractUserInput({
      type: 'user',
      message: {
        role: 'user',
        content: [
          { type: 'text', text: 'first line' },
          { type: 'text', text: 'second line' },
        ],
      },
    });

    expect(input).toBe('first line\nsecond line');
  });

  it('preserves validated base64 raster images alongside text and in image-only messages', () => {
    const pngB64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=';

    const mixed = extractUserInput({
      type: 'user',
      message: {
        role: 'user',
        content: [
          { type: 'text', text: 'describe this' },
          {
            type: 'image',
            source: { type: 'base64', media_type: 'image/png', data: pngB64 },
          },
        ],
      },
    });

    expect(mixed).toEqual([
      { type: 'text', text: 'describe this' },
      { type: 'image_url', imageUrl: { url: `data:image/png;base64,${pngB64}` } },
    ]);

    const imageOnly = extractUserInput({
      type: 'user',
      message: {
        role: 'user',
        content: [
          {
            type: 'image',
            source: { type: 'base64', media_type: 'IMAGE/JPEG', data: '/9j/4AAQ\nSkZJRg==' },
          },
        ],
      },
    });

    expect(imageOnly).toEqual([
      { type: 'image_url', imageUrl: { url: 'data:image/jpeg;base64,/9j/4AAQSkZJRg==' } },
    ]);
  });

  it('drops unsupported image MIME types such as SVG', () => {
    const input = extractUserInput({
      type: 'user',
      message: {
        role: 'user',
        content: [
          {
            type: 'image',
            source: { type: 'base64', media_type: 'image/svg+xml', data: 'PHN2Zy8+' },
          },
        ],
      },
    });

    expect(input).toBeNull();
  });
});
