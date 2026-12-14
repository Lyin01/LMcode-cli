import { createReadStream } from 'node:fs';
import { mkdir, readdir, rename, rmdir, stat, unlink, writeFile } from 'node:fs/promises';
import type { DatabaseSync } from 'node:sqlite';
import { setTimeout as delay } from 'node:timers/promises';
import { dirname, join } from 'pathe';

import type { MemoryMemo, MemoryMemoKind, MemoryMemoListResult } from './models.js';
import { normalizeMemoKind, toSummary } from './models.js';
import { buildEmbeddingText, type EmbeddingEngine } from './embeddings.js';
import { STOP_WORDS } from './scoring.js';

const FILE_NAME = 'entries.jsonl';
const MIGRATION_MARKER = '.migrated';
const SQLITE_MIGRATION_MARKER = '.migrated-to-sqlite';

type DatabaseSyncConstructor = new (path: string, options?: { timeout?: number }) => DatabaseSync;
type EmbeddingTimer = NodeJS.Timeout;

interface EmbeddingJob {
  readonly id: string;
  readonly text: string;
  state: 'queued' | 'running';
  /** Number of failed embed attempts; jobs are dropped after the cap. */
  attempts: number;
}

/** Default cap for FTS/vector candidate pools used by search() and list(). */
const SEARCH_CANDIDATE_LIMIT = 200;

/** Transient embed failures get this many tries before the job is dropped. */
const MAX_EMBEDDING_ATTEMPTS = 3;

export class MemoryMemoStore {
  private readonly projectDir: string;
  private readonly jsonlPath: string;
  private readonly dbPath: string;
  private db: DatabaseSync | undefined;
  private initialized = false;
  private initialization: Promise<void> | undefined;
  private writeLock: Promise<unknown> = Promise.resolve();
  private embeddingEngine: EmbeddingEngine | undefined;
  private readonly embeddingJobs = new Map<string, EmbeddingJob>();
  private embeddingTimer: EmbeddingTimer | undefined;
  private embeddingFlush: Promise<boolean> | undefined;
  private embeddingBackgroundError: unknown;
  private closing: Promise<void> | undefined;
  /**
   * Terminal latch: set once `close()` has run. Any further use throws instead
   * of silently reopening the database and resurrecting released file handles
   * during process teardown.
   */
  private closed = false;

  constructor(projectDir: string) {
    this.projectDir = projectDir;
    this.jsonlPath = join(projectDir, 'memory', FILE_NAME);
    this.dbPath = join(projectDir, 'memory', 'memos.sqlite');
  }

  /**
   * Open the SQLite database and run schema migrations. Call this once after
   * construction before relying on reads/writes.
   */
  async init(): Promise<void> {
    if (this.closed) throw new Error('Memory store is closed');
    if (this.initialized) return;
    if (this.initialization !== undefined) return this.initialization;

    const initialization = this.initialize();
    this.initialization = initialization;
    try {
      await initialization;
    } finally {
      if (this.initialization === initialization) this.initialization = undefined;
    }
  }

  private async initialize(): Promise<void> {
    await this.ensureDir();

    let dbSyncClass: DatabaseSyncConstructor;
    try {
      const sqliteModule = await import('node:sqlite');
      dbSyncClass = sqliteModule.DatabaseSync;
    } catch (error) {
      throw new Error('Memory storage requires node:sqlite support', { cause: error });
    }

    try {
      // Busy-timeout: the main agent, every subagent, and the TUI each open
      // their own connection to the same memos.sqlite. Without it, a
      // cross-connection write conflict under WAL surfaces as an immediate
      // SQLITE_BUSY instead of waiting for the other writer to finish.
      this.db = new dbSyncClass(this.dbPath, { timeout: 5000 });
      this.db.exec('PRAGMA foreign_keys = ON;');
      this.db.exec('PRAGMA journal_mode = WAL;');
      this.db.exec('PRAGMA synchronous = NORMAL;');
      this.db.exec('PRAGMA temp_store = MEMORY;');
      this.createSchema();
      await this.migrateFromJsonl();
      this.initialized = true;
    } catch (error) {
      try {
        this.db?.close();
      } catch {
        // Preserve the initialization failure below.
      }
      this.db = undefined;
      throw new Error(`Failed to initialize memory store at ${this.dbPath}`, { cause: error });
    }
  }

  /** Iterate all memos from the database, newest first. Optionally filter by project directory. */
  async *read(options?: { projectDir?: string }): AsyncIterable<MemoryMemo> {
    this.assertReadable();
    await this.init();
    if (this.db === undefined) return;
    const projectDir = options?.projectDir;
    const stmt =
      projectDir === undefined
        ? this.db.prepare('SELECT * FROM memos ORDER BY recorded_at DESC')
        : this.db.prepare(
            "SELECT * FROM memos WHERE project_dir = ? OR project_dir = '' ORDER BY recorded_at DESC",
          );
    const rows = (
      projectDir === undefined ? stmt.all() : stmt.all(projectDir)
    ) as Array<Record<string, unknown>>;
    for (const row of rows) {
      yield rowToMemo(row);
    }
  }

  /** Append a memo. */
  async append(entry: MemoryMemo): Promise<void> {
    return this.withWriteLock(() => this.appendInternal(entry));
  }

  /** Delete a memo by id. */
  async delete(id: string): Promise<boolean> {
    return this.withWriteLock(() => this.deleteInternal(id));
  }

  /** Get a single memo by ID. */
  async get(id: string): Promise<MemoryMemo | undefined> {
    this.assertReadable();
    return this.getInternal(id);
  }

  /**
   * Fetch without the closing guard — write paths (update/delete) call this
   * from inside the write lock, which `close()` itself waits behind, so they
   * must not trip the closing check mid-write.
   */
  private async getInternal(id: string): Promise<MemoryMemo | undefined> {
    await this.init();
    if (this.db === undefined) return undefined;
    const stmt = this.db.prepare('SELECT * FROM memos WHERE id = ?');
    const row = stmt.get(id) as Record<string, unknown> | undefined;
    return row !== undefined ? rowToMemo(row) : undefined;
  }

  /**
   * Fail fast when a read races teardown: preparing on a half-closed
   * DatabaseSync would otherwise throw an opaque native error (or silently
   * reopen the store after close()). Write paths go through withWriteLock,
   * which performs the same check at entry.
   */
  private assertReadable(): void {
    if (this.closed) throw new Error('Memory store is closed');
    if (this.closing !== undefined) throw new Error('Memory store is closing');
  }

