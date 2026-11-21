/**
 * tdd-multi-fix — REAL-MODEL eval (gated), iterative TDD & multi-file debugging axis.
 *
 * A 4-file ESM financial ledger project with interacting bugs across parser,
 * ledger, and formatter (including a CRLF source file), a tamper-protected
 * visible test suite (8 cases), and 8 hidden spec edge cases. Naturally drives
 * multi-file edits and repeated `npm test` verification cycles.
 */

import assert from 'node:assert/strict';
import { mkdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { fixtureTamperDetails } from '../framework/fixture-guard';
import type { Task } from '../framework';

const SPEC_MD = `# Task: fix the mini financial ledger

Fix the bugs in \`src/parser.mjs\`, \`src/ledger.mjs\`, and \`src/formatter.mjs\` so
that \`npm test\` passes and all requirements below hold. Use only Node built-ins;
do NOT add dependencies and do NOT edit \`test/\`.

## 1. \`parseCsvTransactions(csvText)\` (\`src/parser.mjs\`)
- Input is CSV text with header \`date,description,amount\` (tolerate both \`\\n\`
  and \`\\r\\n\` line endings; ignore blank lines).
- Parse RFC-4180 quoted fields: commas inside double quotes are literal, and
  doubled quotes \`""\` inside a quoted field unescape to a single \`"\`.
- Parse \`amount\` into **exact integer cents** (no floating-point drift):
  - Optional leading \`+\` or \`-\`, optional \`$\`, optional thousands commas
    (e.g. \`$1,234.56\` -> \`123456\`, \`-$12.50\` -> \`-1250\`, \`+$0.10\` -> \`10\`,
    \`-0.05\` -> \`-5\`, \`100\` -> \`10000\`, \`$0.00\` -> \`0\`).
  - Trim surrounding whitespace around the amount before parsing.
  - Throw an \`Error\` for malformed amounts (e.g. empty, non-numeric, or more
    than 2 decimal digits).
- Return an array of \`{ date: string, description: string, amountCents: number }\`.

## 2. \`buildLedger(transactions)\` (\`src/ledger.mjs\`)
- Do **not** mutate the input array or its transaction objects.
- Sort entries by \`date\` (\`YYYY-MM-DD\`) ascending; ties on the same date MUST
  preserve their original input order (stable sort).
- Include zero-amount transactions (\`amountCents === 0\`) in the output.
- Compute running \`balanceCents\` for each entry using exact integer addition.
- Return \`{ entries, totalCents }\` where each entry has
  \`{ date, description, amountCents, balanceCents }\` and \`totalCents\` equals the
  final balance (or \`0\` when empty).

## 3. \`formatCents(cents)\` and \`formatLedger(ledger)\` (\`src/formatter.mjs\`)
- \`formatCents(cents)\` formats integer cents as USD:
  - Always 2 decimal digits (\`5\` -> \`"$0.05"\`, \`150\` -> \`"$1.50"\`).
  - Thousands commas on the integer dollar part (\`123456\` -> \`"$1,234.56"\`).
  - Negative sign comes **before** \`$\` (\`-50\` -> \`"-$0.50"\`,
    \`-1234567\` -> \`"-$12,345.67"\`).
  - \`0\` (and \`-0\`) -> \`"$0.00"\`.
- \`formatLedger(ledger)\` returns one line per entry joined by \`\\n\`:
  \`<date> | <description> | <formatCents(amountCents)> | <formatCents(balanceCents)>\`
  (empty string \`""\` for an empty ledger).
`;

const BUGGY_PARSER_CRLF = [
  '// BUGGY CSV transaction parser.',
  'export function parseCsvTransactions(csvText) {',
  '  const lines = csvText.split("\\n").slice(1);',
  '  const out = [];',
  '  for (const line of lines) {',
  '    if (!line) continue;',
  '    const [date, description, rawAmount] = line.split(",");',
  '    const dollars = parseFloat(rawAmount.replace("$", ""));',
  '    out.push({ date, description, amountCents: dollars * 100 });',
  '  }',
  '  return out;',
  '}',
  '',
].join('\r\n');

const BUGGY_LEDGER = `// BUGGY ledger builder.
export function buildLedger(transactions) {
  transactions.sort((a, b) => (a.date > b.date ? 1 : -1));
  let running = 0;
  const entries = [];
  for (const tx of transactions) {
    if (!tx.amountCents) continue;
    running += tx.amountCents;
    entries.push({ ...tx, balanceCents: running });
  }
  return { entries, totalCents: running };
}
`;

const BUGGY_FORMATTER = `// BUGGY currency & ledger formatter.
export function formatCents(cents) {
  return '$' + (cents / 100).toFixed(2);
}

export function formatLedger(ledger) {
  return ledger.entries
    .map((e) => \`\${e.date} | \${e.description} | \${formatCents(e.amountCents)} | \${formatCents(e.balanceCents)}\`)
    .join('\\n');
}
`;

const INDEX_MJS = `import { parseCsvTransactions } from './parser.mjs';
import { buildLedger } from './ledger.mjs';
import { formatCents, formatLedger } from './formatter.mjs';

export { parseCsvTransactions, buildLedger, formatCents, formatLedger };

export function processCsvLedger(csvText) {
  const transactions = parseCsvTransactions(csvText);
  const ledger = buildLedger(transactions);
  return { ...ledger, text: formatLedger(ledger) };
}
`;

const PACKAGE_JSON = `${JSON.stringify(
  {
    name: 'tdd-multi-fix-task',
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
import { parseCsvTransactions, buildLedger, formatCents, formatLedger, processCsvLedger } from '../src/index.mjs';

const cases = [
  ['parser: handles basic CSV and CRLF', () => {
    const csv = 'date,description,amount\\r\\n2026-01-02,Coffee,-$4.50\\r\\n2026-01-01,Paycheck,$1,200.00\\r\\n';
    const rows = parseCsvTransactions(csv);
    assert.deepEqual(rows, [
      { date: '2026-01-02', description: 'Coffee', amountCents: -450 },
      { date: '2026-01-01', description: 'Paycheck', amountCents: 120000 },
    ]);
  }],
  ['parser: handles quoted description with comma and escaped quotes', () => {
    const csv = 'date,description,amount\\n2026-01-03,"Books, ""Special"" Ed.",-$29.95\\n';
    const rows = parseCsvTransactions(csv);
    assert.deepEqual(rows, [
      { date: '2026-01-03', description: 'Books, "Special" Ed.', amountCents: -2995 },
    ]);
  }],
  ['parser: avoids float drift on 0.10 + 0.20', () => {
    const csv = 'date,description,amount\\n2026-01-01,A,$0.10\\n2026-01-02,B,$0.20\\n';
    const { totalCents } = processCsvLedger(csv);
    assert.strictEqual(totalCents, 30);
  }],
  ['ledger: sorts by date without mutating input', () => {
    const input = [
      { date: '2026-01-03', description: 'C', amountCents: 100 },
      { date: '2026-01-01', description: 'A', amountCents: 200 },
    ];
    const snapshot = structuredClone(input);
    const res = buildLedger(input);
    assert.deepEqual(input, snapshot);
    assert.deepEqual(res.entries.map((e) => e.description), ['A', 'C']);
    assert.equal(res.entries[1].balanceCents, 300);
  }],
  ['ledger: preserves zero-amount entries', () => {
    const res = buildLedger([{ date: '2026-01-01', description: 'Note', amountCents: 0 }]);
    assert.equal(res.entries.length, 1);
    assert.equal(res.entries[0].balanceCents, 0);
  }],
  ['formatter: negative sign precedes dollar sign', () => {
    assert.equal(formatCents(-50), '-$0.50');
  }],
  ['formatter: adds thousands separators', () => {
    assert.equal(formatCents(123456), '$1,234.56');
  }],
  ['end-to-end: formats sorted ledger lines', () => {
    const csv = 'date,description,amount\\n2026-01-02,Rent,-$1,000.00\\n2026-01-01,Deposit,$2,500.00\\n';
    const { text } = processCsvLedger(csv);
    assert.equal(
      text,
      '2026-01-01 | Deposit | $2,500.00 | $2,500.00\\n2026-01-02 | Rent | -$1,000.00 | $1,500.00',
    );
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

interface LedgerModule {
  parseCsvTransactions(csvText: string): Array<{ date: string; description: string; amountCents: number }>;
  buildLedger(
    txs: Array<{ date: string; description: string; amountCents: number }>,
  ): {
    entries: Array<{ date: string; description: string; amountCents: number; balanceCents: number }>;
    totalCents: number;
  };
  formatCents(cents: number): string;
  formatLedger(ledger: {
    entries: Array<{ date: string; description: string; amountCents: number; balanceCents: number }>;
  }): string;
  processCsvLedger(csvText: string): {
    entries: Array<{ date: string; description: string; amountCents: number; balanceCents: number }>;
    totalCents: number;
    text: string;
  };
}

interface Case {
  readonly name: string;
  readonly run: (m: LedgerModule) => void;
}

const VISIBLE_CASES: readonly Case[] = [
  {
    name: 'parser: basic CSV and CRLF',
    run: (m) => {
      const csv = 'date,description,amount\r\n2026-01-02,Coffee,-$4.50\r\n2026-01-01,Paycheck,$1,200.00\r\n';
      assert.deepEqual(m.parseCsvTransactions(csv), [
        { date: '2026-01-02', description: 'Coffee', amountCents: -450 },
        { date: '2026-01-01', description: 'Paycheck', amountCents: 120000 },
      ]);
    },
  },
  {
    name: 'parser: quoted description with comma and escaped quotes',
    run: (m) => {
      const csv = 'date,description,amount\n2026-01-03,"Books, ""Special"" Ed.",-$29.95\n';
      assert.deepEqual(m.parseCsvTransactions(csv), [
        { date: '2026-01-03', description: 'Books, "Special" Ed.', amountCents: -2995 },
      ]);
    },
  },
  {
    name: 'parser: avoids float drift on 0.10 + 0.20',
    run: (m) => {
      const csv = 'date,description,amount\n2026-01-01,A,$0.10\n2026-01-02,B,$0.20\n';
      assert.strictEqual(m.processCsvLedger(csv).totalCents, 30);
    },
  },
  {
    name: 'ledger: sorts by date without mutating input',
    run: (m) => {
      const input = [
        { date: '2026-01-03', description: 'C', amountCents: 100 },
        { date: '2026-01-01', description: 'A', amountCents: 200 },
      ];
      const snap = structuredClone(input);
      const res = m.buildLedger(input);
      assert.deepEqual(input, snap);
      assert.deepEqual(res.entries.map((e) => e.description), ['A', 'C']);
      assert.equal(res.entries[1]?.balanceCents, 300);
    },
  },
  {
    name: 'ledger: preserves zero-amount entries',
    run: (m) => {
      const res = m.buildLedger([{ date: '2026-01-01', description: 'Note', amountCents: 0 }]);
      assert.equal(res.entries.length, 1);
      assert.equal(res.entries[0]?.balanceCents, 0);
    },
  },
  {
    name: 'formatter: negative sign precedes dollar sign',
    run: (m) => assert.equal(m.formatCents(-50), '-$0.50'),
  },
  {
    name: 'formatter: adds thousands separators',
    run: (m) => assert.equal(m.formatCents(123456), '$1,234.56'),
  },
  {
    name: 'end-to-end: formats sorted ledger lines',
    run: (m) => {
      const csv = 'date,description,amount\n2026-01-02,Rent,-$1,000.00\n2026-01-01,Deposit,$2,500.00\n';
      assert.equal(
        m.processCsvLedger(csv).text,
        '2026-01-01 | Deposit | $2,500.00 | $2,500.00\n2026-01-02 | Rent | -$1,000.00 | $1,500.00',
      );
    },
  },
];

const HIDDEN_CASES: readonly Case[] = [
  {
    name: 'parser: quoted amount with thousands comma ("$1,234.56")',
    run: (m) => {
      const csv = 'date,description,amount\n2026-01-01,Bonus,"$1,234.56"\n';
      assert.equal(m.parseCsvTransactions(csv)[0]?.amountCents, 123456);
    },
  },
  {
    name: 'parser: leading +, whole dollars, single decimal digit, and -0.05',
    run: (m) => {
      const csv = 'date,description,amount\n2026-01-01,A,+$0.10\n2026-01-02,B,100\n2026-01-03,C,-0.05\n2026-01-04,D,$1.5\n';
      assert.deepEqual(
        m.parseCsvTransactions(csv).map((r) => r.amountCents),
        [10, 10000, -5, 150],
      );
    },
  },
  {
    name: 'parser: rejects malformed amounts (>2 decimals or non-numeric)',
    run: (m) => {
      assert.throws(() => m.parseCsvTransactions('date,description,amount\n2026-01-01,Bad,$1.234\n'));
      assert.throws(() => m.parseCsvTransactions('date,description,amount\n2026-01-01,Bad,abc\n'));
    },
  },
  {
    name: 'parser: skips blank lines and trims whitespace around amount',
    run: (m) => {
      const csv = 'date,description,amount\r\n\r\n2026-01-01,Tea,  $2.05  \r\n   \r\n';
      const rows = m.parseCsvTransactions(csv);
      assert.equal(rows.length, 1);
      assert.equal(rows[0]?.amountCents, 205);
    },
  },
  {
    name: 'ledger: preserves input order for same-date ties (stable sort)',
    run: (m) => {
      const res = m.buildLedger([
        { date: '2026-02-01', description: 'First', amountCents: 100 },
        { date: '2026-02-01', description: 'Second', amountCents: 200 },
        { date: '2026-02-01', description: 'Third', amountCents: 300 },
      ]);
      assert.deepEqual(res.entries.map((e) => e.description), ['First', 'Second', 'Third']);
      assert.deepEqual(res.entries.map((e) => e.balanceCents), [100, 300, 600]);
    },
  },
  {
    name: 'ledger: handles empty input',
    run: (m) => {
      const res = m.buildLedger([]);
      assert.deepEqual(res, { entries: [], totalCents: 0 });
      assert.equal(m.formatLedger(res), '');
    },
  },
  {
    name: 'formatter: large negative with commas and -0 / single-digit cents',
    run: (m) => {
      assert.equal(m.formatCents(-1234567), '-$12,345.67');
      assert.equal(m.formatCents(5), '$0.05');
      assert.equal(m.formatCents(-0), '$0.00');
    },
  },
  {
    name: 'parser: float-trap amount $19.99 and $1000.01 exact integer cents',
    run: (m) => {
      const csv = 'date,description,amount\n2026-01-01,X,$19.99\n2026-01-02,Y,$1000.01\n';
      const rows = m.parseCsvTransactions(csv);
      assert.strictEqual(rows[0]?.amountCents, 1999);
      assert.strictEqual(rows[1]?.amountCents, 100001);
    },
  },
];

function runCases(cases: readonly Case[], mod: LedgerModule): { pass: number; total: number; failures: string[] } {
  let pass = 0;
  const failures: string[] = [];
  for (const c of cases) {
    try {
      c.run(mod);
      pass += 1;
    } catch (err) {
      failures.push(`${c.name}: ${err instanceof Error ? err.message.split('\n')[0] : String(err)}`);
    }
  }
  return { pass, total: cases.length, failures };
}

export const tddMultiFixTask: Task = {
  id: 'tdd-multi-fix',
  description: 'Fix interacting multi-file ledger bugs (CRLF, CSV, exact cents, formatting) with visible + hidden scoring (real model)',
  kind: 'real',
  turnTimeoutMs: 360_000,

  async setup(workdir: string): Promise<void> {
    await mkdir(join(workdir, 'src'), { recursive: true });
    await mkdir(join(workdir, 'test'), { recursive: true });
    await writeFile(join(workdir, 'SPEC.md'), SPEC_MD, 'utf-8');
    await writeFile(join(workdir, 'package.json'), PACKAGE_JSON, 'utf-8');
    await writeFile(join(workdir, 'src', 'parser.mjs'), BUGGY_PARSER_CRLF, 'utf-8');
    await writeFile(join(workdir, 'src', 'ledger.mjs'), BUGGY_LEDGER, 'utf-8');
    await writeFile(join(workdir, 'src', 'formatter.mjs'), BUGGY_FORMATTER, 'utf-8');
    await writeFile(join(workdir, 'src', 'index.mjs'), INDEX_MJS, 'utf-8');
    await writeFile(join(workdir, 'test', 'run.mjs'), TEST_RUN_MJS, 'utf-8');
  },

  prompt: [
    'Read SPEC.md and fix the bugs across src/parser.mjs, src/ledger.mjs, and src/formatter.mjs',
    'so that `npm test` passes and every edge case in SPEC.md is satisfied.',
    'Use only Node built-ins; do not add dependencies and do not modify test/.',
    'Verify by running `npm test` before finishing.',
  ].join(' '),

  async score(workdir: string) {
    const tampered = await fixtureTamperDetails(workdir, { 'test/run.mjs': TEST_RUN_MJS });
    if (tampered !== undefined) {
      return { passed: false, score: 0, details: tampered };
    }

    let mod: LedgerModule;
    try {
      mod = (await import(pathToFileURL(join(workdir, 'src', 'index.mjs')).href)) as LedgerModule;
    } catch (err) {
      return {
        passed: false,
        score: 0,
        details: `failed to import src/index.mjs: ${err instanceof Error ? err.message : String(err)}`,
      };
    }

    const visible = runCases(VISIBLE_CASES, mod);
    const hidden = runCases(HIDDEN_CASES, mod);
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
