//! Wave 5 contract test: opening a pre-Wave-4 SQLite database whose `memos`
//! rows were not indexed into `memos_fts` must automatically backfill FTS5 and
//! allow searching & deleting without `SQLITE_CORRUPT_VTAB`.

use lmcode_memory::MemoStore;
use rusqlite::Connection;

#[test]
fn open_backfills_missing_fts_rows_and_deletes_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("memos.sqlite");

    // Seed a legacy database with `memos` only (no `memos_fts` table yet).
    {
        let conn = Connection::open(&db_path).expect("open raw sqlite");
        conn.execute_batch(
            "CREATE TABLE memos (
                id TEXT PRIMARY KEY,
                recorded_at INTEGER NOT NULL,
                user_need TEXT NOT NULL,
                approach TEXT NOT NULL,
                outcome TEXT NOT NULL,
                what_failed TEXT NOT NULL,
                what_worked TEXT NOT NULL,
                extraction_source TEXT NOT NULL,
                tags TEXT NOT NULL,
                source_session_id TEXT NOT NULL,
                project_dir TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'task',
                source_session_title TEXT
            );
            INSERT INTO memos (
                id, recorded_at, user_need, approach, outcome, what_failed, what_worked,
                extraction_source, tags, source_session_id, project_dir, kind
            ) VALUES (
                'legacy-memo-1', 1700000000000, 'fix legacy fts5 backfill',
                'repair on schema init', 'done', 'none', 'integrity-check',
                'user_explicit', '[\"sqlite\",\"fts5\"]', 'sess-1', '/repo', 'task'
            );",
        )
        .expect("seed legacy schema");
    }

    let store = MemoStore::open(&db_path).expect("open MemoStore");
    let hits = store
        .search_fts("backfill", 10)
        .expect("fts search after backfill");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "legacy-memo-1");

    // Deleting the backfilled legacy memo must not trigger SQLITE_CORRUPT_VTAB.
    assert!(store.delete("legacy-memo-1").expect("delete legacy memo"));
    assert_eq!(store.count().expect("count after delete"), 0);
}