  /**
   * Full-text search over memos using the FTS5 index.
   *
   * Returns raw candidates newest first. Callers that need ranking should pass
   * the results to `rankMemos`. An empty or whitespace-only query returns an
   * empty array.
   */
  async search(
    query: string,
    options?: { candidateLimit?: number; projectDir?: string; prefix?: boolean },
  ): Promise<MemoryMemo[]> {
    this.assertReadable();
    await this.init();
    if (this.db === undefined) return [];
    const ftsQuery = buildFtsQuery(query, { prefix: options?.prefix });
    if (ftsQuery === undefined) return [];
    const limit = options?.candidateLimit ?? SEARCH_CANDIDATE_LIMIT;
    const projectDir = options?.projectDir;
    const runFts = (expr: string, orderByRank: boolean): Array<Record<string, unknown>> => {
      const orderClause = orderByRank ? 'ORDER BY f.rank, m.recorded_at DESC' : 'ORDER BY m.recorded_at DESC';
      const stmt =
        projectDir === undefined
          ? this.db!.prepare(
              `SELECT m.* FROM memos m
           JOIN memos_fts f ON m.rowid = f.rowid
           WHERE f.memos_fts MATCH ?
           ${orderClause} LIMIT ?`,
            )
          : this.db!.prepare(
              `SELECT m.* FROM memos m
           JOIN memos_fts f ON m.rowid = f.rowid
           WHERE f.memos_fts MATCH ? AND (m.project_dir = ? OR m.project_dir = '')
           ${orderClause} LIMIT ?`,
            );
      return (
        projectDir === undefined ? stmt.all(expr, limit) : stmt.all(expr, projectDir, limit)
      ) as Array<Record<string, unknown>>;
    };

    let rows = runFts(ftsQuery, false);
    if (rows.length === 0 && !options?.prefix) {
      const relaxedQuery = buildRelaxedFtsQuery(query);
      if (relaxedQuery !== undefined) {
        rows = runFts(relaxedQuery, true);
      }
    }
    return rows.map(rowToMemo);
  }

  /** List memos with optional full-text search, kind filter, and pagination. */
  async list(options?: {
    search?: string;
    limit?: number;
    offset?: number;
    projectDir?: string;
    /** Restrict results to these memo kinds (e.g. only user preferences). */
    kinds?: readonly MemoryMemoKind[];
  }): Promise<MemoryMemoListResult> {
    this.assertReadable();
    await this.init();
    if (this.db === undefined) return { memos: [], total: 0 };

    const search = options?.search?.toLowerCase().trim();
    const limit = options?.limit ?? 50;
    const offset = options?.offset ?? 0;
    const projectDir = options?.projectDir;
    const kinds = normalizeKindFilter(options?.kinds);

    if (search !== undefined && search.length > 0) {
      let candidates = await this.search(search, { projectDir });
      let scannedAll = false;
      // Preserve the pre-SQLite behavior: keyword search is intersected with a
      // substring filter so the exact query string must appear somewhere in the
      // memo text.
      if (candidates.length === 0) {
        // Try prefix wildcard query so partial tokens still match. Pass the
        // raw search text with the prefix flag — rebuilding an FTS expression
        // here and feeding it back through search() would tokenize away the
        // `*` operators and inject literal "and" terms, never matching.
        candidates = await this.search(search, { projectDir, prefix: true });
      }
      if (candidates.length === 0) {
        // Fallback: scan recent memos so tags and wording not captured by the
        // FTS index are still considered.
        scannedAll = true;
        for await (const memo of this.read({ projectDir })) {
          candidates.push(memo);
        }
      }
      const filtered = candidates.filter(
        (memo) => memoMatchesSearch(memo, search) && matchesKindFilter(memo, kinds),
      );
      // The FTS candidate pool is capped (SEARCH_CANDIDATE_LIMIT), so its size
      // is a lower bound, not the true total. When the cap was hit, count
      // exactly with a full scan (and collect the requested page slice if
      // pagination reaches past the FTS candidate cap).
      let total = filtered.length;
      let page = filtered.slice(offset, offset + limit);
      if (!scannedAll && candidates.length >= SEARCH_CANDIDATE_LIMIT) {
        const needsScannedPage = offset + limit > filtered.length;
        const scannedPage: MemoryMemo[] = [];
        total = 0;
        for await (const memo of this.read({ projectDir })) {
          if (memoMatchesSearch(memo, search) && matchesKindFilter(memo, kinds)) {
            if (needsScannedPage && total >= offset && scannedPage.length < limit) {
              scannedPage.push(memo);
            }
            total += 1;
          }
        }
        if (needsScannedPage) {
          page = scannedPage;
        }
      }
      return { memos: page.map(toSummary), total };
    }

    const { rows, total } = this.listAll(limit, offset, projectDir, kinds);
    return { memos: rows.map(toSummary), total };
  }

  /**
   * One-time migration from per-workDir memory stores to a global store.
   * Reads `<lmcodeHomeDir>/sessions/<workDirKey>/memory/entries.jsonl`
   * and appends valid entries to the global SQLite store.
   * Deletes the legacy per-session memory files afterwards and writes a marker
   * file so the migration only runs once.
   */
  static async migrateLegacyStores(
    lmcodeHomeDir: string,
    existingTarget?: MemoryMemoStore,
  ): Promise<void> {
    const target = existingTarget ?? new MemoryMemoStore(lmcodeHomeDir);
    const ownsTarget = existingTarget === undefined;
    const markerPath = join(lmcodeHomeDir, 'memory', MIGRATION_MARKER);

    try {
      await stat(markerPath);
      return; // already migrated
    } catch (error) {
      if (!isFileNotFound(error)) throw error;
    }

    try {
      const sessionsDir = join(lmcodeHomeDir, 'sessions');
      let sessionEntries: string[];
      try {
        sessionEntries = await readdir(sessionsDir, { withFileTypes: true })
          .then((entries) => entries.filter((e) => e.isDirectory()).map((e) => e.name));
      } catch (error) {
        if (!isFileNotFound(error)) throw error;
        await target.init();
        await writeFile(markerPath, '', 'utf8');
        return;
      }

      const migratedIds = new Set<string>();
      for await (const memo of target.read()) {
        migratedIds.add(memo.id);
      }

      let migratedCount = 0;
      const legacyPaths: string[] = [];
      for (const sessionKey of sessionEntries) {
        const legacyPath = join(sessionsDir, sessionKey, 'memory', FILE_NAME);
        const didRead = await readJsonlLines(legacyPath, async (rawLine) => {
          const memo = target.parseLine(rawLine, 0);
          if (memo === undefined || migratedIds.has(memo.id)) return;
          try {
            await target.append(memo);
            migratedCount++;
          } catch (error) {
            // A concurrent migration may have inserted the same id after this
            // run built migratedIds. Only suppress the conflict when the row is
            // now durably visible; all other persistence failures still abort.
            if ((await target.get(memo.id)) === undefined) throw error;
          }
          migratedIds.add(memo.id);
        });
        if (didRead) legacyPaths.push(legacyPath);
      }

      // Delete sources only after every readable file has been fully persisted.
      for (const legacyPath of legacyPaths) {
        await unlinkWithRetry(legacyPath);
        await rmdirWithRetry(dirname(legacyPath));
      }

      await writeFile(markerPath, `${migratedCount}\n`, 'utf8');
    } finally {
      // Close the temporary store's SQLite connection to avoid leaking a
      // DatabaseSync handle. On Windows, an unclosed connection keeps the
      // WAL/SHM files locked, causing EBUSY when the caller removes the
      // parent directory.
      if (ownsTarget) await target.close();
    }
  }

