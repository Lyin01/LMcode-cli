//! SQLite-backed memo store.
//!
//! Uses the same database file and schema as the TypeScript implementation
//! (`~/.lmcode/memory/memos.sqlite`), so memos written by either side are
//! visible to the other. The FTS index is owned by the TS side; the Rust
//! reader scans all rows, so it never depends on the index being populated.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, Transaction, params};

use crate::error::MemoryError;
use crate::memo::{MemoKind, MemoryMemo};

const SCHEMA_TABLES: &str = "
CREATE TABLE IF NOT EXISTS memos (
  id TEXT PRIMARY KEY,
  source_session_id TEXT NOT NULL,
  source_session_title TEXT,
  user_need TEXT NOT NULL,
  approach TEXT NOT NULL,
  outcome TEXT NOT NULL,
  what_failed TEXT NOT NULL DEFAULT 'none',
  what_worked TEXT NOT NULL DEFAULT 'none',
  extraction_source TEXT NOT NULL,
  recorded_at INTEGER NOT NULL,
  project_dir TEXT NOT NULL DEFAULT '',
  tags TEXT NOT NULL DEFAULT '[]',
  kind TEXT NOT NULL DEFAULT 'task'
);
CREATE TABLE IF NOT EXISTS memory_embeddings (
  memory_id TEXT PRIMARY KEY REFERENCES memos(id) ON DELETE CASCADE,
  embedding_json TEXT NOT NULL,
  model TEXT NOT NULL DEFAULT 'bge-small-zh-v1.5',
  created_at INTEGER NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS memos_fts USING fts5(
  user_need,
  approach,
  what_failed,
  what_worked,
  source_session_title,
  content='',
  tokenize='unicode61'
);
";

/// Indexes are created after the column migrations (they may reference
/// columns that older databases gain through `ALTER TABLE`).
const SCHEMA_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS idx_memos_project_dir ON memos(project_dir);
CREATE INDEX IF NOT EXISTS idx_memos_kind_recorded_at ON memos(kind, recorded_at DESC);
CREATE INDEX IF NOT EXISTS idx_memory_embeddings_created_at ON memory_embeddings(created_at DESC);
";

/// Fields a caller may change on an existing memo. `None` keeps the stored
/// value. An empty `tags` vec is a real patch: it clears the tags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoPatch {
    pub user_need: Option<String>,
    pub approach: Option<String>,
    pub outcome: Option<String>,
    pub what_failed: Option<String>,
    pub what_worked: Option<String>,
    pub tags: Option<Vec<String>>,
}

/// A handle to the memo database. Cheap to clone via `Arc`; all operations
/// take the internal lock.
pub struct MemoStore {
    conn: Mutex<Connection>,
    path: PathBuf,
    version: AtomicU64,
}

