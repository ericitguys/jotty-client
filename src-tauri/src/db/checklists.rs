use crate::db::items;
use crate::error::AppResult;
use crate::jotty::models::ServerChecklist;
use chrono::Utc;
use rusqlite::Connection;

#[derive(Debug, Clone, PartialEq)]
pub struct ChecklistRow {
    pub id: String,
    pub title: String,
    pub category: String,
    pub list_type: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub deleted_at: Option<String>,
    pub dirty: bool,
}

#[derive(Debug, Clone)]
pub struct NewChecklist {
    pub title: String,
    pub category: String,
}

const COLS: &str = "id, title, category, list_type, created_at, updated_at, deleted_at, dirty";

fn row(r: &rusqlite::Row) -> rusqlite::Result<ChecklistRow> {
    Ok(ChecklistRow {
        id: r.get(0)?,
        title: r.get(1)?,
        category: r.get(2)?,
        list_type: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
        deleted_at: r.get(6)?,
        dirty: r.get::<_, i64>(7)? != 0,
    })
}

pub fn get_checklist(conn: &Connection, id: &str) -> AppResult<Option<ChecklistRow>> {
    let sql = format!("SELECT {COLS} FROM checklists WHERE id=?1");
    use rusqlite::OptionalExtension;
    Ok(conn.query_row(&sql, [id], |r| row(r)).optional()?)
}

pub fn list_checklists(conn: &Connection, include_deleted: bool) -> AppResult<Vec<ChecklistRow>> {
    let wc = if include_deleted { "" } else { " WHERE deleted_at IS NULL" };
    let sql = format!("SELECT {COLS} FROM checklists{wc} ORDER BY title");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| row(r))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn upsert_list_from_server(conn: &Connection, c: &ServerChecklist) -> AppResult<bool> {
    use rusqlite::OptionalExtension;
    let existing = conn
        .query_row("SELECT dirty, updated_at FROM checklists WHERE id=?1", [&c.id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })
        .optional()?;
    if let Some((dirty, local_updated)) = existing {
        if dirty == 1 {
            return Ok(false);
        }
        // Envelope truth-win (mirror of notes, kimi round 2026-12-11): a CLEAN
        // row's title/category must match the server's — a stamp-only gate kept
        // diverged metadata and pushed it back. Same content, same stamp, or a
        // restored list with a stale stamp otherwise pinned the stale envelope.
        let (local_title, local_category): (String, String) = conn.query_row(
            "SELECT title, category FROM checklists WHERE id=?1",
            [&c.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if local_title == c.title && local_category == c.category
            && crate::db::notes::local_stamp_not_older(local_updated.as_deref(), &c.updated_at)
        {
            return Ok(false);
        }
        conn.execute(
            "UPDATE checklists SET title=?2, category=?3, list_type=?4, created_at=?5, updated_at=?6, dirty=0, deleted_at=NULL WHERE id=?1",
            // audit 2.2: default to upstream's plain-list type, not undocumented "regular"
            rusqlite::params![c.id, c.title, c.category, c.list_type.clone().unwrap_or_else(|| "simple".into()), c.created_at, c.updated_at],
        )?;
    } else {
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES (?1,?2,?3,?4,?5,?6,0)",
            // audit 2.2: default to upstream's plain-list type, not undocumented "regular"
            rusqlite::params![c.id, c.title, c.category, c.list_type.clone().unwrap_or_else(|| "simple".into()), c.created_at, c.updated_at],
        )?;
    }
    items::reconcile(conn, &c.id, &items::flatten(&c.items))?;
    Ok(true)
}

pub fn insert_local_list(conn: &Connection, n: &NewChecklist) -> AppResult<ChecklistRow> {
    let id = uuid::Uuid::new_v4().to_string();
    let ts = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES (?1,?2,?3,'simple',?4,?4,1)",
        rusqlite::params![id, n.title, n.category, ts],
    )?;
    Ok(get_checklist(conn, &id)?.unwrap())
}