  /** @internal */
  parseLine(rawLine: string, _lineNumber: number): MemoryMemo | undefined {
    if (rawLine.length === 0) return undefined;
    try {
      const record = JSON.parse(rawLine) as Record<string, unknown>;
      if (record['type'] !== 'memory_memo' || !record['entry']) return undefined;
      const entry = record['entry'] as Record<string, unknown>;

      // Migrate v1 → v2 field names
      if (record['version'] === 1 || (entry['userRequirement'] !== undefined && entry['userNeed'] === undefined)) {
        const str = (v: unknown, fallback = ''): string => (typeof v === 'string' ? v : fallback);
        return {
          id: str(entry['id']),
          sourceSessionId: str(entry['sourceSessionId']),
          sourceSessionTitle: str(entry['sourceSessionTitle'], undefined as unknown as string),
          userNeed: str(entry['userRequirement']),
          approach: str(entry['solution']),
          outcome: str(entry['completionStatus']),
          whatFailed: str(entry['problemsEncountered'], 'none'),
          whatWorked: 'none',
          extractionSource: entry['extractionSource'] === 'exit' ? 'exit' : 'compaction',
          recordedAt: typeof entry['recordedAt'] === 'number' ? entry['recordedAt'] : 0,
          projectDir: str(entry['projectDir']),
        };
      }

      return entry as unknown as MemoryMemo;
    } catch {
      // Skip corrupted lines
      return undefined;
    }
  }

  private createSchema(): void {
    if (this.db === undefined) return;
    this.db.exec(`
      CREATE TABLE IF NOT EXISTS memos (
        id TEXT PRIMARY KEY,
        source_session_id TEXT NOT NULL,
        source_session_title TEXT,
        user_need TEXT NOT NULL,
        approach TEXT NOT NULL,
        outcome TEXT NOT NULL,
        what_failed TEXT NOT NULL DEFAULT 'none',
        what_worked TEXT NOT NULL DEFAULT 'none',
        extraction_source TEXT NOT NULL CHECK(extraction_source IN ('compaction', 'exit', 'manual')),
        recorded_at INTEGER NOT NULL,
        project_dir TEXT NOT NULL DEFAULT '',
        tags TEXT NOT NULL DEFAULT '[]',
        kind TEXT NOT NULL DEFAULT 'task'
      );

      CREATE VIRTUAL TABLE IF NOT EXISTS memos_fts USING fts5(
        user_need,
        approach,
        what_failed,
        what_worked,
        source_session_title,
        content=''
      );

      CREATE TABLE IF NOT EXISTS memory_embeddings (
        memory_id TEXT PRIMARY KEY REFERENCES memos(id) ON DELETE CASCADE,
        embedding_json TEXT NOT NULL,
        model TEXT NOT NULL DEFAULT 'bge-small-zh-v1.5',
        created_at INTEGER NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_memory_embeddings_created_at ON memory_embeddings(created_at DESC);
    `);
    this.migrateSchema();
  }

  private migrateSchema(): void {
    if (this.db === undefined) return;
    const info = this.db.prepare('PRAGMA table_info(memos)').all() as Array<{
      name: string;
    }>;
    const hasProjectDir = info.some((col) => col.name === 'project_dir');
    if (!hasProjectDir) {
      this.db.exec("ALTER TABLE memos ADD COLUMN project_dir TEXT NOT NULL DEFAULT ''");
    }
    const hasTags = info.some((col) => col.name === 'tags');
    if (!hasTags) {
      this.db.exec("ALTER TABLE memos ADD COLUMN tags TEXT NOT NULL DEFAULT '[]'");
    }
    const hasKind = info.some((col) => col.name === 'kind');
    if (!hasKind) {
      this.db.exec("ALTER TABLE memos ADD COLUMN kind TEXT NOT NULL DEFAULT 'task'");
    }
    // Ensure indexes exist even for databases created before these indexes were added.
    this.db.exec(`
      CREATE INDEX IF NOT EXISTS idx_memos_project_dir ON memos(project_dir);
      CREATE INDEX IF NOT EXISTS idx_memos_recorded_at ON memos(recorded_at DESC);
      CREATE INDEX IF NOT EXISTS idx_memory_embeddings_created_at ON memory_embeddings(created_at DESC);
    `);
    this.repairAndBackfillFts();
  }

  /**
   * Keep the contentless FTS5 index synchronized with `memos` across TS and
   * Rust runtimes. Pre-Wave-4 Rust wrote rows into `memos` without populating
   * `memos_fts`; issuing contentless `'delete'` on an unindexed row corrupts
   * the FTS5 b-tree (`SQLITE_CORRUPT_VTAB`). Verify integrity on startup (full
   * rebuild if corrupt) and backfill any rows missing from `memos_fts_docsize`.
   */
  private repairAndBackfillFts(): void {
    if (this.db === undefined) return;
    let corrupt = false;
    try {
      this.db.exec(`INSERT INTO memos_fts(memos_fts) VALUES ('integrity-check')`);
    } catch {
      corrupt = true;
    }

    if (corrupt) {
      this.db.exec('BEGIN IMMEDIATE');
      try {
        this.db.exec(`
          DROP TABLE IF EXISTS memos_fts;
          CREATE VIRTUAL TABLE memos_fts USING fts5(
            user_need,
            approach,
            what_failed,
            what_worked,
            source_session_title,
            content=''
          );
        `);
        const allRows = this.db
          .prepare('SELECT rowid AS _rowid, * FROM memos')
          .all() as Array<Record<string, unknown>>;
        const insertFts = this.db.prepare(
          `INSERT INTO memos_fts(rowid, user_need, approach, what_failed, what_worked, source_session_title)
           VALUES (?, ?, ?, ?, ?, ?)`,
        );
        for (const row of allRows) {
          const memo = rowToMemo(row);
          insertFts.run(
            Number(row['_rowid']),
            toFtsText(memo.userNeed),
            toFtsText(memo.approach),
            toFtsText(memo.whatFailed),
            toFtsText(memo.whatWorked),
            toFtsText(memo.sourceSessionTitle ?? ''),
          );
        }
        this.db.exec('COMMIT');
      } catch (cause) {
        safeRollback(this.db);
        throw new Error('Failed to rebuild memos_fts index', { cause });
      }
      return;
    }

    const missing = this.db
      .prepare(
        `SELECT m.rowid AS _rowid, m.* FROM memos m
         WHERE NOT EXISTS (SELECT 1 FROM memos_fts_docsize d WHERE d.id = m.rowid)`,
      )
      .all() as Array<Record<string, unknown>>;
    if (missing.length === 0) return;

    const insertFts = this.db.prepare(
      `INSERT INTO memos_fts(rowid, user_need, approach, what_failed, what_worked, source_session_title)
       VALUES (?, ?, ?, ?, ?, ?)`,
    );
    this.db.exec('BEGIN IMMEDIATE');
    try {
      for (const row of missing) {
        const memo = rowToMemo(row);
        insertFts.run(
          Number(row['_rowid']),
          toFtsText(memo.userNeed),
          toFtsText(memo.approach),
          toFtsText(memo.whatFailed),
          toFtsText(memo.whatWorked),
          toFtsText(memo.sourceSessionTitle ?? ''),
        );
      }
      this.db.exec('COMMIT');
    } catch (cause) {
      safeRollback(this.db);
      throw new Error('Failed to backfill memos_fts index', { cause });
    }
  }

