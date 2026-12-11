pub mod board;
pub mod categories;
pub mod checklists;
pub mod items;
pub mod migrations;
pub mod notes;
pub mod outbox;
pub mod recurrence;
pub mod reminders;
pub mod sync_journal;
pub mod voice;

use std::path::Path;
use crate::error::AppResult;

pub fn open(path: &Path) -> AppResult<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

/// T3 shared test connection (controller pre-ruling 2026-10-05): tempdir +
/// open + migrations, mirroring the per-file `db()` helper bodies exactly.
/// The pull/push/commands recurrence-seat fences use this one helper; the
/// per-file `db()` helpers stay untouched.
#[cfg(test)]
pub(crate) fn test_conn() -> rusqlite::Connection {
    let dir = tempfile::tempdir().unwrap();
    let conn = open(&dir.path().join("t.db")).unwrap();
    std::mem::forget(dir);
    migrations::run(&conn).unwrap();
    conn
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn tmp_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("test.db")).unwrap();
        migrations::run(&conn).unwrap();
        (dir, conn)
    }

    #[test]
    fn migrations_create_all_tables() {
        let (_d, conn) = tmp_db();
        let names: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for expected in [
            "notes",
            "checklists",
            "checklist_items",
            "outbox",
            "sync_state",
            "notes_fts",
            "lists_fts",
            "voice_recordings",
            "board_statuses",
            "sync_journal",
            "sync_divergence",
        ] {
            assert!(names.iter().any(|n| n == expected), "missing {expected}");
        }
    }

    #[test]
    fn migration_v2_adds_voice_staging_and_note_audio_columns() {
        let (_d, conn) = tmp_db();
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(notes)").unwrap()
            .query_map([], |r| r.get::<_, String>(1)).unwrap()
            .map(Result::unwrap).collect();
        assert!(cols.iter().any(|c| c == "audio_path"), "notes.audio_path missing");
        assert!(cols.iter().any(|c| c == "audio_duration_secs"), "notes.audio_duration_secs missing");
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        // >= 2: later migrations (v3+) bump the version further; the exact pin
        // lives in the latest migration's test (migration_v3...).
        assert!(v >= 2);
    }

    #[test]
    fn migration_v3_adds_item_kanban_columns_and_board_statuses() {
        let (_d, conn) = tmp_db();
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(checklist_items)").unwrap()
            .query_map([], |r| r.get::<_, String>(1)).unwrap()
            .map(Result::unwrap).collect();
        for c in ["status", "priority", "target_date"] {
            assert!(cols.iter().any(|x| x == c), "missing checklist_items.{c}");
        }
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        // >= 3: later migrations (v4+) bump the version further; the exact pin
        // lives in the latest migration's test (migration_v4...).
        assert!(version >= 3);
        let bcols: Vec<String> = conn
            .prepare("PRAGMA table_info(board_statuses)").unwrap()
            .query_map([], |r| r.get::<_, String>(1)).unwrap()
            .map(Result::unwrap).collect();
        for c in ["checklist_id", "status_id", "label", "color", "sort_order", "auto_complete"] {
            assert!(bcols.iter().any(|x| x == c), "missing board_statuses.{c}");
        }
    }

    #[test]
    fn migration_v4_adds_appointment_columns() {
        let (_d, conn) = tmp_db();
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(checklist_items)").unwrap()
            .query_map([], |r| r.get::<_, String>(1)).unwrap()
            .map(Result::unwrap).collect();
        for c in ["start_date", "server_item_id", "reminder_datetime", "reminder_notified"] {
            assert!(cols.iter().any(|x| x == c), "missing checklist_items.{c}");
        }
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        // >= 4: later migrations (v5+) bump the version further; the exact pin
        // lives in the latest migration's test (migration_v5_recurrence_column_roundtrips).
        assert!(version >= 4);
    }

    #[test]
    fn migrations_are_idempotent() {
        let (_d, conn) = tmp_db();
        migrations::run(&conn).unwrap();
        migrations::run(&conn).unwrap();
    }

    #[test]
    fn fts5_is_available() {
        let (_d, conn) = tmp_db();
        conn.execute("INSERT INTO notes_fts(id, title, content) VALUES ('n1', 'hello world', 'body text')", [])
            .unwrap();
        let hits: Vec<String> = conn
            .prepare("SELECT id FROM notes_fts WHERE notes_fts MATCH 'hello'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(hits, vec!["n1"]);
    }
}