pub fn update_local_list(conn: &Connection, id: &str, title: Option<&str>, category: Option<&str>) -> AppResult<ChecklistRow> {
    let existing = get_checklist(conn, id)?.ok_or_else(|| crate::error::AppError::Other("list not found".into()))?;
    // stage-2 L1: stamp the EDIT's wall clock (mirrors notes::update_local) —
    // the envelope guard compares the server's stamp against this edit clock.
    conn.execute(
        "UPDATE checklists SET title=?2, category=?3, dirty=1, updated_at=?4 WHERE id=?1",
        rusqlite::params![id, title.unwrap_or(&existing.title), category.unwrap_or(&existing.category), Utc::now().to_rfc3339()],
    )?;
    Ok(get_checklist(conn, id)?.unwrap())
}

pub fn soft_delete_list_local(conn: &Connection, id: &str) -> AppResult<()> {
    conn.execute(
        "UPDATE checklists SET deleted_at=?2, dirty=1 WHERE id=?1",
        rusqlite::params![id, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

pub fn tombstone(conn: &Connection, id: &str) -> AppResult<()> {
    conn.execute("UPDATE checklists SET deleted_at=?2 WHERE id=?1", rusqlite::params![id, chrono::Utc::now().to_rfc3339()])?;
    // 2026-12-12 audit (leaf-P MEDIUM, orphan class): the FK's ON DELETE CASCADE
    // only fires on a real DELETE — a soft-deleted parent left every item row
    // pointing at it, and a later restore re-imported items against a
    // half-dead parent. Match the FK intent: tombstone purges the list's items
    // (a restore re-imports them verbatim through upsert_list_from_server's
    // reconcile).
    conn.execute("DELETE FROM checklist_items WHERE checklist_id=?1", [id])?;
    // audit 2.1: purge the lists_fts row so tombstoned checklists stay
    // unsearchable. Purge-only — a delete+re-INSERT refresh would re-index the
    // still-present checklists row and keep it searchable.
    conn.execute("DELETE FROM lists_fts WHERE id=?1", [id])?;
    Ok(())
}

pub fn clear_local_edit(conn: &Connection, id: &str) -> AppResult<()> {
    // keep-server conflict resolution (mirror of notes::clear_local_edit):
    // drop the local edit's ownership flags so the next pull can apply the
    // server's envelope truth.
    conn.execute("UPDATE checklists SET dirty=0, updated_at=NULL WHERE id=?1", [id])?;
    Ok(())
}

/// Adopt a server checklist (the checklist-envelope yield, stage-2 L1): the
/// server's title/category/list_type/stamps take over locally, dirty cleared,
/// FTS refreshed — the envelope mirror of notes::adopt_server.
pub fn adopt_server(conn: &Connection, c: &crate::jotty::models::ServerChecklist) -> AppResult<()> {
    conn.execute(
        "UPDATE checklists SET title=?2, category=?3, list_type=?4, updated_at=?5, dirty=0, deleted_at=NULL WHERE id=?1",
        rusqlite::params![c.id, c.title, c.category, c.list_type.clone().unwrap_or_else(|| "simple".into()), c.updated_at],
    )?;
    items::reconcile(conn, &c.id, &items::flatten(&c.items))
}

pub fn mark_list_synced(conn: &Connection, id: &str, server_updated_at: &str) -> AppResult<()> {
    conn.execute(
        "UPDATE checklists SET dirty=0, updated_at=?2 WHERE id=?1",
        rusqlite::params![id, server_updated_at],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{migrations, open};
    use crate::jotty::models::ServerItem;
    use std::path::Path;

    fn db() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("t.db")).unwrap();
        std::mem::forget(dir);
        migrations::run(&conn).unwrap();
        conn
    }

    fn server_checklist(id: &str, title: &str, updated: &str, items: Vec<ServerItem>) -> ServerChecklist {
        ServerChecklist {
            id: id.into(),
            title: title.into(),
            category: "Work".into(),
            list_type: Some("regular".into()),
            items,
            statuses: None,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: updated.into(),
        }
    }

    #[test]
    fn checklist_tombstone_purges_fts_row() {
        let conn = db();
        let fts_hits = |conn: &Connection| -> Vec<String> {
            conn.prepare("SELECT id FROM lists_fts WHERE lists_fts MATCH 'vanadium'").unwrap()
                .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
        };
        // seed via server upsert (parent checklist row + items::reconcile builds the lists_fts row)
        let seeded = upsert_list_from_server(
            &conn,
            &server_checklist("srv-l1", "Heron Board", "2026-01-01T00:00:00.000Z", vec![ServerItem::simple("vanadium widget")]),
        )
        .unwrap();
        assert!(seeded, "seed: server checklist must apply on an empty db");
        assert_eq!(fts_hits(&conn), vec!["srv-l1".to_string()], "pre: list must be searchable before tombstone");
        tombstone(&conn, "srv-l1").unwrap();
        assert!(get_checklist(&conn, "srv-l1").unwrap().unwrap().deleted_at.is_some());
        assert!(
            fts_hits(&conn).is_empty(),
            "tombstoned checklist must not remain searchable (audit 2.1: lists_fts row must be purged)"
        );
        // 2026-12-12 audit (leaf-P MEDIUM, orphan class): the soft delete must
        // match the FK's CASCADE intent — the list's ITEM rows go with it (a
        // later restore re-imports them verbatim through the reconcile).
        let orphans: i64 = conn
            .query_row("SELECT COUNT(*) FROM checklist_items WHERE checklist_id='srv-l1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(orphans, 0, "tombstoning a checklist must purge its item rows");
    }

    #[test]
    fn server_restore_resurrects_a_tombstoned_list() {
        // leaf-P MEDIUM (resurrection): a live server row must clear the local
        // tombstone, or a restored list stays hidden forever.
        let conn = db();
        let seeded = upsert_list_from_server(
            &conn,
            &server_checklist("srv-r1", "Vega Ledger", "2026-01-01T00:00:00.000Z", vec![ServerItem::simple("x")]),
        )
        .unwrap();
        assert!(seeded);
        tombstone(&conn, "srv-r1").unwrap();
        let restored = server_checklist("srv-r1", "Vega Ledger", "2026-03-01T00:00:00.000Z", vec![ServerItem::simple("x")]);
        assert!(upsert_list_from_server(&conn, &restored).unwrap());
        let after = get_checklist(&conn, "srv-r1").unwrap().unwrap();
        assert!(after.deleted_at.is_none(), "a live server row must clear the tombstone");
        assert_eq!(crate::db::items::list_for_checklist(&conn, "srv-r1").unwrap().len(), 1);
    }

    #[test]
    fn upserts_missing_list_type_as_simple() {
        let conn = db();
        let c = ServerChecklist {
            id: "srv-simple".into(),
            title: "Plain List".into(),
            category: "Work".into(),
            list_type: None,
            items: vec![ServerItem::simple("alpha")],
            statuses: None,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: "2026-01-01T00:00:00.000Z".into(),
        };
        assert!(upsert_list_from_server(&conn, &c).unwrap());
        assert_eq!(get_checklist(&conn, "srv-simple").unwrap().unwrap().list_type, "simple");

        // UPDATE arm: later server update still without list_type defaults to simple
        let c2 = ServerChecklist {
            id: "srv-simple".into(),
            title: "Plain List Updated".into(),
            category: "Work".into(),
            list_type: None,
            items: vec![ServerItem::simple("alpha"), ServerItem::simple("beta")],
            statuses: None,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: "2026-02-01T00:00:00.000Z".into(),
        };
        assert!(upsert_list_from_server(&conn, &c2).unwrap());
        assert_eq!(get_checklist(&conn, "srv-simple").unwrap().unwrap().list_type, "simple");
    }

    #[test]
    fn upsert_imports_items_and_respects_dirty() {
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "mine".into(), category: "Home".into() }).unwrap();
        let c = server_checklist(&local.id, "theirs", "2099-01-01T00:00:00.000Z", vec![ServerItem::simple("a")]);
        assert!(!upsert_list_from_server(&conn, &c).unwrap(), "dirty list must not be clobbered");
        mark_list_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        let c2 = server_checklist(&local.id, "theirs", "2027-01-01T00:00:00.000Z", vec![ServerItem::simple("a"), ServerItem::simple("b")]);
        assert!(upsert_list_from_server(&conn, &c2).unwrap());
        assert_eq!(items::list_for_checklist(&conn, &local.id).unwrap().len(), 2);
        // lists_fts searchable
        let hits: Vec<String> = conn.prepare("SELECT id FROM lists_fts WHERE lists_fts MATCH 'a b'").unwrap()
            .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(hits, vec![local.id]);
    }
}