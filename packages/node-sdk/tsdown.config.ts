import { fileURLToPath } from 'node:url';

import { defineConfig } from 'tsdown';

import { rawTextPlugin } from '../../build/raw-text-plugin.mjs';

export default defineConfig({
  entry: ['./src/index.ts'],
  format: ['esm'],
  dts: false,
  outDir: 'dist',
  clean: true,
  plugins: [rawTextPlugin()],
  banner: {
    js: [
      "import { fileURLToPath as __cjsShimFileURLToPath } from 'node:url';",
      "import { dirname as __cjsShimDirname } from 'node:path';",
      'const __filename = __cjsShimFileURLToPath(import.meta.url);',
      'const __dirname = __cjsShimDirname(__filename);',
    ].join('\n'),
  },
  alias: {
    '@lmcode-cli/agent-core': fileURLToPath(new URL('../agent-core/src/index.ts', import.meta.url)),
    '@lmcode-cli/jian': fileURLToPath(new URL('../jian/src/index.ts', import.meta.url)),
    '@lmcode-cli/config': fileURLToPath(new URL('../config/src/index.ts', import.meta.url)),
    '@lmcode-cli/liumir': fileURLToPath(new URL('../liumir/src/index.ts', import.meta.url)),
  },
  deps: {
    alwaysBundle: [/^@lmcode-./],
    // Playwright reads package-relative runtime data such as browsers.json.
    // Bundling it into a hashed chunk breaks those lookups, so preserve the
    // optional package boundary and let each host decide how to ship it.
    neverBundle: ['playwright', 'playwright-core', 'pdfjs-dist'],
  },
});
