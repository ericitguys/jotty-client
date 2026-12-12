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
    pub server_shadow: Option<String>,
    pub dirty_epoch: i64,
}

#[derive(Debug, Clone)]
pub struct NewChecklist {
    pub title: String,
    pub category: String,
}

const COLS: &str = "id, title, category, list_type, created_at, updated_at, deleted_at, dirty, server_shadow, dirty_epoch";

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
        server_shadow: r.get(8)?,
        dirty_epoch: r.get(9)?,
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ChecklistShadow {
    title: String,
    category: String,
    list_type: String,
    updated_at: String,
    ack_epoch: i64,
}

fn checklist_shadow_json(shadow: &ChecklistShadow) -> String {
    serde_json::to_string(shadow).unwrap_or_else(|_| "{}".into())
}

fn parse_checklist_shadow(s: &str) -> Option<ChecklistShadow> {
    serde_json::from_str(s).ok()
}

fn checklist_shadow_from_row(row: &ChecklistRow, updated_at: &str, ack_epoch: i64) -> ChecklistShadow {
    ChecklistShadow {
        title: row.title.clone(),
        category: row.category.clone(),
        list_type: row.list_type.clone(),
        updated_at: updated_at.into(),
        ack_epoch,
    }
}

fn checklist_shadow_from_server(c: &ServerChecklist, ack_epoch: i64) -> ChecklistShadow {
    ChecklistShadow {
        title: c.title.clone(),
        category: c.category.clone(),
        list_type: c.list_type.clone().unwrap_or_else(|| "simple".into()),
        updated_at: c.updated_at.clone(),
        ack_epoch,
    }
}

#[derive(Debug, PartialEq)]
enum FieldMerge {
    Adopt(String),
    Keep,
    Conflict,
}

fn merge_string_field(base: &str, mine: &str, theirs: &str) -> FieldMerge {
    if mine == base {
        if theirs == base {
            FieldMerge::Keep
        } else {
            FieldMerge::Adopt(theirs.into())
        }
    } else if theirs == base {
        FieldMerge::Keep
    } else {
        FieldMerge::Conflict
    }
}

