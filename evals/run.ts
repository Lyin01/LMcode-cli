/**
 * Eval harness entry point. Run with:
 *   pnpm eval                      # all tasks (real ones skip without a model)
 *   pnpm eval smoke-plumbing       # just one task by id
 *   pnpm eval smoke-plumbing fix-failing-fn
 *
 * Exits non-zero iff any non-skipped task failed (so it's CI-friendly). Skipped
 * tasks (e.g. real-model tasks with no model configured) never fail the run.
 */

import { writeFile } from 'node:fs/promises';

import {
  aggregate,
  fakeProviderSetup,
  formatDetails,
  formatSummary,
  formatTable,
  resolveRealModel,
  runTask,
  skippedResult,
  startFakeProvider,
  type RunResult,
  type Task,
} from './framework';
import { csvMedianDebugTask } from './tasks/csv-median-debug';
import { envParserTask } from './tasks/env-parser';
import { exprEvalTask } from './tasks/expr-eval';
import { fixFailingFnTask } from './tasks/fix-failing-fn';
import { kvCacheStabilityTask } from './tasks/kv-cache-stability';
import { parallelSchedulerAndSafetyTask } from './tasks/parallel-scheduler-and-safety';
import { resilienceRetryRecoveryTask } from './tasks/resilience-retry-recovery';
import { searchAndPatchTask } from './tasks/search-and-patch';
import { smokePlumbingTask } from './tasks/smoke-plumbing';
import { specDriftTask } from './tasks/spec-drift';
import { tddMultiFixTask } from './tasks/tdd-multi-fix';

const ALL_TASKS: readonly Task[] = [
  smokePlumbingTask,
  kvCacheStabilityTask,
  parallelSchedulerAndSafetyTask,
  resilienceRetryRecoveryTask,
  fixFailingFnTask,
  envParserTask,
  csvMedianDebugTask,
  exprEvalTask,
  specDriftTask,
  tddMultiFixTask,
  searchAndPatchTask,
];

interface ParsedArgs {
  readonly filters: string[];
  readonly jsonOut?: string | undefined;
}

function parseCliArgs(argv: readonly string[]): ParsedArgs {
  const filters: string[] = [];
  let jsonOut: string | undefined;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]!;
    if (arg === '--json' && i + 1 < argv.length) {
      jsonOut = argv[i + 1];
      i += 1;
      continue;
    }
    if (arg.startsWith('--json=')) {
      jsonOut = arg.slice('--json='.length);
      continue;
    }
    if (!arg.startsWith('-')) {
      filters.push(arg);
    }
  }
  return { filters, jsonOut };
}

function selectTasks(filters: readonly string[]): Task[] {
  if (filters.length === 0) return [...ALL_TASKS];

  const byId = new Map(ALL_TASKS.map((t) => [t.id, t]));
  const selected: Task[] = [];
  for (const id of filters) {
    const task = byId.get(id);
    if (!task) {
      console.error(`Unknown task id: "${id}". Known: ${[...byId.keys()].join(', ')}`);
      process.exit(2);
    }
    selected.push(task);
  }
  return selected;
}

async function runFakeTask(task: Task): Promise<RunResult> {
  const server = await startFakeProvider(
    task.fakeScript !== undefined
      ? { steps: task.fakeScript }
      : { responseText: 'Acknowledged — plumbing smoke OK.' },
  );
  try {
    return await runTask({
      task,
      provider: fakeProviderSetup(server.baseUrl),
      turnTimeoutMs: task.turnTimeoutMs,
      getCapturedRequests: server.requests,
    });
  } finally {
    await server.close().catch(() => {});
  }
}

async function runRealTask(task: Task): Promise<RunResult> {
  const resolution = resolveRealModel();
  if (!resolution.setup) {
    return skippedResult(task, resolution.skipReason ?? 'real model not configured');
  }
  return runTask({ task, provider: resolution.setup, turnTimeoutMs: task.turnTimeoutMs });
}

async function main(): Promise<void> {
  const parsed = parseCliArgs(process.argv.slice(2));
  const tasks = selectTasks(parsed.filters);
  console.log(`Running ${tasks.length} eval task(s): ${tasks.map((t) => t.id).join(', ')}\n`);

  const results: RunResult[] = [];
  for (const task of tasks) {
    process.stdout.write(`→ ${task.id} (${task.kind}) ... `);
    const result = task.kind === 'fake' ? await runFakeTask(task) : await runRealTask(task);
    const status = result.skipped ? 'SKIP' : result.passed ? 'PASS' : 'FAIL';
    process.stdout.write(`${status}\n`);
    results.push(result);
  }

  const agg = aggregate(results);
  console.log(`\n${formatTable(results)}\n`);
  const details = formatDetails(results);
  if (details) console.log(`${details}\n`);
  console.log(formatSummary(agg));

  if (parsed.jsonOut !== undefined && parsed.jsonOut.length > 0) {
    await writeFile(
      parsed.jsonOut,
      `${JSON.stringify({ timestamp: new Date().toISOString(), aggregate: agg, results }, null, 2)}\n`,
      'utf-8',
    );
  }

  // Fail the process iff a non-skipped task failed. Prefer a natural drain
  // over process.exit(): hard-exiting while the harness's sockets are still
  // closing has been observed to abort natively on Windows
  // (`!(handle->flags & UV_HANDLE_CLOSING)` in libuv's win/async.c). The
  // unref'd watchdog only fires if a leaked handle would otherwise hang us.
  process.exitCode = agg.allPassed ? 0 : 1;
  const watchdog = setTimeout(() => process.exit(agg.allPassed ? 0 : 1), 30_000);
  watchdog.unref();
}

main().catch((error) => {
  console.error('Eval harness crashed:', error);
  process.exit(1);
});
