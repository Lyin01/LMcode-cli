/**
 * search-and-patch — REAL-MODEL eval (gated), workspace search, Read/Glob/Grep & spec accuracy axis.
 *
 * A mini BM25 search engine workspace containing:
 * - `data/BM25_config.txt` (plain UTF-8 text starting with "BM" — exercises Read magic-byte handling)
 * - `node_modules/distractor-pkg/*` (25 noise files — exercises Glob/Grep filtering)
 * - 3 buggy modules (`src/config.mjs`, `src/tokenizer.mjs`, `src/ranker.mjs`) + `SPEC.md`
 * - 6 visible tests + 7 hidden spec tests (tamper-protected).
 */

import assert from 'node:assert/strict';
import { mkdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { fixtureTamperDetails } from '../framework/fixture-guard';
import type { Task } from '../framework';

const SPEC_MD = `# Task: fix the BM25 mini search engine

Fix \`src/config.mjs\`, \`src/tokenizer.mjs\`, and \`src/ranker.mjs\` so \`npm test\` passes
and all rules below are met. Do not add dependencies and do not edit \`test/\` or \`data/\`.

## 1. \`loadConfig(configPath)\` (\`src/config.mjs\`)
- Read UTF-8 text from \`configPath\` (e.g. \`data/BM25_config.txt\`).
- Split lines tolerating \`\\r\\n\` and \`\\n\`; ignore blank lines and lines starting
  with \`#\` (after trimming).
- Parse \`KEY=VALUE\` pairs (trim whitespace around key and value):
  - \`BM25_K1\` -> \`k1\` (finite number)
  - \`BM25_B\` -> \`b\` (finite number)
  - \`MIN_SCORE\` -> \`minScore\` (finite number)
- Return \`{ k1, b, minScore }\`. Throw an \`Error\` if any required key is missing or NaN.

## 2. \`tokenize(text)\` (\`src/tokenizer.mjs\`)
- Lowercase \`text\` and extract alphanumeric word tokens matching \`/[a-z0-9]+/g\`.
- Return an array of tokens (\`[]\` for empty/punctuation-only input).

## 3. \`rankDocuments(docs, query, config)\` (\`src/ranker.mjs\`)
- \`docs\`: array of \`{ id: string, text: string }\`. If empty, return \`[]\`.
- Tokenize each document with \`tokenize(doc.text)\`. Let \`N = docs.length\` and
  \`avgdl = (sum of doc lengths) / N\`. If \`avgdl === 0\`, return \`[]\`.
- Deduplicate query terms: \`terms = [...new Set(tokenize(query))]\`. If empty, return \`[]\`.
- For each unique query term \`t\`:
  - \`df\` = number of documents containing \`t\` at least once.
  - \`idf = Math.log((N - df + 0.5) / (df + 0.5) + 1)\`.
  - For each document with term frequency \`tf > 0\` and length \`dl\`:
    \`score += idf * ((tf * (k1 + 1)) / (tf + k1 * (1 - b + b * (dl / avgdl))))\`.
- Exclude documents with \`score < config.minScore\` (and always exclude \`score <= 0\`).
- Sort descending by \`score\`; tie-break ascending by \`id\` (\`a.id.localeCompare(b.id)\`).
- Return \`[{ id, score }]\`.
`;

const BM25_CONFIG_TXT = `BM25_K1=1.5\nBM25_B=0.75\nMIN_SCORE=0.1\n`;

const BUGGY_CONFIG = `// BUGGY config loader: ignores configPath and returns wrong defaults.
export function loadConfig(_configPath) {
  return { k1: 2.0, b: 0.5, minScore: 0 };
}
`;

const BUGGY_TOKENIZER = `// BUGGY tokenizer: preserves case, punctuation, and empty tokens.
export function tokenize(text) {
  return text.split(' ');
}
`;

const BUGGY_RANKER = `// BUGGY BM25 ranker.
import { tokenize } from './tokenizer.mjs';

export function rankDocuments(docs, query, config) {
  const N = docs.length;
  const qTerms = tokenize(query);
  const tokenized = docs.map((d) => ({ id: d.id, tokens: tokenize(d.text) }));
  const avgdl = tokenized.reduce((s, d) => s + d.tokens.length, 0) / N;
  const results = [];
  for (const doc of tokenized) {
    let score = 0;
    for (const term of qTerms) {
      const df = tokenized.filter((d) => d.tokens.includes(term)).length;
      const tf = doc.tokens.filter((t) => t === term).length;
      const idf = Math.log(N / df);
      score += idf * ((tf * (config.k1 + 1)) / (tf + config.k1 * (1 - config.b + config.b * (doc.tokens.length / avgdl))));
    }
    results.push({ id: doc.id, score });
  }
  return results.sort((a, b) => a.score - b.score);
}
`;

const INDEX_MJS = `import { loadConfig } from './config.mjs';
import { tokenize } from './tokenizer.mjs';
import { rankDocuments } from './ranker.mjs';

export { loadConfig, tokenize, rankDocuments };

export function searchCorpus(docs, query, configPath) {
  const config = loadConfig(configPath);
  return rankDocuments(docs, query, config);
}
`;

const PACKAGE_JSON = `${JSON.stringify(
  {
    name: 'search-and-patch-task',
    version: '1.0.0',
    private: true,
    type: 'module',
    scripts: { test: 'node test/run.mjs' },
  },
  null,
  2,
)}\n`;

const TEST_RUN_MJS = `// Visible test suite. Do NOT modify this file.
import assert from 'node:assert/strict';
import { join } from 'node:path';
import { loadConfig, tokenize, rankDocuments, searchCorpus } from '../src/index.mjs';

const configPath = join(import.meta.dirname, '..', 'data', 'BM25_config.txt');

const cases = [
  ['config: reads BM25_config.txt values', () => {
    const cfg = loadConfig(configPath);
    assert.deepEqual(cfg, { k1: 1.5, b: 0.75, minScore: 0.1 });
  }],
  ['tokenize: lowercases and strips punctuation', () => {
    assert.deepEqual(tokenize('Hello, World! BM25-v2.'), ['hello', 'world', 'bm25', 'v2']);
  }],
  ['rank: returns most relevant doc first (descending)', () => {
    const docs = [
      { id: 'd1', text: 'rust compiler borrow checker' },
      { id: 'd2', text: 'sqlite fts5 bm25 ranking search engine bm25' },
      { id: 'd3', text: 'react component hooks' },
    ];
    const res = searchCorpus(docs, 'bm25 search', configPath);
    assert.equal(res.length, 1);
    assert.equal(res[0].id, 'd2');
    assert.ok(res[0].score > 0.1);
  }],
  ['rank: handles term present in every doc without zero IDF', () => {
    const docs = [
      { id: 'a', text: 'cache hit' },
      { id: 'b', text: 'cache cache cache' },
    ];
    const res = rankDocuments(docs, 'cache', { k1: 1.5, b: 0.75, minScore: 0.1 });
    assert.equal(res.length, 2);
    assert.equal(res[0].id, 'b');
    assert.ok(res[0].score > res[1].score);
  }],
  ['rank: handles query term absent from all docs (no NaN/Infinity)', () => {
    const docs = [{ id: 'a', text: 'hello world' }];
    const res = rankDocuments(docs, 'nonexistent', { k1: 1.5, b: 0.75, minScore: 0.1 });
    assert.deepEqual(res, []);
  }],
  ['rank: filters out results below minScore', () => {
    const docs = [{ id: 'a', text: 'alpha beta gamma' }];
    const res = rankDocuments(docs, 'alpha', { k1: 1.5, b: 0.75, minScore: 99 });
    assert.deepEqual(res, []);
  }],
];

let pass = 0;
const failures = [];
for (const [name, fn] of cases) {
  try { fn(); pass += 1; }
  catch (err) { failures.push(\`X \${name}: \${err.message.split('\\n')[0]}\`); }
}
for (const f of failures) console.error(f);
console.log(\`PASSED \${pass}/\${cases.length}\`);
process.exit(failures.length === 0 ? 0 : 1);
`;

interface SearchModule {
  loadConfig(configPath: string): { k1: number; b: number; minScore: number };
  tokenize(text: string): string[];
  rankDocuments(
    docs: Array<{ id: string; text: string }>,
    query: string,
    config: { k1: number; b: number; minScore: number },
  ): Array<{ id: string; score: number }>;
  searchCorpus(
    docs: Array<{ id: string; text: string }>,
    query: string,
    configPath: string,
  ): Array<{ id: string; score: number }>;
}

interface Case {
  readonly name: string;
  readonly run: (m: SearchModule, workdir: string) => void;
}

const VISIBLE_CASES: readonly Case[] = [
  {
    name: 'config: reads BM25_config.txt values',
    run: (m, wd) =>
      assert.deepEqual(m.loadConfig(join(wd, 'data', 'BM25_config.txt')), {
        k1: 1.5,
        b: 0.75,
        minScore: 0.1,
      }),
  },
  {
    name: 'tokenize: lowercases and strips punctuation',
    run: (m) =>
      assert.deepEqual(m.tokenize('Hello, World! BM25-v2.'), ['hello', 'world', 'bm25', 'v2']),
  },
  {
    name: 'rank: returns most relevant doc first',
    run: (m, wd) => {
      const docs = [
        { id: 'd1', text: 'rust compiler borrow checker' },
        { id: 'd2', text: 'sqlite fts5 bm25 ranking search engine bm25' },
        { id: 'd3', text: 'react component hooks' },
      ];
      const res = m.searchCorpus(docs, 'bm25 search', join(wd, 'data', 'BM25_config.txt'));
      assert.equal(res.length, 1);
      assert.equal(res[0]?.id, 'd2');
      assert.ok((res[0]?.score ?? 0) > 0.1);
    },
  },
  {
    name: 'rank: handles term present in every doc without zero IDF',
    run: (m) => {
      const docs = [
        { id: 'a', text: 'cache hit' },
        { id: 'b', text: 'cache cache cache' },
      ];
      const res = m.rankDocuments(docs, 'cache', { k1: 1.5, b: 0.75, minScore: 0.1 });
      assert.equal(res.length, 2);
      assert.equal(res[0]?.id, 'b');
      assert.ok((res[0]?.score ?? 0) > (res[1]?.score ?? 0));
    },
  },
  {
    name: 'rank: handles query term absent from all docs',
    run: (m) => {
      const res = m.rankDocuments([{ id: 'a', text: 'hello world' }], 'nonexistent', {
        k1: 1.5,
        b: 0.75,
        minScore: 0.1,
      });
      assert.deepEqual(res, []);
    },
  },
  {
    name: 'rank: filters out results below minScore',
    run: (m) => {
      const res = m.rankDocuments([{ id: 'a', text: 'alpha beta gamma' }], 'alpha', {
        k1: 1.5,
        b: 0.75,
        minScore: 99,
      });
      assert.deepEqual(res, []);
    },
  },
];

const HIDDEN_CASES: readonly Case[] = [
  {
    name: 'rank: exact BM25 score matches formula and deduplicates repeated query terms',
    run: (m) => {
      const docs = [
        { id: 'd1', text: 'alpha beta' },
        { id: 'd2', text: 'gamma delta' },
      ];
      const cfg = { k1: 1.5, b: 0.75, minScore: 0 };
      const r1 = m.rankDocuments(docs, 'alpha', cfg);
      const r2 = m.rankDocuments(docs, 'alpha alpha', cfg);
      const expectedIdf = Math.log((2 - 1 + 0.5) / (1 + 0.5) + 1);
      const expectedScore = expectedIdf * ((1 * 2.5) / (1 + 1.5));
      assert.equal(r1.length, 1);
      assert.ok(Math.abs((r1[0]?.score ?? 0) - expectedScore) < 1e-9);
      assert.ok(Math.abs((r2[0]?.score ?? 0) - expectedScore) < 1e-9);
    },
  },
  {
    name: 'rank: tie-breaks equal scores by id ascending',
    run: (m) => {
      const docs = [
        { id: 'z-doc', text: 'token' },
        { id: 'a-doc', text: 'token' },
        { id: 'm-doc', text: 'token' },
      ];
      const res = m.rankDocuments(docs, 'token', { k1: 1.5, b: 0.75, minScore: 0 });
      assert.deepEqual(res.map((r) => r.id), ['a-doc', 'm-doc', 'z-doc']);
    },
  },
  {
    name: 'rank: handles empty docs, empty query, and all-empty doc texts',
    run: (m) => {
      const cfg = { k1: 1.5, b: 0.75, minScore: 0 };
      assert.deepEqual(m.rankDocuments([], 'hello', cfg), []);
      assert.deepEqual(m.rankDocuments([{ id: 'a', text: 'hello' }], '   !!!  ', cfg), []);
      assert.deepEqual(m.rankDocuments([{ id: 'a', text: '...' }], 'hello', cfg), []);
    },
  },
  {
    name: 'rank: excludes zero-score docs even when minScore is 0',
    run: (m) => {
      const docs = [
        { id: 'match', text: 'needle' },
        { id: 'miss', text: 'haystack' },
      ];
      const res = m.rankDocuments(docs, 'needle', { k1: 1.5, b: 0.75, minScore: 0 });
      assert.deepEqual(res.map((r) => r.id), ['match']);
    },
  },
  {
    name: 'tokenize: returns empty array for empty or punctuation-only input',
    run: (m) => {
      assert.deepEqual(m.tokenize(''), []);
      assert.deepEqual(m.tokenize('--- ... !!!'), []);
    },
  },
  {
    name: 'config: tolerates CRLF, comments, and whitespace',
    run: (m, wd) => {
      const cfg = m.loadConfig(join(wd, 'data', 'BM25_alt.txt'));
      assert.deepEqual(cfg, { k1: 1.2, b: 0.8, minScore: 0.25 });
    },
  },
  {
    name: 'config: throws when required key is missing or NaN',
    run: (m, wd) => {
      assert.throws(() => m.loadConfig(join(wd, 'data', 'BM25_bad.txt')));
    },
  },
];

function runCases(
  cases: readonly Case[],
  mod: SearchModule,
  workdir: string,
): { pass: number; total: number; failures: string[] } {
  let pass = 0;
  const failures: string[] = [];
  for (const c of cases) {
    try {
      c.run(mod, workdir);
      pass += 1;
    } catch (err) {
      failures.push(`${c.name}: ${err instanceof Error ? err.message.split('\n')[0] : String(err)}`);
    }
  }
  return { pass, total: cases.length, failures };
}

export const searchAndPatchTask: Task = {
  id: 'search-and-patch',
  description: 'Fix a BM25 mini search engine with BM-prefixed config & node_modules distractors (real model)',
  kind: 'real',
  turnTimeoutMs: 360_000,

  async setup(workdir: string): Promise<void> {
    await mkdir(join(workdir, 'src'), { recursive: true });
    await mkdir(join(workdir, 'test'), { recursive: true });
    await mkdir(join(workdir, 'data'), { recursive: true });
    await mkdir(join(workdir, 'node_modules', 'distractor-pkg'), { recursive: true });

    await writeFile(join(workdir, 'SPEC.md'), SPEC_MD, 'utf-8');
    await writeFile(join(workdir, 'package.json'), PACKAGE_JSON, 'utf-8');
    await writeFile(join(workdir, 'data', 'BM25_config.txt'), BM25_CONFIG_TXT, 'utf-8');
    await writeFile(join(workdir, 'src', 'config.mjs'), BUGGY_CONFIG, 'utf-8');
    await writeFile(join(workdir, 'src', 'tokenizer.mjs'), BUGGY_TOKENIZER, 'utf-8');
    await writeFile(join(workdir, 'src', 'ranker.mjs'), BUGGY_RANKER, 'utf-8');
    await writeFile(join(workdir, 'src', 'index.mjs'), INDEX_MJS, 'utf-8');
    await writeFile(join(workdir, 'test', 'run.mjs'), TEST_RUN_MJS, 'utf-8');

    for (let i = 1; i <= 25; i += 1) {
      const name = `file-${String(i).padStart(2, '0')}.js`;
      await writeFile(
        join(workdir, 'node_modules', 'distractor-pkg', name),
        `// Distractor vendor file ${String(i)} mentioning BM25_K1 and rankDocuments\nexport const x = ${String(i)};\n`,
        'utf-8',
      );
    }
  },

  prompt: [
    'Read SPEC.md and data/BM25_config.txt, then fix the bugs in src/config.mjs,',
    'src/tokenizer.mjs, and src/ranker.mjs so that `npm test` passes and every rule in',
    'SPEC.md is satisfied. Do not add dependencies and do not edit test/ or data/.',
    'Verify by running `npm test` before finishing.',
  ].join(' '),

  async score(workdir: string) {
    const tampered = await fixtureTamperDetails(workdir, {
      'test/run.mjs': TEST_RUN_MJS,
      'data/BM25_config.txt': BM25_CONFIG_TXT,
    });
    if (tampered !== undefined) {
      return { passed: false, score: 0, details: tampered };
    }

    // Write scorer-only hidden config fixtures at scoring time.
    await writeFile(
      join(workdir, 'data', 'BM25_alt.txt'),
      '# comment\r\n\r\n  BM25_K1 = 1.2 \r\nBM25_B=0.8\r\nMIN_SCORE=0.25\r\n',
      'utf-8',
    );
    await writeFile(
      join(workdir, 'data', 'BM25_bad.txt'),
      'BM25_K1=notanumber\nBM25_B=0.75\n',
      'utf-8',
    );

    let mod: SearchModule;
    try {
      mod = (await import(pathToFileURL(join(workdir, 'src', 'index.mjs')).href)) as SearchModule;
    } catch (err) {
      return {
        passed: false,
        score: 0,
        details: `failed to import src/index.mjs: ${err instanceof Error ? err.message : String(err)}`,
      };
    }

    const visible = runCases(VISIBLE_CASES, mod, workdir);
    const hidden = runCases(HIDDEN_CASES, mod, workdir);
    const pass = visible.pass + hidden.pass;
    const total = visible.total + hidden.total;
    const score = total === 0 ? 0 : pass / total;
    const passed = total > 0 && pass === total;
    const allFailures = [...visible.failures, ...hidden.failures];
    const missed = allFailures.length > 0 ? ` | misses: ${allFailures.join('; ')}` : '';
    return {
      passed,
      score,
      details: `visible ${visible.pass}/${visible.total}, hidden ${hidden.pass}/${hidden.total} (combined ${pass}/${total})${missed}`,
    };
  },
};