fn surface_checklist_conflict(
    conn: &Connection,
    id: &str,
    base: &ChecklistShadow,
    local: &ChecklistRow,
    server: &ServerChecklist,
) -> AppResult<()> {
    let payload = serde_json::json!({
        "shadow": {"title": base.title, "category": base.category, "list_type": base.list_type, "updated_at": base.updated_at},
        "local": {"title": local.title, "category": local.category, "list_type": local.list_type, "updated_at": local.updated_at},
        "server": {"title": server.title, "category": server.category, "list_type": server.list_type.clone().unwrap_or_else(|| "simple".into()), "updated_at": server.updated_at},
    });
    crate::db::outbox::enqueue(conn, "conflict", "checklist", id, &payload)?;
    let seq: i64 = conn.query_row("SELECT last_insert_rowid()", [], |r| r.get(0))?;
    crate::db::outbox::mark_conflict(conn, seq, "L2 3-way field conflict")?;
    Ok(())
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
    let existing = get_checklist(conn, &c.id)?;
    let server_list_type = c.list_type.clone().unwrap_or_else(|| "simple".into());

    if let Some(row) = existing {
        // A local row that has never been synced (shadow NULL) and is dirty is a
        // local insert: shield it from a server row with the same id. A clean
        // never-synced row adopts server truth (pre-L2 rows or delete-resurrect).
        if row.server_shadow.is_none() && row.dirty_epoch > 0 {
            return Ok(false);
        }

        let base = row
            .server_shadow
            .as_deref()
            .and_then(parse_checklist_shadow)
            .unwrap_or_else(|| checklist_shadow_from_row(&row, row.updated_at.as_deref().unwrap_or(""), 0));
        let ack_epoch = base.ack_epoch;

        // Dirty rows are shielded from server pulls: their queued local edits own
        // the row until they replay and ack a new shadow.
        if row.dirty_epoch > ack_epoch {
            return Ok(false);
        }

        let title_merge = merge_string_field(&base.title, &row.title, &c.title);
        let cat_merge = merge_string_field(&base.category, &row.category, &c.category);
        let type_merge = merge_string_field(&base.list_type, &row.list_type, &server_list_type);

        if title_merge == FieldMerge::Conflict
            || cat_merge == FieldMerge::Conflict
            || type_merge == FieldMerge::Conflict
        {
            surface_checklist_conflict(conn, &c.id, &base, &row, c)?;
            return Ok(false);
        }

        let new_title = match title_merge {
            FieldMerge::Adopt(v) => v,
            FieldMerge::Keep => row.title.clone(),
            FieldMerge::Conflict => unreachable!(),
        };
        let new_category = match cat_merge {
            FieldMerge::Adopt(v) => v,
            FieldMerge::Keep => row.category.clone(),
            FieldMerge::Conflict => unreachable!(),
        };
        let new_list_type = match type_merge {
            FieldMerge::Adopt(v) => v,
            FieldMerge::Keep => row.list_type.clone(),
            FieldMerge::Conflict => unreachable!(),
        };

        let any_field_moved = new_title != row.title
            || new_category != row.category
            || new_list_type != row.list_type;

        let shadow = checklist_shadow_from_server(c, row.dirty_epoch);
        if !any_field_moved {
            if crate::db::notes::local_stamp_not_older(row.updated_at.as_deref(), &c.updated_at) {
                return Ok(false);
            }
            conn.execute(
                "UPDATE checklists SET title=?2, category=?3, list_type=?4, created_at=?5, updated_at=?6, dirty=0, deleted_at=NULL, server_shadow=?7 WHERE id=?1",
                rusqlite::params![c.id, new_title, new_category, new_list_type, c.created_at, c.updated_at, checklist_shadow_json(&shadow)],
            )?;
            items::reconcile(conn, &c.id, &items::flatten(&c.items))?;
            return Ok(true);
        }

        conn.execute(
            "UPDATE checklists SET title=?2, category=?3, list_type=?4, created_at=?5, updated_at=?6, dirty=0, deleted_at=NULL, server_shadow=?7 WHERE id=?1",
            rusqlite::params![c.id, new_title, new_category, new_list_type, c.created_at, c.updated_at, checklist_shadow_json(&shadow)],
        )?;
        items::reconcile(conn, &c.id, &items::flatten(&c.items))?;
        return Ok(true);
    }

    // Brand-new server row: adopt verbatim and stamp its first shadow.
    let shadow = checklist_shadow_from_server(c, 0);
    conn.execute(
        "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty, deleted_at, server_shadow, dirty_epoch) VALUES (?1,?2,?3,?4,?5,?6,0,NULL,?7,0)",
        rusqlite::params![c.id, c.title, c.category, server_list_type, c.created_at, c.updated_at, checklist_shadow_json(&shadow)],
    )?;
    items::reconcile(conn, &c.id, &items::flatten(&c.items))?;
    Ok(true)
}

pub fn insert_local_list(conn: &Connection, n: &NewChecklist) -> AppResult<ChecklistRow> {
    let id = uuid::Uuid::new_v4().to_string();
    let ts = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty, dirty_epoch) VALUES (?1,?2,?3,'simple',?4,?4,1,1)",
        rusqlite::params![id, n.title, n.category, ts],
    )?;
    Ok(get_checklist(conn, &id)?.unwrap())
}