  private async migrateFromJsonl(): Promise<void> {
    const markerPath = join(this.projectDir, 'memory', SQLITE_MIGRATION_MARKER);
    try {
      await stat(markerPath);
      return;
    } catch (error) {
      if (!isFileNotFound(error)) throw error;
    }

    const memos: MemoryMemo[] = [];
    const didRead = await readJsonlLines(this.jsonlPath, (rawLine) => {
      const memo = this.parseLine(rawLine, 0);
      if (memo !== undefined) memos.push(memo);
    });
    if (!didRead) {
      await writeFile(markerPath, '', 'utf8');
      return;
    }

    if (memos.length > 0) {
      this.insertMany(memos);
    }

    // Keep the legacy file as a backup; remove the old in-memory index.
    await archiveMigratedJsonl(this.jsonlPath);
    await unlink(join(this.projectDir, 'memory', 'index.json')).catch(() => {});
    await writeFile(markerPath, '', 'utf8');
  }

  private insertMany(memos: readonly MemoryMemo[]): void {
    if (this.db === undefined || memos.length === 0) return;
    const insert = this.db.prepare(
      `INSERT INTO memos (
        id, source_session_id, source_session_title, user_need, approach,
        outcome, what_failed, what_worked, extraction_source, recorded_at, project_dir, tags, kind
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(id) DO NOTHING
      RETURNING rowid`,
    );
    const insertFts = this.db.prepare(
      `INSERT INTO memos_fts(rowid, user_need, approach, what_failed, what_worked, source_session_title)
       VALUES (?, ?, ?, ?, ?, ?)`,
    );
    this.db.exec('BEGIN IMMEDIATE');
    try {
      for (const memo of memos) {
        const row = insert.get(
          memo.id,
          memo.sourceSessionId,
          memo.sourceSessionTitle ?? null,
          memo.userNeed,
          memo.approach,
          memo.outcome,
          memo.whatFailed,
          memo.whatWorked,
          memo.extractionSource,
          memo.recordedAt,
          memo.projectDir ?? '',
          JSON.stringify(memo.tags ?? []),
          memo.kind ?? 'task',
        ) as { rowid: number } | undefined;
        if (row === undefined) continue;
        insertFts.run(
          row.rowid,
          toFtsText(memo.userNeed),
          toFtsText(memo.approach),
          toFtsText(memo.whatFailed),
          toFtsText(memo.whatWorked),
          toFtsText(memo.sourceSessionTitle ?? ''),
        );
      }
      this.db.exec('COMMIT');
    } catch (err) {
      safeRollback(this.db);
      throw new Error(`Failed to migrate memos to SQLite: ${err instanceof Error ? err.message : String(err)}`);
    }
  }

  private async appendInternal(entry: MemoryMemo): Promise<void> {
    await this.init();
    if (this.db === undefined) return;
    const insert = this.db.prepare(
      `INSERT INTO memos (
        id, source_session_id, source_session_title, user_need, approach,
        outcome, what_failed, what_worked, extraction_source, recorded_at, project_dir, tags, kind
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      RETURNING rowid`,
    );
    const insertFts = this.db.prepare(
      `INSERT INTO memos_fts(rowid, user_need, approach, what_failed, what_worked, source_session_title)
       VALUES (?, ?, ?, ?, ?, ?)`,
    );
    this.db.exec('BEGIN IMMEDIATE');
    try {
      const row = insert.get(
        entry.id,
        entry.sourceSessionId,
        entry.sourceSessionTitle ?? null,
        entry.userNeed,
        entry.approach,
        entry.outcome,
        entry.whatFailed,
        entry.whatWorked,
        entry.extractionSource,
        entry.recordedAt,
        entry.projectDir ?? '',
        JSON.stringify(entry.tags ?? []),
        entry.kind ?? 'task',
      ) as { rowid: number };
      insertFts.run(
        row.rowid,
        toFtsText(entry.userNeed),
        toFtsText(entry.approach),
        toFtsText(entry.whatFailed),
        toFtsText(entry.whatWorked),
        toFtsText(entry.sourceSessionTitle ?? ''),
      );
      this.db.exec('COMMIT');
      this.scheduleEmbedding(entry);
    } catch (cause) {
      safeRollback(this.db);
      throw new Error('Failed to append memo', { cause });
    }
  }

  /** Update a memo by id. Returns true if the memo existed and was updated. */
  async update(id: string, patch: Partial<Omit<MemoryMemo, 'id'>>): Promise<boolean> {
    return this.withWriteLock(() => this.updateInternal(id, patch));
  }

  /** @internal */
  private async updateInternal(
    id: string,
    patch: Partial<Omit<MemoryMemo, 'id'>>,
  ): Promise<boolean> {
    await this.init();
    if (this.db === undefined) return false;

    const selectRow = this.db.prepare('SELECT rowid AS _rowid, * FROM memos WHERE id = ?');
    const update = this.db.prepare(
      `UPDATE memos SET
        rowid = (SELECT COALESCE(MAX(rowid), 0) + 1 FROM memos),
        source_session_id = ?,
        source_session_title = ?,
        user_need = ?,
        approach = ?,
        outcome = ?,
        what_failed = ?,
        what_worked = ?,
        extraction_source = ?,
        recorded_at = ?,
        project_dir = ?,
        tags = ?,
        kind = ?
      WHERE id = ?
      RETURNING rowid`,
    );
    const updateFts = this.db.prepare(
      `INSERT INTO memos_fts(rowid, user_need, approach, what_failed, what_worked, source_session_title)
       VALUES (?, ?, ?, ?, ?, ?)`,
    );
    this.db.exec('BEGIN IMMEDIATE');
    try {
      // Read the current row inside BEGIN IMMEDIATE so the contentless FTS5
      // delete always carries the exact committed text even under cross-process writers.
      const existingRow = selectRow.get(id) as Record<string, unknown> | undefined;
      if (existingRow === undefined) {
        safeRollback(this.db);
        return false;
      }
      const oldRowid = Number(existingRow['_rowid']);
      const existing = rowToMemo(existingRow);
      const updated: MemoryMemo = { ...existing, ...patch };
      const row = update.get(
        updated.sourceSessionId,
        updated.sourceSessionTitle ?? null,
        updated.userNeed,
        updated.approach,
        updated.outcome,
        updated.whatFailed,
        updated.whatWorked,
        updated.extractionSource,
        updated.recordedAt,
        updated.projectDir ?? '',
        JSON.stringify(updated.tags ?? []),
        updated.kind ?? 'task',
        id,
      ) as { rowid: number } | undefined;
      if (row === undefined) {
        safeRollback(this.db);
        return false;
      }
      this.deleteFtsEntry(oldRowid, existing);
      updateFts.run(
        row.rowid,
        toFtsText(updated.userNeed),
        toFtsText(updated.approach),
        toFtsText(updated.whatFailed),
        toFtsText(updated.whatWorked),
        toFtsText(updated.sourceSessionTitle ?? ''),
      );
      this.db.prepare('DELETE FROM memory_embeddings WHERE memory_id = ?').run(id);
      this.db.exec('COMMIT');
      this.scheduleEmbedding(updated);
      return true;
    } catch (cause) {
      safeRollback(this.db);
      throw new Error('Failed to update memo', { cause });
    }
  }