impl MemoStore {
    /// Default database path: `$LMCODE_HOME/memory/memos.sqlite` or
    /// `~/.lmcode/memory/memos.sqlite`.
    pub fn default_path() -> PathBuf {
        let home = std::env::var("LMCODE_HOME")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".lmcode")
            });
        home.join("memory").join("memos.sqlite")
    }

    /// Open (creating if needed) the store at `path`.
    pub fn open(path: &Path) -> Result<Self, MemoryError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)?;
        // Set busy_timeout BEFORE journal_mode = WAL so concurrent openers wait
        // rather than failing immediately with SQLITE_BUSY during WAL switch.
        connection.execute_batch(
            "PRAGMA busy_timeout = 5000; PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;",
        )?;
        let store = Self {
            conn: Mutex::new(connection),
            path: path.to_path_buf(),
            version: AtomicU64::new(0),
        };
        store.init_schema()?;
        Ok(store)
    }

    /// Monotonic write counter bumped on every committed mutation (`append`,
    /// `update`, `delete`, or transactional consolidation). Callers such as
    /// prompt injectors can cache rendered briefings while `version()` is
    /// unchanged.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    fn init_schema(&self) -> Result<(), MemoryError> {
        let connection = self.conn.lock().unwrap();
        // 1. Tables first (indexes may reference migrated columns).
        connection.execute_batch(SCHEMA_TABLES)?;
        // 2. Incremental columns shared with the TS implementation:
        //    databases created by older versions lack them (mirrors the TS
        //    migrations in `packages/memory/src/store.ts`).
        let existing = {
            let mut statement = connection.prepare("PRAGMA table_info(memos)")?;
            statement
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<String>, _>>()?
        };
        let migrations: &[(&str, &str)] = &[
            (
                "project_dir",
                "ALTER TABLE memos ADD COLUMN project_dir TEXT NOT NULL DEFAULT ''",
            ),
            (
                "tags",
                "ALTER TABLE memos ADD COLUMN tags TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "kind",
                "ALTER TABLE memos ADD COLUMN kind TEXT NOT NULL DEFAULT 'task'",
            ),
        ];
        for (column, statement) in migrations {
            if !existing.iter().any(|name| name == column) {
                connection.execute_batch(statement)?;
            }
        }
        // 3. Indexes last.
        connection.execute_batch(SCHEMA_INDEXES)?;
        // 4. Verify & backfill the contentless FTS5 index so rows written by
        //    pre-Wave-4 builds never trigger SQLITE_CORRUPT_VTAB on delete/update.
        drop(connection);
        self.repair_and_backfill_fts()?;
        Ok(())
    }

    fn repair_and_backfill_fts(&self) -> Result<(), MemoryError> {
        let mut connection = self.conn.lock().unwrap();
        let corrupt = connection
            .execute_batch("INSERT INTO memos_fts(memos_fts) VALUES ('integrity-check');")
            .is_err();
        if corrupt {
            let tx =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "DROP TABLE IF EXISTS memos_fts;
                 CREATE VIRTUAL TABLE memos_fts USING fts5(
                   user_need,
                   approach,
                   what_failed,
                   what_worked,
                   source_session_title,
                   content='',
                   tokenize='unicode61'
                 );",
            )?;
            let rows: Vec<(i64, MemoryMemo)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, source_session_id, source_session_title, user_need, approach,
                            outcome, what_failed, what_worked, extraction_source, recorded_at,
                            project_dir, tags, kind, rowid
                     FROM memos",
                )?;
                let mapped =
                    stmt.query_map([], |row| Ok((row.get::<_, i64>(13)?, row_to_memo(row)?)))?;
                mapped.collect::<Result<Vec<_>, _>>()?
            };
            for (rowid, memo) in rows {
                insert_fts_in_tx(&tx, rowid, &memo)?;
            }
            tx.commit()?;
            return Ok(());
        }

        // Fast read-only probe before taking a write lock.
        let has_missing: bool = connection
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM memos m
                    WHERE NOT EXISTS (SELECT 1 FROM memos_fts_docsize d WHERE d.id = m.rowid)
                 )",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|v| v != 0)?;
        if !has_missing {
            return Ok(());
        }
        // Re-query missing rows INSIDE `BEGIN IMMEDIATE` so concurrent deletes or
        // updates cannot cause ghost/stale rows in the contentless FTS5 table.
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let missing: Vec<(i64, MemoryMemo)> = {
            let mut stmt = tx.prepare(
                "SELECT m.id, m.source_session_id, m.source_session_title, m.user_need,
                        m.approach, m.outcome, m.what_failed, m.what_worked, m.extraction_source,
                        m.recorded_at, m.project_dir, m.tags, m.kind, m.rowid
                 FROM memos m
                 WHERE NOT EXISTS (SELECT 1 FROM memos_fts_docsize d WHERE d.id = m.rowid)",
            )?;
            let mapped =
                stmt.query_map([], |row| Ok((row.get::<_, i64>(13)?, row_to_memo(row)?)))?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };
        for (rowid, memo) in missing {
            insert_fts_in_tx(&tx, rowid, &memo)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Insert or replace a memo, keeping the shared contentless FTS5 index in
    /// sync inside the same transaction.
    pub fn append(&self, memo: &MemoryMemo) -> Result<(), MemoryError> {
        let mut connection = self.conn.lock().unwrap();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        append_in_tx(&tx, memo)?;
        tx.commit()?;
        self.version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// All memos, newest first.
    pub fn all(&self) -> Result<Vec<MemoryMemo>, MemoryError> {
        let connection = self.conn.lock().unwrap();
        let mut statement = connection.prepare(
            "SELECT id, source_session_id, source_session_title, user_need, approach,
                    outcome, what_failed, what_worked, extraction_source, recorded_at,
                    project_dir, tags, kind
             FROM memos ORDER BY recorded_at DESC",
        )?;
        let rows = statement.query_map([], row_to_memo)?;
        let mut memos = Vec::new();
        for row in rows {
            memos.push(row?);
        }
        Ok(memos)
    }

    /// Memos filtered by `kind`, newest first (uses `idx_memos_kind_recorded_at`).
    pub fn list_by_kind(&self, kind: MemoKind) -> Result<Vec<MemoryMemo>, MemoryError> {
        let connection = self.conn.lock().unwrap();
        let mut statement = connection.prepare(
            "SELECT id, source_session_id, source_session_title, user_need, approach,
                    outcome, what_failed, what_worked, extraction_source, recorded_at,
                    project_dir, tags, kind
             FROM memos WHERE kind = ?1 ORDER BY recorded_at DESC",
        )?;
        let rows = statement.query_map([kind.as_str()], row_to_memo)?;
        let mut memos = Vec::new();
        for row in rows {
            memos.push(row?);
        }
        Ok(memos)
    }

    /// Search memos through the shared `memos_fts` FTS5 index (BM25-ranked),
    /// matching the TypeScript `toFtsText` tokenization so CJK/ASCII queries
    /// work across both runtimes.
    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<MemoryMemo>, MemoryError> {
        let Some(fts_query) = build_fts_query(query) else {
            return Ok(Vec::new());
        };
        let connection = self.conn.lock().unwrap();
        let mut statement = connection.prepare(
            "SELECT m.id, m.source_session_id, m.source_session_title, m.user_need, m.approach,
                    m.outcome, m.what_failed, m.what_worked, m.extraction_source, m.recorded_at,
                    m.project_dir, m.tags, m.kind
             FROM memos_fts f
             JOIN memos m ON m.rowid = f.rowid
             WHERE memos_fts MATCH ?1
             ORDER BY bm25(memos_fts)
             LIMIT ?2",
        )?;
        let rows = statement.query_map(params![fts_query, limit as i64], row_to_memo)?;
        let mut memos = Vec::new();
        for row in rows {
            memos.push(row?);
        }
        Ok(memos)
    }

    /// Find one memo by id.
    pub fn find_by_id(&self, id: &str) -> Result<Option<MemoryMemo>, MemoryError> {
        let connection = self.conn.lock().unwrap();
        let mut statement = connection.prepare(
            "SELECT id, source_session_id, source_session_title, user_need, approach,
                    outcome, what_failed, what_worked, extraction_source, recorded_at,
                    project_dir, tags, kind
             FROM memos WHERE id = ?1",
        )?;
        let mut rows = statement.query_map([id], row_to_memo)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Delete a memo; returns whether a row was removed.
    pub fn delete(&self, id: &str) -> Result<bool, MemoryError> {
        let mut connection = self.conn.lock().unwrap();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let removed = delete_in_tx(&tx, id)?;
        tx.commit()?;
        if removed {
            self.version.fetch_add(1, Ordering::Release);
        }
        Ok(removed)
    }

    /// Run a batch of memo reads/inserts/deletes inside one `BEGIN IMMEDIATE`
    /// SQLite transaction (used by dream consolidation so partial failures roll
    /// back atomically).
    pub(crate) fn run_in_tx<T, F>(&self, f: F) -> Result<T, MemoryError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, MemoryError>,
    {
        let mut connection = self.conn.lock().unwrap();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        tx.commit()?;
        self.version.fetch_add(1, Ordering::Release);
        Ok(value)
    }

    /// Patch one memo. Returns `false` when the id is missing.
    ///
    /// Only the fields set on `patch` change. Both the row's embedding and its
    /// `memos_fts` entry are updated in the same transaction.
    pub fn update(&self, id: &str, patch: &MemoPatch) -> Result<bool, MemoryError> {
        let mut connection = self.conn.lock().unwrap();
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = load_with_rowid_in_tx(&transaction, id)?;
        let Some((old_rowid, old_memo)) = existing else {
            return Ok(false);
        };
        let mut memo = old_memo.clone();
        if let Some(value) = &patch.user_need {
            memo.user_need.clone_from(value);
        }
        if let Some(value) = &patch.approach {
            memo.approach.clone_from(value);
        }
        if let Some(value) = &patch.outcome {
            memo.outcome.clone_from(value);
        }
        if let Some(value) = &patch.what_failed {
            memo.what_failed.clone_from(value);
        }
        if let Some(value) = &patch.what_worked {
            memo.what_worked.clone_from(value);
        }
        if let Some(tags) = &patch.tags {
            memo.tags.clone_from(tags);
        }
        let tags_json = serde_json::to_string(&memo.tags)
            .map_err(|error| MemoryError::Serialization(error.to_string()))?;
        let changed = transaction.execute(
            "UPDATE memos SET
                user_need = ?1,
                approach = ?2,
                outcome = ?3,
                what_failed = ?4,
                what_worked = ?5,
                tags = ?6
             WHERE id = ?7",
            params![
                memo.user_need,
                memo.approach,
                memo.outcome,
                memo.what_failed,
                memo.what_worked,
                tags_json,
                id,
            ],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        delete_fts_in_tx(&transaction, old_rowid, &old_memo)?;
        insert_fts_in_tx(&transaction, old_rowid, &memo)?;
        transaction.execute("DELETE FROM memory_embeddings WHERE memory_id = ?1", [id])?;
        transaction.commit()?;
        self.version.fetch_add(1, Ordering::Release);
        Ok(true)
    }

    /// Make later writes fail. Compaction tests use this to prove a memo-store
    /// error does not roll back a finished summary.
    pub fn refuse_writes(&self) -> Result<(), MemoryError> {
        let connection = self.conn.lock().unwrap();
        connection.execute_batch("PRAGMA query_only = ON;")?;
        Ok(())
    }

    /// Store (or replace) the embedding for a memo.
    pub fn upsert_embedding(
        &self,
        memo_id: &str,
        model: &str,
        vector: &[f32],
    ) -> Result<(), MemoryError> {
        let json = serde_json::to_string(vector)
            .map_err(|error| MemoryError::Serialization(error.to_string()))?;
        let now = crate::memo::now_millis();
        let connection = self.conn.lock().unwrap();
        connection.execute(
            "INSERT INTO memory_embeddings (memory_id, embedding_json, model, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(memory_id) DO UPDATE SET
               embedding_json = excluded.embedding_json,
               model = excluded.model,
               created_at = excluded.created_at",
            params![memo_id, json, model, now],
        )?;
        Ok(())
    }

    /// All stored embeddings for `model`, keyed by memo id.
    pub fn load_embeddings(&self, model: &str) -> Result<HashMap<String, Vec<f32>>, MemoryError> {
        let connection = self.conn.lock().unwrap();
        let mut statement = connection
            .prepare("SELECT memory_id, embedding_json FROM memory_embeddings WHERE model = ?1")?;
        let rows = statement.query_map([model], |row| {
            let id: String = row.get(0)?;
            let json: String = row.get(1)?;
            Ok((id, json))
        })?;
        let mut embeddings = HashMap::new();
        for row in rows {
            let (id, json) = row?;
            if let Ok(vector) = serde_json::from_str::<Vec<f32>>(&json) {
                embeddings.insert(id, vector);
            }
        }
        Ok(embeddings)
    }

    /// Memo ids with no embedding for `model` (backfill candidates).
    pub fn memos_missing_embeddings(&self, model: &str) -> Result<Vec<String>, MemoryError> {
        let connection = self.conn.lock().unwrap();
        let mut statement = connection.prepare(
            "SELECT m.id FROM memos m
             LEFT JOIN memory_embeddings e ON e.memory_id = m.id AND e.model = ?1
             WHERE e.memory_id IS NULL",
        )?;
        let rows = statement.query_map([model], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        Ok(ids)
    }

    /// Total memo count.
    pub fn count(&self) -> Result<u64, MemoryError> {
        let connection = self.conn.lock().unwrap();
        let count: i64 =
            connection.query_row("SELECT COUNT(*) FROM memos", [], |row| row.get(0))?;
        Ok(count as u64)
    }
}

fn row_to_memo(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryMemo> {
    let tags_json: String = row.get(11)?;
    let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
    let kind: String = row.get(12)?;
    Ok(MemoryMemo {
        id: row.get(0)?,
        source_session_id: row.get(1)?,
        source_session_title: row.get(2)?,
        user_need: row.get(3)?,
        approach: row.get(4)?,
        outcome: row.get(5)?,
        what_failed: row.get(6)?,
        what_worked: row.get(7)?,
        extraction_source: row.get(8)?,
        recorded_at: row.get(9)?,
        project_dir: row.get(10)?,
        tags,
        kind: MemoKind::parse(&kind),
    })
}

fn load_with_rowid_in_tx(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<(i64, MemoryMemo)>, MemoryError> {
    let mut statement = tx.prepare(
        "SELECT rowid, id, source_session_id, source_session_title, user_need, approach,
                outcome, what_failed, what_worked, extraction_source, recorded_at,
                project_dir, tags, kind
         FROM memos WHERE id = ?1",
    )?;
    let mut rows = statement.query_map([id], |row| {
        let rowid: i64 = row.get(0)?;
        let tags_json: String = row.get(12)?;
        let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
        let kind: String = row.get(13)?;
        Ok((
            rowid,
            MemoryMemo {
                id: row.get(1)?,
                source_session_id: row.get(2)?,
                source_session_title: row.get(3)?,
                user_need: row.get(4)?,
                approach: row.get(5)?,
                outcome: row.get(6)?,
                what_failed: row.get(7)?,
                what_worked: row.get(8)?,
                extraction_source: row.get(9)?,
                recorded_at: row.get(10)?,
                project_dir: row.get(11)?,
                tags,
                kind: MemoKind::parse(&kind),
            },
        ))
    })?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

pub(crate) fn find_by_id_in_tx(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<MemoryMemo>, MemoryError> {
    Ok(load_with_rowid_in_tx(tx, id)?.map(|(_, memo)| memo))
}

pub(crate) fn append_in_tx(tx: &Transaction<'_>, memo: &MemoryMemo) -> Result<(), MemoryError> {
    if let Some((old_rowid, old_memo)) = load_with_rowid_in_tx(tx, &memo.id)? {
        delete_fts_in_tx(tx, old_rowid, &old_memo)?;
    }
    let tags_json = serde_json::to_string(&memo.tags)
        .map_err(|error| MemoryError::Serialization(error.to_string()))?;
    tx.execute(
        "INSERT OR REPLACE INTO memos (
            id, source_session_id, source_session_title, user_need, approach,
            outcome, what_failed, what_worked, extraction_source, recorded_at,
            project_dir, tags, kind
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            memo.id,
            memo.source_session_id,
            memo.source_session_title,
            memo.user_need,
            memo.approach,
            memo.outcome,
            memo.what_failed,
            memo.what_worked,
            memo.extraction_source,
            memo.recorded_at,
            memo.project_dir,
            tags_json,
            memo.kind.as_str(),
        ],
    )?;
    let rowid: i64 = tx.query_row("SELECT rowid FROM memos WHERE id = ?1", [&memo.id], |row| {
        row.get(0)
    })?;
    insert_fts_in_tx(tx, rowid, memo)?;
    Ok(())
}

pub(crate) fn delete_in_tx(tx: &Transaction<'_>, id: &str) -> Result<bool, MemoryError> {
    let Some((old_rowid, old_memo)) = load_with_rowid_in_tx(tx, id)? else {
        return Ok(false);
    };
    delete_fts_in_tx(tx, old_rowid, &old_memo)?;
    let removed = tx.execute("DELETE FROM memos WHERE id = ?1", [id])?;
    Ok(removed > 0)
}

fn insert_fts_in_tx(
    tx: &Transaction<'_>,
    rowid: i64,
    memo: &MemoryMemo,
) -> Result<(), MemoryError> {
    tx.execute(
        "INSERT INTO memos_fts(rowid, user_need, approach, what_failed, what_worked, source_session_title)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            rowid,
            to_fts_text(&memo.user_need),
            to_fts_text(&memo.approach),
            to_fts_text(&memo.what_failed),
            to_fts_text(&memo.what_worked),
            to_fts_text(memo.source_session_title.as_deref().unwrap_or("")),
        ],
    )?;
    Ok(())
}

fn delete_fts_in_tx(
    tx: &Transaction<'_>,
    rowid: i64,
    memo: &MemoryMemo,
) -> Result<(), MemoryError> {
    let present: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM memos_fts_docsize WHERE id = ?1)",
            [rowid],
            |row| row.get::<_, i64>(0),
        )
        .map(|v| v != 0)?;
    if !present {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO memos_fts(memos_fts, rowid, user_need, approach, what_failed, what_worked, source_session_title)
         VALUES ('delete', ?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            rowid,
            to_fts_text(&memo.user_need),
            to_fts_text(&memo.approach),
            to_fts_text(&memo.what_failed),
            to_fts_text(&memo.what_worked),
            to_fts_text(memo.source_session_title.as_deref().unwrap_or("")),
        ],
    )?;
    Ok(())
}

fn is_cjk(ch: char) -> bool {
    matches!(ch, '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}')
}

/// Tokenize text identically to the TypeScript `toFtsText` so Rust and TS share
/// the same contentless `memos_fts` index seamlessly.
fn to_fts_text(text: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut ascii_run = String::new();
    for ch in text.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            ascii_run.push(ch);
        } else {
            if !ascii_run.is_empty() {
                tokens.push(std::mem::take(&mut ascii_run));
            }
            if is_cjk(ch) {
                tokens.push(ch.to_string());
            }
        }
    }
    if !ascii_run.is_empty() {
        tokens.push(ascii_run);
    }
    tokens.join(" ")
}

fn build_fts_query(search: &str) -> Option<String> {
    let tokenized = to_fts_text(search);
    let tokens: Vec<String> = tokenized
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" AND "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, MemoStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoStore::open(&dir.path().join("memos.sqlite")).unwrap();
        (dir, store)
    }

    #[test]
    fn round_trips_a_memo() {
        let (_dir, store) = store();
        let mut memo = MemoryMemo::new(
            "重构 Rust 工作区",
            "分批次移植",
            "完成",
            "session_1",
            "/proj",
            MemoKind::Task,
            vec!["rust".to_string(), "重构".to_string()],
        );
        memo.what_failed = "一次性大改".to_string();
        memo.what_worked = "按包分批".to_string();
        store.append(&memo).unwrap();

        let loaded = store.find_by_id(&memo.id).unwrap().unwrap();
        assert_eq!(loaded.user_need, "重构 Rust 工作区");
        assert_eq!(loaded.tags, vec!["rust", "重构"]);
        assert_eq!(loaded.kind, MemoKind::Task);
        assert_eq!(loaded.what_failed, "一次性大改");
        assert_eq!(store.count().unwrap(), 1);
    }

    #[test]
    fn append_is_idempotent_by_id_and_delete_works() {
        let (_dir, store) = store();
        let memo = MemoryMemo::new("a", "b", "c", "s", "/p", MemoKind::Task, vec![]);
        store.append(&memo).unwrap();
        store.append(&memo).unwrap();
        assert_eq!(store.count().unwrap(), 1);

        assert!(store.delete(&memo.id).unwrap());
        assert!(!store.delete(&memo.id).unwrap());
        assert_eq!(store.count().unwrap(), 0);
    }

    #[test]
    fn update_patches_only_provided_fields_and_drops_the_embedding() {
        let (_dir, store) = store();
        let mut memo = MemoryMemo::new(
            "Need",
            "Approach",
            "完成",
            "session_1",
            "/proj",
            MemoKind::Task,
            vec!["old".to_string()],
        );
        memo.what_failed = "none".to_string();
        memo.what_worked = "none".to_string();
        memo.extraction_source = "exit".to_string();
        memo.source_session_title = Some("Session".to_string());
        store.append(&memo).unwrap();
        store
            .upsert_embedding(&memo.id, "test-model", &[1.0, 0.0, 0.0])
            .unwrap();

        let updated = store
            .update(
                &memo.id,
                &MemoPatch {
                    outcome: Some("失败".to_string()),
                    tags: Some(vec!["react".to_string(), "auth".to_string()]),
                    ..MemoPatch::default()
                },
            )
            .unwrap();
        assert!(updated);

        let loaded = store.find_by_id(&memo.id).unwrap().unwrap();
        assert_eq!(loaded.outcome, "失败");
        assert_eq!(loaded.user_need, "Need");
        assert_eq!(loaded.approach, "Approach");
        assert_eq!(loaded.what_failed, "none");
        assert_eq!(loaded.what_worked, "none");
        assert_eq!(loaded.tags, vec!["react", "auth"]);
        assert_eq!(loaded.extraction_source, "exit");
        assert_eq!(loaded.source_session_id, "session_1");
        assert_eq!(loaded.source_session_title.as_deref(), Some("Session"));
        assert_eq!(loaded.kind, MemoKind::Task);
        assert_eq!(loaded.recorded_at, memo.recorded_at);
        assert!(
            !store
                .load_embeddings("test-model")
                .unwrap()
                .contains_key(&memo.id),
            "a patched memo must not keep the embedding of the old text"
        );

        assert!(!store.update("missing", &MemoPatch::default()).unwrap());
    }

    #[test]
    fn refuse_writes_makes_append_fail() {
        let (_dir, store) = store();
        store.refuse_writes().unwrap();
        let memo = MemoryMemo::new("a", "b", "c", "s", "/p", MemoKind::Task, vec![]);
        assert!(store.append(&memo).is_err());
    }

    #[test]
    fn all_returns_newest_first() {
        let (_dir, store) = store();
        for (index, offset) in [1000i64, 3000, 2000].iter().enumerate() {
            let mut memo = MemoryMemo::new(
                format!("need {index}"),
                "a",
                "c",
                "s",
                "/p",
                MemoKind::Task,
                vec![],
            );
            memo.recorded_at = *offset;
            store.append(&memo).unwrap();
        }
        let all = store.all().unwrap();
        assert_eq!(all[0].user_need, "need 1");
        assert_eq!(all[2].user_need, "need 0");
    }

    #[test]
    fn schema_matches_the_ts_layout_for_interop() {
        // A row inserted with the exact TS column set must be readable.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memos.sqlite");
        let store = MemoStore::open(&path).unwrap();
        let connection = store.conn.lock().unwrap();
        connection
            .execute(
                "INSERT INTO memos (id, source_session_id, user_need, approach, outcome,
                    what_failed, what_worked, extraction_source, recorded_at, project_dir, tags, kind)
                 VALUES ('legacy-1', 'session_x', '旧记录', 'a', '完成', 'none', 'none', 'exit', 123, '', '[]', 'task')",
                [],
            )
            .unwrap();
        drop(connection);
        let loaded = store.find_by_id("legacy-1").unwrap().unwrap();
        assert_eq!(loaded.user_need, "旧记录");
        assert_eq!(loaded.source_session_title, None);
        assert!(loaded.tags.is_empty());
    }

    #[test]
    fn embeddings_round_trip_and_filter_by_model() {
        let (_dir, store) = store();
        let memo = MemoryMemo::new("a", "b", "c", "s", "/p", MemoKind::Task, vec![]);
        store.append(&memo).unwrap();
        store
            .upsert_embedding(&memo.id, "model-a", &[1.0, 2.0])
            .unwrap();

        let loaded = store.load_embeddings("model-a").unwrap();
        assert_eq!(loaded.get(&memo.id).unwrap(), &vec![1.0, 2.0]);
        assert!(
            store.load_embeddings("model-b").unwrap().is_empty(),
            "vectors from other models are never returned"
        );

        // One row per memo (TS schema): re-embedding replaces the vector.
        store.upsert_embedding(&memo.id, "model-b", &[3.0]).unwrap();
        assert!(store.load_embeddings("model-a").unwrap().is_empty());
        let other = store.load_embeddings("model-b").unwrap();
        assert_eq!(other.get(&memo.id).unwrap(), &vec![3.0]);
    }

    #[test]
    fn deleting_a_memo_cascades_to_its_embeddings() {
        let (_dir, store) = store();
        let memo = MemoryMemo::new("a", "b", "c", "s", "/p", MemoKind::Task, vec![]);
        store.append(&memo).unwrap();
        store.upsert_embedding(&memo.id, "m", &[1.0]).unwrap();
        store.delete(&memo.id).unwrap();
        assert!(
            store.load_embeddings("m").unwrap().is_empty(),
            "cascade delete must remove the embedding"
        );
    }

    #[test]
    fn missing_embedding_ids_are_reported_for_backfill() {
        let (_dir, store) = store();
        let with = MemoryMemo::new("a", "b", "c", "s", "/p", MemoKind::Task, vec![]);
        let without = MemoryMemo::new("d", "e", "f", "s", "/p", MemoKind::Task, vec![]);
        store.append(&with).unwrap();
        store.append(&without).unwrap();
        store.upsert_embedding(&with.id, "m", &[1.0]).unwrap();
        let missing = store.memos_missing_embeddings("m").unwrap();
        assert_eq!(missing, vec![without.id.clone()]);
    }

    #[test]
    fn migrates_databases_missing_newer_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.sqlite");
        {
            // A database created before `project_dir` / `tags` / `kind`
            // existed (mirrors the older TS schema this must interoperate
            // with).
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE memos (
                        id TEXT PRIMARY KEY,
                        source_session_id TEXT NOT NULL,
                        source_session_title TEXT,
                        user_need TEXT NOT NULL,
                        approach TEXT NOT NULL,
                        outcome TEXT NOT NULL,
                        what_failed TEXT NOT NULL DEFAULT 'none',
                        what_worked TEXT NOT NULL DEFAULT 'none',
                        extraction_source TEXT NOT NULL,
                        recorded_at INTEGER NOT NULL
                    );",
                )
                .unwrap();
        }
        let store = MemoStore::open(&path).unwrap();
        let memo = MemoryMemo::new("a", "b", "c", "s", "/p", MemoKind::Task, vec![]);
        store.append(&memo).unwrap();
        let loaded = store.all().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].kind, MemoKind::Task);
        assert_eq!(loaded[0].project_dir, "/p");
    }

    #[test]
    fn fts_search_matches_english_and_cjk_and_tracks_updates_and_deletes() {
        let (_dir, store) = store();
        let v0 = store.version();
        let memo_en = MemoryMemo::new(
            "Configure Rust cargo workspace",
            "Use resolver 2",
            "完成",
            "s1",
            "/proj",
            MemoKind::Task,
            vec![],
        );
        let memo_zh = MemoryMemo::new(
            "排查桌面端窗口缩放闪屏问题",
            "持久化窗口边界",
            "完成",
            "s2",
            "/proj",
            MemoKind::Task,
            vec![],
        );
        store.append(&memo_en).unwrap();
        let v1 = store.version();
        assert!(v1 > v0);
        store.append(&memo_zh).unwrap();
        let v2 = store.version();
        assert!(v2 > v1);

        let en_hits = store.search_fts("cargo workspace", 10).unwrap();
        assert_eq!(en_hits.len(), 1);
        assert_eq!(en_hits[0].id, memo_en.id);

        let zh_hits = store.search_fts("窗口缩放", 10).unwrap();
        assert_eq!(zh_hits.len(), 1);
        assert_eq!(zh_hits[0].id, memo_zh.id);

        store
            .update(
                &memo_en.id,
                &MemoPatch {
                    user_need: Some("Optimize SQLite FTS5 indexing".to_string()),
                    ..MemoPatch::default()
                },
            )
            .unwrap();
        assert!(store.version() > v2);
        assert!(store.search_fts("cargo workspace", 10).unwrap().is_empty());
        assert_eq!(store.search_fts("fts5 indexing", 10).unwrap().len(), 1);

        let v3 = store.version();
        assert!(store.delete(&memo_zh.id).unwrap());
        assert!(store.version() > v3);
        assert!(store.search_fts("窗口缩放", 10).unwrap().is_empty());
    }

    #[test]
    fn list_by_kind_returns_only_matching_kind_newest_first() {
        let (_dir, store) = store();
        let mut pref1 = MemoryMemo::new("p1", "a", "ok", "s1", "/p", MemoKind::Preference, vec![]);
        pref1.recorded_at = 100;
        let mut pref2 = MemoryMemo::new("p2", "a", "ok", "s1", "/p", MemoKind::Preference, vec![]);
        pref2.recorded_at = 300;
        let mut pending =
            MemoryMemo::new("todo", "a", "open", "s1", "/p", MemoKind::Pending, vec![]);
        pending.recorded_at = 200;
        store.append(&pref1).unwrap();
        store.append(&pref2).unwrap();
        store.append(&pending).unwrap();

        let prefs = store.list_by_kind(MemoKind::Preference).unwrap();
        assert_eq!(prefs.len(), 2);
        assert_eq!(prefs[0].user_need, "p2");
        assert_eq!(prefs[1].user_need, "p1");

        let pendings = store.list_by_kind(MemoKind::Pending).unwrap();
        assert_eq!(pendings.len(), 1);
        assert_eq!(pendings[0].user_need, "todo");
    }
}