pub fn update_local_list(conn: &Connection, id: &str, title: Option<&str>, category: Option<&str>) -> AppResult<ChecklistRow> {
    let existing = get_checklist(conn, id)?.ok_or_else(|| crate::error::AppError::Other("list not found".into()))?;
    // stage-2 L1: stamp the EDIT's wall clock (mirrors notes::update_local) —
    // the envelope guard compares the server's stamp against this edit clock.
    // dirty_epoch bumps in the same statement so the shadow-epoch compare can
    // shield the row while this edit is in flight.
    conn.execute(
        "UPDATE checklists SET title=?2, category=?3, dirty=1, updated_at=?4, dirty_epoch=dirty_epoch+1 WHERE id=?1",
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
/// FTS refreshed — the envelope mirror of notes::adopt_server. Re-stamps the
/// shadow so the next pull has a clean base.
pub fn adopt_server(conn: &Connection, c: &crate::jotty::models::ServerChecklist) -> AppResult<()> {
    let row = get_checklist(conn, &c.id)?;
    let ack_epoch = row.as_ref().map(|r| r.dirty_epoch).unwrap_or(0);
    let server_list_type = c.list_type.clone().unwrap_or_else(|| "simple".into());
    conn.execute(
        "UPDATE checklists SET title=?2, category=?3, list_type=?4, updated_at=?5, dirty=0, deleted_at=NULL, server_shadow=?6 WHERE id=?1",
        rusqlite::params![c.id, c.title, c.category, server_list_type, c.updated_at, checklist_shadow_json(&checklist_shadow_from_server(c, ack_epoch))],
    )?;
    items::reconcile(conn, &c.id, &items::flatten(&c.items))
}

pub fn mark_list_synced(conn: &Connection, id: &str, server_updated_at: &str) -> AppResult<()> {
    let row = get_checklist(conn, id)?;
    let ack_epoch = row.as_ref().map(|r| r.dirty_epoch).unwrap_or(0);
    let shadow = row
        .as_ref()
        .map(|r| checklist_shadow_from_row(r, server_updated_at, ack_epoch))
        .unwrap_or_else(|| ChecklistShadow {
            title: String::new(),
            category: String::new(),
            list_type: "simple".into(),
            updated_at: server_updated_at.into(),
            ack_epoch,
        });
    conn.execute(
        "UPDATE checklists SET dirty=0, updated_at=?2, server_shadow=?3 WHERE id=?1",
        rusqlite::params![id, server_updated_at, checklist_shadow_json(&shadow)],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{migrations, open, outbox};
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

    fn seed_shadow(conn: &Connection, id: &str, title: &str, category: &str, list_type: &str, updated: &str, epoch: i64) {
        let shadow = ChecklistShadow { title: title.into(), category: category.into(), list_type: list_type.into(), updated_at: updated.into(), ack_epoch: epoch };
        conn.execute(
            "UPDATE checklists SET server_shadow=?2, dirty_epoch=?3 WHERE id=?1",
            rusqlite::params![id, checklist_shadow_json(&shadow), epoch],
        ).unwrap();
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
        assert_eq!(crate::db::items::list_for_checklist(&conn, &local.id).unwrap().len(), 2);
        // lists_fts searchable
        let hits: Vec<String> = conn.prepare("SELECT id FROM lists_fts WHERE lists_fts MATCH 'a b'").unwrap()
            .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(hits, vec![local.id]);
    }

    // L2 3-way envelope merge fences.

    #[test]
    fn upsert_clean_local_adopts_server_title_move() {
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "base".into(), category: "Home".into() }).unwrap();
        mark_list_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        let c = server_checklist(&local.id, "theirs", "2026-02-01T00:00:00.000Z", vec![]);
        assert!(upsert_list_from_server(&conn, &c).unwrap());
        let after = get_checklist(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.title, "theirs");
        assert!(!after.dirty);
    }

    #[test]
    fn upsert_keeps_local_title_when_server_matches_shadow() {
        // Clean row, base=server, local moved → keep local.
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "base".into(), category: "Home".into() }).unwrap();
        mark_list_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        // simulate a local value change that the shadow still sees as base
        conn.execute("UPDATE checklists SET title='mine' WHERE id=?1", [&local.id]).unwrap();
        let c = ServerChecklist {
            id: local.id.clone(),
            title: "base".into(),
            category: "Home".into(),
            list_type: Some("simple".into()),
            items: vec![],
            statuses: None,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: "2026-01-01T00:00:00.000Z".into(),
        };
        assert!(!upsert_list_from_server(&conn, &c).unwrap());
        let after = get_checklist(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.title, "mine");
        assert!(!after.dirty, "a clean row with server==shadow must stay clean");
    }

    #[test]
    fn upsert_surfaces_checklist_conflict_when_both_moved() {
        // Clean row, both sides moved relative to the shadow → conflict.
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "base".into(), category: "Home".into() }).unwrap();
        mark_list_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        conn.execute("UPDATE checklists SET title='mine' WHERE id=?1", [&local.id]).unwrap();
        let c = server_checklist(&local.id, "theirs", "2026-02-01T00:00:00.000Z", vec![]);
        assert!(!upsert_list_from_server(&conn, &c).unwrap());
        let after = get_checklist(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.title, "mine", "conflict keeps the local edit");
        assert!(!after.dirty, "conflict rows stay clean");
        let conflict_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE state='conflict' AND entity='checklist' AND op_type='conflict'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(conflict_count, 1, "a both-moved envelope must surface a checklist conflict");
    }

    #[test]
    fn upsert_dirty_shield_blocks_server_move() {
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "base".into(), category: "Home".into() }).unwrap();
        // manually stamp a shadow with ack_epoch=1, then make a local edit that bumps dirty_epoch to 2.
        seed_shadow(&conn, &local.id, "base", "Home", "simple", "2026-01-01T00:00:00.000Z", 1);
        update_local_list(&conn, &local.id, Some("mine"), None).unwrap();
        let c = server_checklist(&local.id, "theirs", "2026-02-01T00:00:00.000Z", vec![]);
        assert!(!upsert_list_from_server(&conn, &c).unwrap());
        let after = get_checklist(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.title, "mine", "dirty-shield must not clobber the local edit");
        assert!(after.dirty);
    }

    #[test]
    fn mark_list_synced_stamps_server_shadow() {
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "mine".into(), category: "Home".into() }).unwrap();
        mark_list_synced(&conn, &local.id, "2026-03-01T00:00:00.000Z").unwrap();
        let after = get_checklist(&conn, &local.id).unwrap().unwrap();
        assert!(!after.dirty);
        assert!(after.server_shadow.is_some());
        let shadow: ChecklistShadow = serde_json::from_str(after.server_shadow.as_deref().unwrap()).unwrap();
        assert_eq!(shadow.title, "mine");
        assert_eq!(shadow.updated_at, "2026-03-01T00:00:00.000Z");
    }

    #[test]
    fn adopt_server_re_stamps_shadow_and_clears_dirty() {
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "local".into(), category: "Home".into() }).unwrap();
        let c = server_checklist(&local.id, "server", "2026-05-01T00:00:00.000Z", vec![ServerItem::simple("x")]);
        adopt_server(&conn, &c).unwrap();
        let after = get_checklist(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.title, "server");
        assert!(!after.dirty);
        let shadow: ChecklistShadow = serde_json::from_str(after.server_shadow.as_deref().unwrap()).unwrap();
        assert_eq!(shadow.title, "server");
        assert_eq!(shadow.updated_at, "2026-05-01T00:00:00.000Z");
    }

    #[test]
    fn local_insert_bumps_dirty_epoch() {
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "mine".into(), category: "Home".into() }).unwrap();
        assert_eq!(local.dirty_epoch, 1);
        assert!(local.dirty);
    }

    #[test]
    fn local_update_bumps_dirty_epoch() {
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "mine".into(), category: "Home".into() }).unwrap();
        let updated = update_local_list(&conn, &local.id, Some("new"), None).unwrap();
        assert_eq!(updated.dirty_epoch, 2);
        assert!(updated.dirty);
    }

    // L2 3-way envelope merge + shadow-stamping fences.

    #[test]
    fn upsert_conflicts_when_both_sides_moved() {
        // mutation: surface_checklist_conflict — both local and server moved the
        // envelope relative to the acknowledged shadow.
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "base".into(), category: "Home".into() }).unwrap();
        mark_list_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        conn.execute("UPDATE checklists SET title='mine' WHERE id=?1", [&local.id]).unwrap();
        let c = ServerChecklist {
            id: local.id.clone(),
            title: "theirs".into(),
            category: "Home".into(),
            list_type: Some("simple".into()),
            items: vec![],
            statuses: None,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: "2026-02-01T00:00:00.000Z".into(),
        };
        assert!(!upsert_list_from_server(&conn, &c).unwrap());
        let after = get_checklist(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.title, "mine", "conflict must keep the local edit");
        let conflict_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE state='conflict' AND entity='checklist' AND op_type='conflict'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(conflict_count, 1, "a both-moved envelope must surface a checklist conflict");
    }

    #[test]
    fn shadow_stamped_on_mark_synced_and_adopt_server() {
        // mutation: mark_list_synced and adopt_server must both stamp server_shadow.
        let conn = db();
        let local = insert_local_list(&conn, &NewChecklist { title: "mine".into(), category: "Home".into() }).unwrap();
        mark_list_synced(&conn, &local.id, "2026-03-01T00:00:00.000Z").unwrap();
        let after = get_checklist(&conn, &local.id).unwrap().unwrap();
        assert!(!after.dirty);
        let shadow: ChecklistShadow = serde_json::from_str(after.server_shadow.as_deref().unwrap()).unwrap();
        assert_eq!(shadow.title, "mine");
        assert_eq!(shadow.updated_at, "2026-03-01T00:00:00.000Z");

        let c = server_checklist(&local.id, "server", "2026-05-01T00:00:00.000Z", vec![]);
        adopt_server(&conn, &c).unwrap();
        let after = get_checklist(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.title, "server");
        assert!(!after.dirty);
        let shadow: ChecklistShadow = serde_json::from_str(after.server_shadow.as_deref().unwrap()).unwrap();
        assert_eq!(shadow.title, "server");
        assert_eq!(shadow.updated_at, "2026-05-01T00:00:00.000Z");
    }
}