  private async deleteInternal(id: string): Promise<boolean> {
    await this.init();
    if (this.db === undefined) return false;
    const selectRow = this.db.prepare('SELECT rowid AS _rowid, * FROM memos WHERE id = ?');
    const deleteMemo = this.db.prepare('DELETE FROM memos WHERE id = ?');
    this.db.exec('BEGIN IMMEDIATE');
    try {
      const existingRow = selectRow.get(id) as Record<string, unknown> | undefined;
      if (existingRow === undefined) {
        safeRollback(this.db);
        return true;
      }
      const oldRowid = Number(existingRow['_rowid']);
      const existing = rowToMemo(existingRow);
      this.deleteFtsEntry(oldRowid, existing);
      deleteMemo.run(id);
      this.db.exec('COMMIT');
      this.embeddingJobs.delete(id);
      return true;
    } catch (cause) {
      safeRollback(this.db);
      throw new Error('Failed to delete memo', { cause });
    }
  }

  /**
   * Remove a memo's terms from the contentless FTS index. A 'delete' command
   * on a contentless FTS5 table is a silent no-op unless it carries the exact
   * column values that were inserted, so always pass the memo being removed.
   */
  private deleteFtsEntry(rowid: number, memo: MemoryMemo): void {
    if (this.db === undefined) return;
    const present = this.db
      .prepare('SELECT 1 FROM memos_fts_docsize WHERE id = ?')
      .get(rowid);
    if (present === undefined) return;
    this.db
      .prepare(
        `INSERT INTO memos_fts(memos_fts, rowid, user_need, approach, what_failed, what_worked, source_session_title)
         VALUES ('delete', ?, ?, ?, ?, ?, ?)`,
      )
      .run(
        rowid,
        toFtsText(memo.userNeed),
        toFtsText(memo.approach),
        toFtsText(memo.whatFailed),
        toFtsText(memo.whatWorked),
        toFtsText(memo.sourceSessionTitle ?? ''),
      );
  }

  /** Set the embedding engine. Call once after construction, before any writes. */
  setEmbeddingEngine(engine: EmbeddingEngine): void {
    this.embeddingEngine = engine;
    // Backfill memos that have no stored vector — legacy JSONL migrations
    // and writes made while the engine was unavailable would otherwise stay
    // invisible to vector search forever.
    void this.backfillMissingEmbeddings().catch((error: unknown) => {
      this.embeddingBackgroundError = error;
    });
  }

  private async backfillMissingEmbeddings(): Promise<void> {
    if (this.embeddingEngine?.available !== true) return;
    if (this.closed || this.closing !== undefined) return;
    await this.init();
    if (this.db === undefined) return;
    const activeModel = this.embeddingEngine.model ?? 'bge-small-zh-v1.5';
    const rows = this.db
      .prepare(
        `SELECT m.* FROM memos m
         LEFT JOIN memory_embeddings e ON e.memory_id = m.id AND e.model = ?
         WHERE e.memory_id IS NULL`,
      )
      .all(activeModel) as Array<Record<string, unknown>>;
    for (const row of rows) {
      this.scheduleEmbedding(rowToMemo(row));
    }
  }

  /** Check whether the store has any vector embeddings. */
  hasEmbeddings(): boolean {
    this.assertReadable();
    if (this.db === undefined) return false;
    const row = this.db.prepare('SELECT COUNT(*) as count FROM memory_embeddings').get() as
      | { count: number }
      | undefined;
    return (row?.count ?? 0) > 0;
  }

  /**
   * Return the subset of `ids` that already have a stored vector for the active
   * embedding model. Callers can distinguish memos that scored <= 0 cosine
   * similarity from memos that have not been embedded yet.
   */
  getEmbeddedMemoIds(ids: readonly string[]): Set<string> {
    this.assertReadable();
    if (this.db === undefined || ids.length === 0) return new Set();
    const placeholders = ids.map(() => '?').join(', ');
    const engineModel = this.embeddingEngine?.model;
    const sql =
      engineModel !== undefined
        ? `SELECT memory_id FROM memory_embeddings WHERE memory_id IN (${placeholders}) AND model = ?`
        : `SELECT memory_id FROM memory_embeddings WHERE memory_id IN (${placeholders})`;
    const params = engineModel !== undefined ? [...ids, engineModel] : [...ids];
    const rows = this.db.prepare(sql).all(...params) as Array<{ memory_id: string }>;
    return new Set(rows.map((r) => r.memory_id));
  }

  /** Access the embedding engine (may be undefined if not configured). */
  getEmbeddingEngine(): EmbeddingEngine | undefined {
    return this.embeddingEngine;
  }

  /**
   * Search memos by vector similarity. Returns memos sorted by cosine
   * similarity (highest first). Falls back to empty if no embeddings exist.
   *
   * Performance notes:
   * - candidateLimit bounds the SQL query so we never load every embedding.
   * - recencyCutoffDays lets callers ignore very old memos.
   * - projectDir is pushed into the SQL JOIN so unrelated projects are not
   *   considered at all.
   */
  async searchByVector(
    queryEmbedding: Float32Array,
    options?: {
      candidateLimit?: number;
      projectDir?: string;
      recencyCutoffDays?: number;
    },
  ): Promise<Array<{ memo: MemoryMemo; score: number }>> {
    this.assertReadable();
    await this.init();
    if (this.db === undefined) return [];

    const limit = options?.candidateLimit ?? SEARCH_CANDIDATE_LIMIT;
    const projectDir = options?.projectDir;
    const recencyCutoffDays = options?.recencyCutoffDays;
    const cutoffMs =
      recencyCutoffDays !== undefined && recencyCutoffDays > 0
        ? Date.now() - recencyCutoffDays * 24 * 60 * 60 * 1000
        : undefined;

    const conditions: string[] = [];
    const params: Array<string | number> = [];
    if (projectDir !== undefined) {
      conditions.push("(m.project_dir = ? OR m.project_dir = '')");
      params.push(projectDir);
    }
    if (cutoffMs !== undefined) {
      conditions.push('m.recorded_at > ?');
      params.push(cutoffMs);
    }
    // Vectors produced by a different embedding model are not comparable —
    // cosine across models yields meaningless scores, so filter them out.
    const engineModel = this.embeddingEngine?.model;
    if (engineModel !== undefined) {
      conditions.push('e.model = ?');
      params.push(engineModel);
    }
    const where = conditions.length > 0 ? `WHERE ${conditions.join(' AND ')}` : '';
    const stmt = this.db.prepare(`
      SELECT m.*, e.embedding_json AS _embedding_json
      FROM memory_embeddings e
      JOIN memos m ON m.id = e.memory_id
      ${where}
      ORDER BY m.recorded_at DESC
      LIMIT ?
    `);
    const rows = stmt.all(...params, limit) as Array<Record<string, unknown>>;

    if (rows.length === 0) return [];

    const scored: Array<{ row: Record<string, unknown>; score: number }> = [];
    for (const row of rows) {
      const embeddingJson = row['_embedding_json'];
      if (typeof embeddingJson !== 'string') continue;
      try {
        const parsed = JSON.parse(embeddingJson) as unknown;
        if (
          !Array.isArray(parsed) ||
          parsed.length === 0 ||
          !parsed.every((value): value is number => typeof value === 'number' && Number.isFinite(value))
        ) {
          continue;
        }
        const vec = new Float32Array(parsed);
        const similarity = this.embeddingEngine?.cosineSimilarity(queryEmbedding, vec) ?? 0;
        if (similarity > 0) {
          scored.push({ row, score: similarity });
        }
      } catch {
        // Skip corrupted embeddings
      }
    }

    scored.sort((a, b) => b.score - a.score);
    return scored.slice(0, limit).map(({ row, score }) => ({
      memo: rowToMemo(row),
      score,
    }));
  }

