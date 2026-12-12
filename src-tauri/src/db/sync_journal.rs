use crate::error::AppResult;
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension};

#[derive(Debug, Clone, PartialEq)]
pub struct DivergenceRow {
    pub id: i64,
    pub created_at: String,
    pub entity: String,
    pub entity_id: String,
    pub state: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JournalRow {
    pub id: i64,
    pub created_at: String,
    pub kind: String,
    pub entity: String,
    pub entity_id: String,
    pub detail: Option<String>,
}

fn now() -> String {
    Utc::now().to_rfc3339()
}

/// Append one sync-journal event. Never blocks the caller on failure:
/// failures are logged with a JOURNAL- prefix.
pub fn journal(
    conn: &Connection,
    kind: &str,
    entity: &str,
    entity_id: &str,
    detail: Option<&str>,
) -> AppResult<()> {
    match conn.execute(
        "INSERT INTO sync_journal (created_at, kind, entity, entity_id, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![now(), kind, entity, entity_id, detail],
    ) {
        Ok(_) => Ok(()),
        Err(e) => {
            eprintln!("JOURNAL-fail: kind={kind} entity={entity} id={entity_id}: {e}");
            Err(e.into())
        }
    }
}

/// Open a divergence row for an entity. Idempotent per (entity, entity_id,
/// state=open): a second call for the same entity updates the detail and
/// timestamp of the existing open row rather than creating a duplicate.
pub fn divergence_open(
    conn: &Connection,
    entity: &str,
    entity_id: &str,
    detail: &str,
) -> AppResult<()> {
    let updated = conn.execute(
        "UPDATE sync_divergence SET detail=?3, created_at=?4 WHERE entity=?1 AND entity_id=?2 AND state='open'",
        rusqlite::params![entity, entity_id, detail, now()],
    )?;
    if updated == 0 {
        conn.execute(
            "INSERT INTO sync_divergence (created_at, entity, entity_id, state, detail) VALUES (?1, ?2, ?3, 'open', ?4)",
            rusqlite::params![now(), entity, entity_id, detail],
        )?;
    }
    Ok(())
}

/// List currently-open divergences, newest first.
pub fn list_divergences(conn: &Connection) -> AppResult<Vec<DivergenceRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, created_at, entity, entity_id, state, detail FROM sync_divergence WHERE state='open' ORDER BY created_at DESC"
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(DivergenceRow {
                id: r.get(0)?,
                created_at: r.get(1)?,
                entity: r.get(2)?,
                entity_id: r.get(3)?,
                state: r.get(4)?,
                detail: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Count currently-open divergences. Optional entity filters narrow to a
/// specific row or class of rows.
pub fn divergence_open_count(
    conn: &Connection,
    entity: Option<&str>,
    entity_id: Option<&str>,
) -> AppResult<i64> {
    let count: i64 = match (entity, entity_id) {
        (Some(e), Some(id)) => conn.query_row(
            "SELECT COUNT(*) FROM sync_divergence WHERE state='open' AND entity=?1 AND entity_id=?2",
            [e, id],
            |r| r.get(0),
        )?,
        (Some(e), None) => conn.query_row(
            "SELECT COUNT(*) FROM sync_divergence WHERE state='open' AND entity=?1",
            [e],
            |r| r.get(0),
        )?,
        _ => conn.query_row(
            "SELECT COUNT(*) FROM sync_divergence WHERE state='open'",
            [],
            |r| r.get(0),
        )?,
    };
    Ok(count)
}

/// Load a divergence row by id (state UNCHANGED — the resolve paths close it
/// themselves after their repair succeeds; fix B3).
pub fn get_divergence(conn: &Connection, id: i64) -> AppResult<Option<DivergenceRow>> {
    let row: Option<DivergenceRow> = conn
        .query_row(
            "SELECT id, created_at, entity, entity_id, state, detail FROM sync_divergence WHERE id=?1",
            [id],
            |r| {
                Ok(DivergenceRow {
                    id: r.get(0)?,
                    created_at: r.get(1)?,
                    entity: r.get(2)?,
                    entity_id: r.get(3)?,
                    state: r.get(4)?,
                    detail: r.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Resolve a divergence by id. Returns the resolved row (including its
/// entity/entity_id) so the caller can apply the chosen repair.
pub fn resolve_divergence(conn: &Connection, id: i64, keep_server: bool) -> AppResult<Option<DivergenceRow>> {
    let state = if keep_server { "resolved-keep-server" } else { "resolved-keep-mine" };
    let row: Option<DivergenceRow> = conn
        .query_row(
            "SELECT id, created_at, entity, entity_id, state, detail FROM sync_divergence WHERE id=?1",
            [id],
            |r| {
                Ok(DivergenceRow {
                    id: r.get(0)?,
                    created_at: r.get(1)?,
                    entity: r.get(2)?,
                    entity_id: r.get(3)?,
                    state: r.get(4)?,
                    detail: r.get(5)?,
                })
            },
        )
        .optional()?;
    if row.is_some() {
        conn.execute(
            "UPDATE sync_divergence SET state=?2 WHERE id=?1",
            rusqlite::params![id, state],
        )?;
    }
    Ok(row)
}

/// Delete sync_journal rows older than 30 days. Divergences are NEVER
/// auto-deleted.
pub fn retention_sweep(conn: &Connection) -> AppResult<usize> {
    let n = conn.execute(
        "DELETE FROM sync_journal WHERE created_at < date('now', '-30 days')",
        [],
    )?;
    Ok(n)
}

/// Recent journal entries, newest first.
pub fn recent_journal(conn: &Connection, limit: usize) -> AppResult<Vec<JournalRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, created_at, kind, entity, entity_id, detail FROM sync_journal ORDER BY created_at DESC LIMIT ?1"
    )?;
    let rows = stmt
        .query_map([limit as i64], |r| {
            Ok(JournalRow {
                id: r.get(0)?,
                created_at: r.get(1)?,
                kind: r.get(2)?,
                entity: r.get(3)?,
                entity_id: r.get(4)?,
                detail: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Resolve every open divergence for a given entity, returning the number
/// closed. Used by the conflict-repair path when the user picks a side.
pub fn resolve_divergences_for_entity(
    conn: &Connection,
    entity: &str,
    entity_id: &str,
    keep_server: bool,
) -> AppResult<usize> {
    let state = if keep_server { "resolved-keep-server" } else { "resolved-keep-mine" };
    let n = conn.execute(
        "UPDATE sync_divergence SET state=?3 WHERE entity=?1 AND entity_id=?2 AND state='open'",
        rusqlite::params![entity, entity_id, state],
    )?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{migrations, open};

    fn db() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("t.db")).unwrap();
        std::mem::forget(dir);
        migrations::run(&conn).unwrap();
        conn
    }

    #[test]
    fn journal_appends_rows() {
        let conn = db();
        journal(&conn, "adopted", "note", "n1", Some("server moved; adopted server bytes")).unwrap();
        let rows = recent_journal(&conn, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "adopted");
        assert_eq!(rows[0].entity, "note");
        assert_eq!(rows[0].entity_id, "n1");
        assert_eq!(rows[0].detail.as_deref(), Some("server moved; adopted server bytes"));
    }

    #[test]
    fn divergence_open_is_idempotent() {
        let conn = db();
        divergence_open(&conn, "note", "n1", "first sight").unwrap();
        divergence_open(&conn, "note", "n1", "updated detail").unwrap();
        divergence_open(&conn, "checklist", "l1", "other entity").unwrap();
        let rows = list_divergences(&conn).unwrap();
        assert_eq!(rows.len(), 2);
        let n1 = rows.iter().find(|r| r.entity == "note" && r.entity_id == "n1").unwrap();
        assert_eq!(n1.detail.as_deref(), Some("updated detail"));
    }

    #[test]
    fn resolve_keep_server_closes_and_row_goes_clean() {
        let conn = db();
        divergence_open(&conn, "note", "n1", "server moved").unwrap();
        let open = list_divergences(&conn).unwrap();
        assert_eq!(open.len(), 1);
        let row = resolve_divergence(&conn, open[0].id, true).unwrap().unwrap();
        assert_eq!(row.entity, "note");
        assert_eq!(row.entity_id, "n1");
        let open_after = list_divergences(&conn).unwrap();
        assert!(open_after.is_empty());
        let closed: String = conn
            .query_row("SELECT state FROM sync_divergence WHERE id=?1", [row.id], |r| r.get(0))
            .unwrap();
        assert_eq!(closed, "resolved-keep-server");
    }

    #[test]
    fn retention_sweep_deletes_only_journal_older_than_30_days() {
        let conn = db();
        conn.execute(
            "INSERT INTO sync_journal (created_at, kind, entity, entity_id, detail) VALUES ('2026-01-01T00:00:00Z','adopted','note','old','old event')",
            [],
        ).unwrap();
        journal(&conn, "adopted", "note", "new", Some("new event")).unwrap();
        divergence_open(&conn, "note", "n1", "keep me").unwrap();
        let deleted = retention_sweep(&conn).unwrap();
        assert_eq!(deleted, 1);
        let rows = recent_journal(&conn, 10).unwrap();
        assert!(rows.iter().all(|r| r.entity_id != "old"));
        let divs = list_divergences(&conn).unwrap();
        assert_eq!(divs.len(), 1, "divergences must never be auto-deleted");
    }
}