  /**
   * Schedule async embedding generation for a memo. Debounced — the actual
   * batch flush runs after a short quiet period. Never blocks the caller.
   */
  scheduleEmbedding(memo: MemoryMemo): void {
    if (this.embeddingEngine === undefined || !this.embeddingEngine.available) return;
    this.embeddingJobs.set(memo.id, {
      id: memo.id,
      text: buildEmbeddingText(memo),
      state: 'queued',
      attempts: 0,
    });
    if (this.closing !== undefined) return;
    if (this.embeddingTimer !== undefined) {
      clearTimeout(this.embeddingTimer);
    }
    // Debounce 2s — wait for a batch of writes to settle before flushing.
    this.embeddingTimer = setTimeout(() => {
      this.embeddingTimer = undefined;
      void this.flushEmbeddings().catch((error: unknown) => {
        // Keep the failure available for teardown diagnostics. Background
        // generation is optional, while explicit flushes still reject.
        this.embeddingBackgroundError = error;
      });
    }, 2000);
  }

  /** Flush all queued embeddings. Persistence failures are reported to the caller. */
  async flushEmbeddings(): Promise<void> {
    this.clearEmbeddingTimer();

    while (true) {
      let flush = this.embeddingFlush;
      if (flush === undefined) {
        const engine = this.embeddingEngine;
        if (engine === undefined || !engine.available || !this.hasQueuedEmbeddingJobs()) return;
        flush = this.startEmbeddingFlush(engine);
      }

      const drained = await flush;
      if (!this.hasQueuedEmbeddingJobs()) {
        this.embeddingBackgroundError = undefined;
        return;
      }
      // A transient engine failure left jobs queued — stop here instead of
      // spinning; the next scheduleEmbedding()/flushEmbeddings() retries them.
      if (!drained) return;
    }
  }

  private startEmbeddingFlush(engine: EmbeddingEngine): Promise<boolean> {
    const flush = this.drainEmbeddingJobs(engine);
    this.embeddingFlush = flush;
    void flush.then(
      () => {
        if (this.embeddingFlush === flush) this.embeddingFlush = undefined;
      },
      () => {
        if (this.embeddingFlush === flush) this.embeddingFlush = undefined;
      },
    );
    return flush;
  }

  private async drainEmbeddingJobs(engine: EmbeddingEngine): Promise<boolean> {
    while (engine.available && this.hasQueuedEmbeddingJobs()) {
      const status = await this.flushEmbeddingBatch(engine);
      // Engine hiccup: jobs were re-queued for a later flush — stop this
      // drain instead of hot-looping on embedBatch failures.
      if (status === 'retry-later') return false;
    }
    return !this.hasQueuedEmbeddingJobs();
  }

  private async flushEmbeddingBatch(engine: EmbeddingEngine): Promise<'ok' | 'retry-later'> {
    await this.init();
    const db = this.db;
    if (db === undefined) return 'ok';

    const jobs = [...this.embeddingJobs.values()].filter((job) => job.state === 'queued');
    if (jobs.length === 0) return 'ok';
    for (const job of jobs) job.state = 'running';

    try {
      return await this.processEmbeddingJobs(engine, db, jobs);
    } catch (error) {
      this.requeueEmbeddingJobs(jobs);
      throw error;
    }
  }

  private async processEmbeddingJobs(
    engine: EmbeddingEngine,
    db: DatabaseSync,
    jobs: readonly EmbeddingJob[],
  ): Promise<'ok' | 'retry-later'> {
    // Collect memos that still need embeddings for the active model.
    const engineModel = engine.model ?? 'bge-small-zh-v1.5';
    const pending: EmbeddingJob[] = [];
    for (const job of jobs) {
      if (this.embeddingJobs.get(job.id) !== job) continue;
      const row = db
        .prepare('SELECT memory_id FROM memory_embeddings WHERE memory_id = ? AND model = ?')
        .get(job.id, engineModel);
      if (row !== undefined) {
        this.embeddingJobs.delete(job.id);
        continue;
      }

      const memo = this.getMemoFromDatabase(job.id, db);
      if (memo === undefined) {
        this.embeddingJobs.delete(job.id);
      } else if (buildEmbeddingText(memo) !== job.text) {
        this.scheduleEmbedding(memo);
      } else {
        pending.push(job);
      }
    }

    if (pending.length === 0) return 'ok';

    const vectors = await engine.embedBatch(pending.map((item) => item.text));
    if (vectors === null) {
      // Transient engine failure — re-queue for a later flush instead of
      // dropping the jobs (a dropped memo stays invisible to vector search
      // until the next process start's backfill). Jobs that keep failing are
      // dropped after MAX_EMBEDDING_ATTEMPTS so one poison text cannot block
      // the queue forever.
      for (const job of pending) {
        if (this.embeddingJobs.get(job.id) !== job) continue;
        job.attempts += 1;
        if (job.attempts >= MAX_EMBEDDING_ATTEMPTS) {
          this.embeddingJobs.delete(job.id);
        } else {
          job.state = 'queued';
        }
      }
      return 'retry-later';
    }
    if (vectors.length !== pending.length) {
      throw new Error(
        `Embedding engine returned ${vectors.length} vectors for ${pending.length} memos`,
      );
    }

    const insert = db.prepare(
      'INSERT OR REPLACE INTO memory_embeddings (memory_id, embedding_json, model, created_at) VALUES (?, ?, ?, ?)',
    );
    const now = Date.now();
    const ready: Array<{ job: EmbeddingJob; vector: Float32Array }> = [];
    for (let index = 0; index < pending.length; index += 1) {
      const job = pending[index]!;
      if (this.embeddingJobs.get(job.id) !== job) continue;
      const memo = this.getMemoFromDatabase(job.id, db);
      if (memo === undefined) {
        this.embeddingJobs.delete(job.id);
      } else if (buildEmbeddingText(memo) !== job.text) {
        this.scheduleEmbedding(memo);
      } else {
        ready.push({ job, vector: vectors[index]! });
      }
    }
    if (ready.length === 0) return 'ok';

    db.exec('BEGIN IMMEDIATE');
    try {
      for (const { job, vector } of ready) {
        insert.run(
          job.id,
          JSON.stringify([...vector]),
          engineModel,
          now,
        );
      }
      db.exec('COMMIT');
      for (const { job } of ready) {
        if (this.embeddingJobs.get(job.id) === job) this.embeddingJobs.delete(job.id);
      }
      return 'ok';
    } catch (error) {
      safeRollback(db);
      throw new Error('Failed to persist memory embeddings', { cause: error });
    }
  }

  private hasQueuedEmbeddingJobs(): boolean {
    for (const job of this.embeddingJobs.values()) {
      if (job.state === 'queued') return true;
    }
    return false;
  }

  private requeueEmbeddingJobs(jobs: readonly EmbeddingJob[]): void {
    for (const job of jobs) {
      if (this.embeddingJobs.get(job.id) === job) job.state = 'queued';
    }
  }

  private getMemoFromDatabase(id: string, db = this.db): MemoryMemo | undefined {
    if (db === undefined) return undefined;
    const row = db.prepare('SELECT * FROM memos WHERE id = ?').get(id) as
      | Record<string, unknown>
      | undefined;
    return row === undefined ? undefined : rowToMemo(row);
  }

  private listAll(
    limit: number,
    offset: number,
    projectDir?: string,
    kinds?: ReadonlySet<MemoryMemoKind>,
  ): { rows: MemoryMemo[]; total: number } {
    if (this.db === undefined) return { rows: [], total: 0 };
    const clauses: string[] = [];
    const params: string[] = [];
    if (projectDir !== undefined) {
      clauses.push("(project_dir = ? OR project_dir = '')");
      params.push(projectDir);
    }
    if (kinds !== undefined) {
      const list = [...kinds];
      clauses.push(`kind IN (${list.map(() => '?').join(', ')})`);
      params.push(...list);
    }
    const where = clauses.length > 0 ? ` WHERE ${clauses.join(' AND ')}` : '';
    const countRow = this.db
      .prepare(`SELECT COUNT(*) as total FROM memos${where}`)
      .get(...params) as { total: number } | undefined;
    const total = countRow?.total ?? 0;
    const rows = this.db
      .prepare(`SELECT * FROM memos${where} ORDER BY recorded_at DESC LIMIT ? OFFSET ?`)
      .all(...params, limit, offset) as Array<Record<string, unknown>>;
    return { rows: rows.map(rowToMemo), total };
  }

  /**
   * Close the SQLite database connection and release all file handles.
   * Call this when the store is no longer needed (e.g., during session teardown)
   * to prevent EBUSY errors on Windows from lingering WAL/SHM files.
   *
   * Close is terminal: after awaiting `close()` any further read/write throws
   * `Memory store is closed` rather than silently reopening the database.
   */
  close(): Promise<void> {
    // Idempotent: a store that already finished closing stays closed.
    if (this.closed) return Promise.resolve();
    if (this.closing !== undefined) return this.closing;
    const closing = this.closeInternal();
    this.closing = closing;
    void closing.then(
      () => {
        this.closed = true;
        if (this.closing === closing) this.closing = undefined;
      },
      () => {
        this.closed = true;
        if (this.closing === closing) this.closing = undefined;
      },
    );
    return closing;
  }

  private async closeInternal(): Promise<void> {
    this.clearEmbeddingTimer();
    if (this.initialization !== undefined) {
      await this.initialization.catch(() => {
        // The initialization caller owns its failure; close still releases any handle.
      });
    }
    await this.writeLock.catch(() => {
      // A failed write has already rejected to its caller. It is still settled here.
    });

    let flushError: unknown;
    try {
      await this.flushEmbeddings();
    } catch (error) {
      flushError =
        this.embeddingBackgroundError !== undefined && this.embeddingBackgroundError !== error
          ? new AggregateError(
              [this.embeddingBackgroundError, error],
              'Failed to drain memory embeddings during close',
            )
          : error;
    }

    let closeError: unknown;
    if (this.db !== undefined) {
      try {
        // Non-blocking passive checkpoint before closing: lets SQLite itself
        // clean up WAL/SHM when the last connection closes, without kicking
        // active sibling connections (subagents, TUI) out of WAL mode or
        // stalling for the busy timeout.
        this.db.exec('PRAGMA wal_checkpoint(PASSIVE);');
      } catch {
        // Best-effort — the close below still releases the connection.
      }
      try {
        this.db.close();
      } catch (error) {
        closeError = error;
      } finally {
        this.db = undefined;
      }
    }
    this.initialized = false;

    if (flushError !== undefined && closeError !== undefined) {
      throw new AggregateError([flushError, closeError], 'Failed to close memory store');
    }
    if (flushError !== undefined) throw flushError;
    if (closeError !== undefined) throw closeError;
  }

  private clearEmbeddingTimer(): void {
    if (this.embeddingTimer === undefined) return;
    clearTimeout(this.embeddingTimer);
    this.embeddingTimer = undefined;
  }

  private async ensureDir(): Promise<void> {
    await mkdir(dirname(this.dbPath), { recursive: true });
  }

  private async withWriteLock<T>(fn: () => Promise<T>): Promise<T> {
    if (this.closing !== undefined) {
      throw new Error('Memory store is closing');
    }
    const previous = this.writeLock;
    const next = previous.then(fn, fn);
    this.writeLock = next;
    return next;
  }
}

async function readJsonlLines(
  filePath: string,
  visit: (line: string) => void | Promise<void>,
): Promise<boolean> {
  const stream = createReadStream(filePath, { encoding: 'utf8' });
  let pending = '';
  try {
    for await (const chunk of stream) {
      pending += String(chunk);
      let newlineIndex = pending.indexOf('\n');
      while (newlineIndex !== -1) {
        await visit(pending.slice(0, newlineIndex).replace(/\r$/, ''));
        pending = pending.slice(newlineIndex + 1);
        newlineIndex = pending.indexOf('\n');
      }
    }
    if (pending.length > 0) {
      await visit(pending.replace(/\r$/, ''));
    }
    return true;
  } catch (error) {
    if (isFileNotFound(error)) return false;
    throw error;
  } finally {
    stream.destroy();
  }
}

async function archiveMigratedJsonl(filePath: string): Promise<void> {
  const backupPath = `${filePath}.bak`;
  try {
    await rename(filePath, backupPath);
  } catch (error) {
    if (!isFileNotFound(error)) throw error;

    // Another store can finish the same idempotent migration between our
    // JSONL read and rename. Accept that race only when its backup is present;
    // a missing source with no backup still signals data loss or I/O failure.
    try {
      await stat(backupPath);
    } catch (backupError) {
      if (isFileNotFound(backupError)) throw error;
      throw backupError;
    }
  }
}

function isFileNotFound(error: unknown): boolean {
  return hasErrorCode(error, 'ENOENT');
}

function isDirectoryNotEmpty(error: unknown): boolean {
  return hasErrorCode(error, 'ENOTEMPTY') || hasErrorCode(error, 'EEXIST');
}

function isPermissionDenied(error: unknown): boolean {
  return hasErrorCode(error, 'EPERM') || hasErrorCode(error, 'EACCES');
}

/** True when the directory is gone, or still exists but holds no entries. */
async function isDirectoryEmptyOrMissing(dirPath: string): Promise<boolean> {
  try {
    const entries = await readdir(dirPath);
    return entries.length === 0;
  } catch (error) {
    if (isFileNotFound(error)) return true;
    throw error;
  }
}

function hasErrorCode(error: unknown, code: string): boolean {
  return (
    typeof error === 'object' &&
    error !== null &&
    'code' in error &&
    (error as { readonly code?: unknown }).code === code
  );
}

function rowToMemo(row: Record<string, unknown>): MemoryMemo {
  const sourceSessionTitle = row['source_session_title'];
  const projectDir = row['project_dir'];
  return {
    id: String(row['id']),
    sourceSessionId: String(row['source_session_id']),
    sourceSessionTitle: typeof sourceSessionTitle === 'string' ? sourceSessionTitle : undefined,
    userNeed: String(row['user_need']),
    approach: String(row['approach']),
    outcome: String(row['outcome']),
    whatFailed: String(row['what_failed']),
    whatWorked: String(row['what_worked']),
    extractionSource: row['extraction_source'] as 'compaction' | 'exit' | 'manual',
    recordedAt: Number(row['recorded_at']),
    projectDir: typeof projectDir === 'string' ? projectDir : '',
    tags: parseTags(row['tags']),
    kind: normalizeMemoKind(row['kind']),
  };
}

function normalizeKindFilter(
  kinds: readonly MemoryMemoKind[] | undefined,
): ReadonlySet<MemoryMemoKind> | undefined {
  return kinds === undefined || kinds.length === 0 ? undefined : new Set(kinds);
}

function matchesKindFilter(
  memo: MemoryMemo,
  kinds: ReadonlySet<MemoryMemoKind> | undefined,
): boolean {
  return kinds === undefined || kinds.has(normalizeMemoKind(memo.kind));
}

function parseTags(value: unknown): string[] | undefined {
  if (typeof value !== 'string' || value.length === 0) return undefined;
  try {
    const parsed = JSON.parse(value) as unknown;
    if (!Array.isArray(parsed)) return undefined;
    const tags = parsed.filter((t): t is string => typeof t === 'string');
    return tags.length > 0 ? tags : undefined;
  } catch {
    return undefined;
  }
}

function memoMatchesSearch(memo: MemoryMemo, search: string): boolean {
  const haystack = [
    memo.userNeed,
    memo.approach,
    memo.whatFailed,
    memo.whatWorked,
    memo.sourceSessionTitle ?? '',
    ...(memo.tags ?? []),
  ]
    .join(' ')
    .toLowerCase();
  return haystack.includes(search);
}

/**
 * Tokenize text so FTS5's unicode61 tokenizer can index mixed CJK/ASCII text.
 * CJK characters are split into individual characters separated by spaces, and
 * CJK/ASCII boundaries are also separated so "使用redis缓存" becomes searchable
 * by "redis" as well as by individual CJK characters.
 */
function toFtsText(text: string): string {
  const lower = text.toLowerCase();
  const withBoundaries = lower
    .replaceAll(/([一-鿿㐀-䶿])([a-z0-9])/g, '$1 $2')
    .replaceAll(/([a-z0-9])([一-鿿㐀-䶿])/g, '$1 $2');
  const parts = withBoundaries.split(/[^a-z0-9一-鿿㐀-䶿]+/);
  const tokens: string[] = [];
  for (const part of parts) {
    if (part.length === 0) continue;
    if (/^[a-z0-9]+$/.test(part)) {
      tokens.push(part);
    } else {
      // Split every CJK run into individual characters.
      for (const ch of part) {
        if (ch.length > 0) tokens.push(ch);
      }
    }
  }
  return tokens.join(' ');
}

function safeRollback(db: DatabaseSync): void {
  try {
    db.exec('ROLLBACK');
  } catch {
    // SQLite may have already rolled back the transaction automatically.
  }
}

function isTransientFsLockError(error: unknown): boolean {
  return isPermissionDenied(error) || hasErrorCode(error, 'EBUSY');
}

async function unlinkWithRetry(filePath: string): Promise<void> {
  const maxAttempts = 6;
  for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
    try {
      await unlink(filePath);
      return;
    } catch (error) {
      if (isFileNotFound(error)) return;
      if (isTransientFsLockError(error)) {
        if (attempt + 1 < maxAttempts) {
          await delay(10 * (1 << attempt));
          continue;
        }
        // Windows reports EPERM/EBUSY while a concurrent migration is finishing
        // an unlink on the same file (NTFS DELETE_PENDING). If the file is now
        // gone, treat cleanup as complete; a real permission error still throws.
        try {
          await stat(filePath);
        } catch (statError) {
          if (isFileNotFound(statError)) return;
        }
      }
      throw error;
    }
  }
}

async function rmdirWithRetry(dirPath: string): Promise<void> {
  const maxAttempts = 5;
  for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
    try {
      await rmdir(dirPath);
      return;
    } catch (error) {
      if (isFileNotFound(error) || isDirectoryNotEmpty(error)) return;
      if (isTransientFsLockError(error)) {
        if (attempt + 1 < maxAttempts) {
          await delay(10 * (1 << attempt));
          continue;
        }
        // Windows reports EPERM/EACCES/EBUSY while a concurrent migration (or a
        // virus scanner) is still deleting the same directory. Accept only when
        // nothing is left there; a real permission problem on a non-empty dir throws.
        if (await isDirectoryEmptyOrMissing(dirPath)) return;
      }
      throw error;
    }
  }
}

function buildFtsQuery(search: string, options?: { prefix?: boolean }): string | undefined {
  const ftsText = toFtsText(search);
  const tokens = ftsText.split(/\s+/).filter((t) => t.length > 0);
  if (tokens.length === 0) return undefined;
  const suffix = options?.prefix ? '*' : '';
  return tokens.map((t) => `"${t.replaceAll('"', '""')}"${suffix}`).join(' AND ');
}

/**
 * Fallback OR-based FTS5 query for multi-term natural-language searches when
 * strict AND returns zero rows. Uses non-stopword ASCII tokens (>= 2 chars)
 * and CJK adjacent-character phrase bigrams (`"a b"`) so single incidental
 * CJK characters never cause false-positive recall.
 */
function buildRelaxedFtsQuery(search: string): string | undefined {
  const lower = search.toLowerCase();
  const withBoundaries = lower
    .replaceAll(/([一-鿿㐀-䶿])([a-z0-9])/g, '$1 $2')
    .replaceAll(/([a-z0-9])([一-鿿㐀-䶿])/g, '$1 $2');
  const parts = withBoundaries.split(/[^a-z0-9一-鿿㐀-䶿]+/);
  const terms = new Set<string>();
  for (const part of parts) {
    if (part.length === 0) continue;
    if (/^[a-z0-9]+$/.test(part)) {
      if (part.length >= 2 && !STOP_WORDS.has(part)) {
        terms.add(`"${part.replaceAll('"', '""')}"`);
      }
    } else {
      const chars = Array.from(part);
      for (let i = 0; i + 1 < chars.length; i += 1) {
        const a = chars[i];
        const b = chars[i + 1];
        if (a !== undefined && b !== undefined) {
          const bigram = a + b;
          if (!STOP_WORDS.has(bigram) && !STOP_WORDS.has(a) && !STOP_WORDS.has(b)) {
            terms.add(`"${a} ${b}"`);
          }
        }
      }
    }
  }
  if (terms.size < 2) return undefined;
  return [...terms].join(' OR ');
}
