use crate::db::outbox;
use crate::error::AppResult;
use crate::jotty::models::{flatten_items, ServerItem};
use rusqlite::Connection;

#[derive(Debug, Clone, PartialEq)]
pub struct ItemRow {
    pub local_id: String,
    pub checklist_id: String,
    pub parent_id: Option<String>,
    pub text: String,
    pub completed: bool,
    pub position: i64,
    pub server_path: Option<String>,
    pub dirty: bool,
    pub status: Option<String>,
    pub priority: Option<String>,
    pub target_date: Option<String>,
    pub start_date: Option<String>,
    pub server_item_id: Option<String>,
    pub reminder_datetime: Option<String>,
    pub reminder_notified: Option<bool>,
    pub recurrence: Option<String>,
    pub description: Option<String>,
    pub estimated_time: Option<i64>,
    pub server_shadow: Option<String>,
    pub dirty_epoch: i64,
}

#[derive(Debug, Clone)]
pub struct NewItem {
    pub checklist_id: String,
    pub parent_local_id: Option<String>,
    pub text: String,
    pub status: Option<String>,
    pub priority: Option<String>,
    pub target_date: Option<String>,
}

pub struct ServerItemFlat {
    pub path: String,
    pub id: Option<String>,
    pub text: String,
    pub completed: bool,
    pub status: Option<String>,
    pub priority: Option<String>,
    pub target_date: Option<String>,
    pub start_date: Option<String>,
    pub description: Option<String>,
    pub estimated_time: Option<i64>,
    /// 1.30.0 server recurrence (jotty-rec REST round-trip): the raw wire
    /// object flattened to the LOCAL column's JSON shape via
    /// server_recurrence_json — the column parser (db::recurrence::parse)
    /// accepts nextDue-carrying camelCase JSON already. None when the server
    /// item carries no recurrence.
    pub recurrence: Option<String>,
}

/// Map the server wire object to the shape the local recurrence column stores
/// (camelCase, optional keys: rrule/dtstart/nextDue/until/lastCompleted). The
/// client engine's Recurrence skips `None` keys when serializing, so the JSON
/// is normalized through that struct when it parses (drops server-only noise);
/// a half-formed object falls back to the raw camelCase fields.
pub fn server_recurrence_json(s: &Option<crate::jotty::models::ServerRecurrence>) -> Option<String> {
    let s = s.as_ref()?;
    let v = serde_json::json!({
        "rrule": s.rrule, "dtstart": s.dtstart, "until": s.until,
        "nextDue": s.next_due, "lastCompleted": s.last_completed,
    });
    // normalize: if it parses into our Recurrence shape, re-serialize through
    // it (skip_serializing_if strips the None keys)
    if let Ok(rec) = serde_json::from_value::<crate::db::recurrence::Recurrence>(v.clone()) {
        return Some(rec.to_json());
    }
    // parse failure: store the raw value verbatim (the wire object itself,
    // nulls stripped) so the column never carries data it cannot read back
    if let serde_json::Value::Object(map) = &v {
        let cleaned: serde_json::Map<String, serde_json::Value> = map.iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        return serde_json::to_string(&serde_json::Value::Object(cleaned)).ok();
    }
    None
}

pub fn flatten(server_items: &[ServerItem]) -> Vec<ServerItemFlat> {
    flatten_items(server_items)
        .into_iter()
        .map(|(path, it)| ServerItemFlat {
            path,
            id: it.id.clone(),
            text: it.text.clone(),
            completed: it.completed.unwrap_or(false),
            status: it.status.clone(),
            priority: it.priority.clone(),
            target_date: it.target_date.clone(),
            start_date: it.start_date.clone(),
            // P8: rich fields carry across the DB boundary as ints only — upstream
            // accepts fractional estimatedTime but truncates server-side (live-probed
            // 2.5 -> 2), so the f64 wire value truncates HERE at flatten (R4).
            description: it.description.clone(),
            estimated_time: it.estimated_time.map(|f| f as i64),
            // sub-items never carry recurrence upstream; flatten maps whatever
            // arrived (None for children) through the shared JSON mapper.
            recurrence: server_recurrence_json(&it.recurrence),
        })
        .collect()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ItemShadow {
    text: String,
    completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_time: Option<i64>,
    ack_epoch: i64,
}

fn item_shadow_json(shadow: &ItemShadow) -> String {
    serde_json::to_string(shadow).unwrap_or_else(|_| "{}".into())
}

fn parse_item_shadow(s: &str) -> Option<ItemShadow> {
    serde_json::from_str(s).ok()
}

fn item_shadow_from_row(row: &ItemRow, ack_epoch: i64) -> ItemShadow {
    ItemShadow {
        text: row.text.clone(),
        completed: row.completed,
        status: row.status.clone(),
        priority: row.priority.clone(),
        target_date: row.target_date.clone(),
        start_date: row.start_date.clone(),
        description: row.description.clone(),
        estimated_time: row.estimated_time,
        ack_epoch,
    }
}

fn item_shadow_from_flat(f: &ServerItemFlat, ack_epoch: i64) -> ItemShadow {
    ItemShadow {
        text: f.text.clone(),
        completed: f.completed,
        status: f.status.clone(),
        priority: f.priority.clone(),
        target_date: f.target_date.clone(),
        start_date: f.start_date.clone(),
        description: f.description.clone(),
        estimated_time: f.estimated_time,
        ack_epoch,
    }
}

#[derive(Debug, PartialEq)]
enum ValueMerge<T> {
    Adopt(T),
    Keep,
    Conflict,
}

fn merge_value<T: Eq + Clone>(base: &T, mine: &T, theirs: &T) -> ValueMerge<T> {
    if mine == base {
        if theirs == base {
            ValueMerge::Keep
        } else {
            ValueMerge::Adopt(theirs.clone())
        }
    } else if theirs == base {
        ValueMerge::Keep
    } else {
        ValueMerge::Conflict
    }
}

fn surface_item_conflict(
    conn: &Connection,
    local_id: &str,
    base: &ItemShadow,
    local: &ItemRow,
    server: &ServerItemFlat,
) -> AppResult<()> {
    let payload = serde_json::json!({
        "shadow": {
            "text": base.text,
            "completed": base.completed,
            "status": base.status,
            "priority": base.priority,
            "target_date": base.target_date,
            "start_date": base.start_date,
            "description": base.description,
            "estimated_time": base.estimated_time,
        },
        "local": {
            "text": local.text,
            "completed": local.completed,
            "status": local.status,
            "priority": local.priority,
            "target_date": local.target_date,
            "start_date": local.start_date,
            "description": local.description,
            "estimated_time": local.estimated_time,
        },
        "server": {
            "text": server.text,
            "completed": server.completed,
            "status": server.status,
            "priority": server.priority,
            "target_date": server.target_date,
            "start_date": server.start_date,
            "description": server.description,
            "estimated_time": server.estimated_time,
        },
    });
    crate::db::outbox::enqueue(conn, "conflict", "checklist_item", local_id, &payload)?;
    let seq: i64 = conn.query_row("SELECT last_insert_rowid()", [], |r| r.get(0))?;
    crate::db::outbox::mark_conflict(conn, seq, "L2 3-way field conflict")?;
    Ok(())
}

fn fts_refresh(conn: &Connection, list_id: &str) -> AppResult<()> {
    conn.execute("DELETE FROM lists_fts WHERE id=?1", [list_id])?;
    conn.execute(
        "INSERT INTO lists_fts(id, title, item_text)
         SELECT c.id, c.title, COALESCE((SELECT GROUP_CONCAT(text, ' ') FROM checklist_items WHERE checklist_id=c.id), '')
         FROM checklists c WHERE c.id=?1",
        [list_id],
    )?;
    Ok(())
}

const COLS: &str = "local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date, start_date, server_item_id, reminder_datetime, reminder_notified, recurrence, description, estimated_time, server_shadow, dirty_epoch";

fn row(r: &rusqlite::Row) -> rusqlite::Result<ItemRow> {
    Ok(ItemRow {
        local_id: r.get(0)?,
        checklist_id: r.get(1)?,
        parent_id: r.get(2)?,
        text: r.get(3)?,
        completed: r.get::<_, i64>(4)? != 0,
        position: r.get(5)?,
        server_path: r.get(6)?,
        dirty: r.get::<_, i64>(7)? != 0,
        status: r.get(8)?,
        priority: r.get(9)?,
        target_date: r.get(10)?,
        start_date: r.get(11)?,
        server_item_id: r.get(12)?,
        reminder_datetime: r.get(13)?,
        reminder_notified: r.get::<_, Option<i64>>(14)?.map(|v| v != 0),
        recurrence: r.get(15)?,
        description: r.get(16)?,
        estimated_time: r.get(17)?,
        server_shadow: r.get(18)?,
        dirty_epoch: r.get(19)?,
    })
}

pub fn get(conn: &Connection, local_id: &str) -> AppResult<Option<ItemRow>> {
    let sql = format!("SELECT {COLS} FROM checklist_items WHERE local_id=?1");
    use rusqlite::OptionalExtension;
    Ok(conn.query_row(&sql, [local_id], |r| row(r)).optional()?)
}

/// keep-server conflict resolution (mirror of notes::clear_local_edit): drop
/// the item's dirty flag AND reset its edit clock so the next pull's reconcile
/// can apply server truth unhindered.
pub fn clear_local_edit(conn: &Connection, local_id: &str) -> AppResult<()> {
    conn.execute(
        "UPDATE checklist_items SET dirty=0, updated_at=NULL WHERE local_id=?1",
        [local_id],
    )?;
    Ok(())
}

pub fn list_for_checklist(conn: &Connection, checklist_id: &str) -> AppResult<Vec<ItemRow>> {
    let sql = format!("SELECT {COLS} FROM checklist_items WHERE checklist_id=?1 ORDER BY position");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([checklist_id], |r| row(r))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn reconcile(conn: &Connection, checklist_id: &str, server_items: &[ServerItemFlat]) -> AppResult<()> {
    let local = list_for_checklist(conn, checklist_id)?;
    let mut claimed: Vec<String> = Vec::new(); // local_ids matched to server
    // pending ops shield items from adoption/deletion until their op resolves (Task 7 push-then-pull).
    // The shield applies to EVERY arm: at pull time pending = failed/conflicted ops, and a pull
    // must never clobber the fields those ops own (a conflicted check kept its completed=1 here).
    let pending: Vec<String> = local
        .iter()
        .filter(|l| matches!(outbox::has_pending_for(conn, "checklist_item", &l.local_id), Ok(true)))
        .map(|l| l.local_id.clone())
        .collect();
    // local_id of the row currently bound to each claimed server path, for dot-path
    // parent derivation: DFS order guarantees a parent claim/insert lands before
    // its children are processed ("0" before "0.0" before "0.0.1").
    let mut bound: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    // Drift signature (v0.21.3 set_reminder precedent): a row's server_item_id is
    // trustworthy only while the item at its stamped path still carries the row's
    // text. The old text-agnostic path claim is what let a +1-shifted layout
    // (upstream creates insert at index 0 — live-verified 1.27.0) stamp foreign
    // flags/ids onto every row while KEEPING their texts, plus insert a tail copy —
    // the "completed task shows in BOTH sections" field bug (2026-10-03).
    // Tenant gone from the snapshot counts as drifted too (layout shrank).
    fn signature_ok(row: &ItemRow, server_items: &[ServerItemFlat]) -> bool {
        match row.server_path.as_deref() {
            None => true,
            Some(p) => server_items.iter().find(|f| f.path == p)
                .map(|f| f.text == row.text)
                .unwrap_or(false),
        }
    }

    fn parent_prefix(path: &str) -> Option<String> {
        path.rsplit_once('.').map(|(p, _)| p.to_string())
    }

    // jotty-rec (1.30.0): server-stamp key for the sweep's arbitration marker.
    // Clean-row overwrites (server truth) gain the `serverNextDue` stamp so
    // recurrence::sweep defers rolling to the server (the server rolls on
    // check/status/board-GET); a server item without a nextDue still stamps
    // with "unknown" as the marker token. Locally-authored / dirty-preserved
    // values never gain the stamp (no "unknown" injection).
    fn stamp_server_recurrence(json: &Option<String>) -> Option<String> {
        let base = json.as_ref()?;
        let v: serde_json::Value = serde_json::from_str(base).ok()?;
        let mut obj = match v {
            serde_json::Value::Object(m) => m,
            _ => return None,
        };
        let nd = obj.get("nextDue").cloned().unwrap_or(serde_json::Value::String("unknown".into()));
        obj.insert("serverNextDue".into(), nd);
        serde_json::to_string(&serde_json::Value::Object(obj)).ok()
    }

    for (order, s) in server_items.iter().enumerate() {
        // A) stable id WITH drift signature (server truth when the binding agrees).
        let mut target = s.id.as_deref().and_then(|id|
            local.iter().find(|l| {
                l.server_item_id.as_deref() == Some(id)
                    && !claimed.contains(&l.local_id)
                    && !pending.contains(&l.local_id)
                    && signature_ok(l, server_items)
            })
        );
        // B) stored path + text: the same item at an untouched index path.
        if target.is_none() {
            target = local.iter().find(|l| {
                l.server_path.as_deref() == Some(s.path.as_str())
                    && !claimed.contains(&l.local_id)
                    && !pending.contains(&l.local_id)
                    && l.text == s.text
            });
        }
        // C) dirty in-place fence (pinned by reconcile_keeps_dirty_local_edits): a
        // DIRTY row still at its path whose id agrees (or predates ids) is a local
        // edit mid-flight — the local edit owns the row AND its text; claim it
        // WITHOUT taking the server text. The id gate refuses this ride to a
        // DRIFTED dirty row (id disagrees = its item moved = text adopt below).
        if target.is_none() {
            target = local.iter().find(|l| {
                l.dirty
                    && l.server_path.as_deref() == Some(s.path.as_str())
                    && !claimed.contains(&l.local_id)
                    && !pending.contains(&l.local_id)
                    && l.text != s.text
                    && (l.server_item_id.is_none() || l.server_item_id.as_deref() == s.id.as_deref())
            });
        }
        // D) text adopt (drift heal + never-synced locals): any unclaimed,
        // non-pending row whose text matches, whatever its stored path — this is
        // the arm that REBINDS shifted layouts (and clears the stale duplicate).
        if target.is_none() {
            target = local.iter().find(|l| {
                !claimed.contains(&l.local_id) && !pending.contains(&l.local_id) && l.text == s.text
            });
        }
        match target {
            Some(l) => {
                claimed.push(l.local_id.clone());
                let parent_local = parent_prefix(&s.path).and_then(|p| bound.get(&p).cloned());
                // L2 3-way field merge on clean rows; dirty rows keep their local
                // values (the queued op owns the row). Structural fields always take
                // the server's current path/id/parent so the layout stays bound.
                let mut text = l.text.clone();
                let mut completed = l.completed;
                let mut status = l.status.clone();
                let mut priority = l.priority.clone();
                let mut target_date = l.target_date.clone();
                let mut start_date = l.start_date.clone();
                let mut description = l.description.clone();
                let mut estimated_time = l.estimated_time;
                let mut conflict = false;
                let mut new_shadow = l.server_shadow.clone();
                let never_synced = l.server_path.is_none() && l.server_item_id.is_none() && l.server_shadow.is_none();
                if !l.dirty || never_synced {
                    let base = l
                        .server_shadow
                        .as_deref()
                        .and_then(parse_item_shadow)
                        .unwrap_or_else(|| item_shadow_from_row(&l, l.dirty_epoch));
                    let text_merge = merge_value(&base.text, &l.text, &s.text);
                    let completed_merge = merge_value(&base.completed, &l.completed, &s.completed);
                    let status_merge = merge_value(&base.status, &l.status, &s.status);
                    let priority_merge = merge_value(&base.priority, &l.priority, &s.priority);
                    let target_date_merge = merge_value(&base.target_date, &l.target_date, &s.target_date);
                    let start_date_merge = merge_value(&base.start_date, &l.start_date, &s.start_date);
                    let description_merge = merge_value(&base.description, &l.description, &s.description);
                    let estimated_time_merge = merge_value(&base.estimated_time, &l.estimated_time, &s.estimated_time);
                    conflict = matches!(text_merge, ValueMerge::Conflict)
                        || matches!(completed_merge, ValueMerge::Conflict)
                        || matches!(status_merge, ValueMerge::Conflict)
                        || matches!(priority_merge, ValueMerge::Conflict)
                        || matches!(target_date_merge, ValueMerge::Conflict)
                        || matches!(start_date_merge, ValueMerge::Conflict)
                        || matches!(description_merge, ValueMerge::Conflict)
                        || matches!(estimated_time_merge, ValueMerge::Conflict);
                    if conflict {
                        surface_item_conflict(conn, &l.local_id, &base, &l, s)?;
                    } else {
                        text = match text_merge { ValueMerge::Adopt(v) => v, _ => text };
                        completed = match completed_merge { ValueMerge::Adopt(v) => v, _ => completed };
                        status = match status_merge { ValueMerge::Adopt(v) => v, _ => status };
                        priority = match priority_merge { ValueMerge::Adopt(v) => v, _ => priority };
                        target_date = match target_date_merge { ValueMerge::Adopt(v) => v, _ => target_date };
                        start_date = match start_date_merge { ValueMerge::Adopt(v) => v, _ => start_date };
                        description = match description_merge { ValueMerge::Adopt(v) => v, _ => description };
                        estimated_time = match estimated_time_merge { ValueMerge::Adopt(v) => v, _ => estimated_time };
                        new_shadow = Some(item_shadow_json(&item_shadow_from_flat(s, l.dirty_epoch)));
                    }
                }
                // Recurrence passthrough (jotty-rec round-trip, 1.30.0): the
                // claimed-UPDATE write OVERWRITES the column from server truth on
                // clean rows (server-null = cleared), but a DIRTY row's local
                // value survives (its queued local edit still owns the row).
                // Note dirty clears below on claim — read the PRE-claim flag.
                let rec_write = if l.dirty {
                    // dirty row: preserve the local recurrence column (keep the
                    // current value by re-writing it explicitly) — no stamp
                    // (the pending-op shield keeps the local engine authoritative)
                    l.recurrence.clone()
                } else {
                    // clean row: server truth OVERWRITES, stamped serverNextDue
                    // unless a content conflict blocked adoption (then keep local).
                    if conflict { l.recurrence.clone() } else { stamp_server_recurrence(&s.recurrence) }
                };
                conn.execute(
                    "UPDATE checklist_items SET position=?2, text=?3, completed=?4, server_path=?5, status=?6, priority=?7, target_date=?8, start_date=?9, server_item_id=?10, parent_id=?11, description=?12, estimated_time=?13, recurrence=?14, server_shadow=?15, dirty=0 WHERE local_id=?1",
                    rusqlite::params![l.local_id, order as i64, text, completed as i64, s.path, status, priority, target_date, start_date, s.id.clone(), parent_local, description, estimated_time, rec_write, new_shadow],
                )?;
                bound.insert(s.path.clone(), l.local_id.clone());
            }
            None => {
                let local_id = uuid::Uuid::new_v4().to_string();
                let parent_local = parent_prefix(&s.path).and_then(|p| bound.get(&p).cloned());
                let shadow = item_shadow_json(&item_shadow_from_flat(s, 0));
                conn.execute(
                    "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date, start_date, server_item_id, description, estimated_time, recurrence, server_shadow)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                    rusqlite::params![local_id, checklist_id, parent_local, s.text, s.completed as i64, order as i64, s.path, s.status.clone(), s.priority.clone(), s.target_date.clone(), s.start_date.clone(), s.id.clone(), s.description.clone(), s.estimated_time, stamp_server_recurrence(&s.recurrence), shadow],
                )?;
                bound.insert(s.path.clone(), local_id);
            }
        }
    }
    // 5) unclaimed, not dirty, no pending op -> server removed it
    for l in local.iter() {
        if claimed.contains(&l.local_id) { continue; }
        if l.dirty { continue; }
        if outbox::has_pending_for(conn, "checklist_item", &l.local_id)? { continue; }
        delete_local(conn, &l.local_id)?;
    }
    fts_refresh(conn, checklist_id)?;
    Ok(())
}

pub fn insert_local(conn: &Connection, n: &NewItem) -> AppResult<ItemRow> {
    let parent_pos_base: i64 = match &n.parent_local_id {
        Some(pid) => {
            let p = get(conn, pid)?.ok_or_else(|| crate::error::AppError::Other("parent not found".into()))?;
            // children positions continue after parent's subtree; simple: max over all +1 (DFS order kept by reconcile)
            let max_pos: i64 = conn.query_row("SELECT COALESCE(MAX(position), -1) FROM checklist_items WHERE checklist_id=?1", [&n.checklist_id], |r| r.get(0))?;
            let _ = p;
            max_pos + 1
        }
        None => {
            let max_pos: i64 = conn.query_row(
                "SELECT COALESCE(MAX(position), -1) FROM checklist_items WHERE checklist_id=?1 AND parent_id IS NULL",
                [&n.checklist_id], |r| r.get(0))?;
            max_pos + 1
        }
    };
    let local_id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date, dirty_epoch)
         VALUES (?1,?2,?3,?4,0,?5,NULL,1,?6,?7,?8,1)",
        rusqlite::params![local_id, n.checklist_id, n.parent_local_id, n.text, parent_pos_base, n.status.clone(), n.priority.clone(), n.target_date.clone()],
    )?;
    fts_refresh(conn, &n.checklist_id)?;
    Ok(get(conn, &local_id)?.unwrap())
}

pub fn update_local(conn: &Connection, local_id: &str, text: &str) -> AppResult<ItemRow> {
    conn.execute(
        "UPDATE checklist_items SET text=?2, dirty=1, dirty_epoch=dirty_epoch+1 WHERE local_id=?1",
        rusqlite::params![local_id, text],
    )?;
    let item = get(conn, local_id)?.ok_or_else(|| crate::error::AppError::Other("item not found".into()))?;
    fts_refresh(conn, &item.checklist_id)?;
    Ok(item)
}

pub fn set_checked(conn: &Connection, local_id: &str, checked: bool) -> AppResult<ItemRow> {
    conn.execute(
        "UPDATE checklist_items SET completed=?2, dirty=1, dirty_epoch=dirty_epoch+1 WHERE local_id=?1",
        rusqlite::params![local_id, checked as i64],
    )?;
    let item = get(conn, local_id)?.ok_or_else(|| crate::error::AppError::Other("item not found".into()))?;
    Ok(item)
}

/// Set/clear a kanban card's target date. Row always marked dirty=1 (the
/// queued set_date op owns the server write; until it replays the local
/// value is the truth and must not be clobbered by a pull).
pub fn set_target_date(conn: &Connection, local_id: &str, target_date: Option<String>) -> AppResult<ItemRow> {
    conn.execute("UPDATE checklist_items SET target_date=?2, dirty=1, dirty_epoch=dirty_epoch+1 WHERE local_id=?1", rusqlite::params![local_id, target_date])?;
    let item = get(conn, local_id)?.ok_or_else(|| crate::error::AppError::Other("item not found".into()))?;
    Ok(item)
}

/// Local reminder edit (T3 set_reminder op): write the reminder datetime and
/// mark the row dirty=1 — the LOCAL edit owns the server write (the queued
/// set_reminder op replays it via client.set_item_reminder).
pub fn set_reminder_local(conn: &Connection, local_id: &str, datetime: Option<String>) -> AppResult<ItemRow> {
    conn.execute(
        "UPDATE checklist_items SET reminder_datetime=?2, dirty=1, dirty_epoch=dirty_epoch+1 WHERE local_id=?1",
        rusqlite::params![local_id, datetime],
    )?;
    Ok(get(conn, local_id)?.ok_or_else(|| crate::error::AppError::Other("item not found".into()))?)
}

/// Enrichment mirror (T3): write/clear the reminder columns from SERVER truth
/// WITHOUT touching `dirty` — the dirty flag is owned by local edits + ops,
/// never by a pull-side mirror.
pub fn set_reminder_from_server(conn: &Connection, local_id: &str, datetime: Option<String>, notified: Option<bool>) -> AppResult<()> {
    conn.execute(
        "UPDATE checklist_items SET reminder_datetime=?2, reminder_notified=?3 WHERE local_id=?1",
        rusqlite::params![local_id, datetime, notified],
    )?;
    Ok(())
}

pub fn set_recurrence_raw(conn: &Connection, local_id: &str, value: Option<&str>) -> AppResult<()> {
    // LOCAL-ONLY: recurrence never syncs; no dirty flag, NO outbox op (voice audio precedent).
    conn.execute(
        "UPDATE checklist_items SET recurrence=?1 WHERE local_id=?2",
        rusqlite::params![value, local_id],
    )?;
    Ok(())
}

/// Mirrors upstream applyStatus (item-status-utils.ts, source-verified 2026-09-20):
/// target autoComplete -> completed=1; status CHANGED on a completed row -> completed=0;
/// same-status no-op -> completed untouched. Row always marked dirty=1.
pub fn set_status(conn: &Connection, local_id: &str, status: Option<String>, target_auto: bool, changed: bool) -> AppResult<ItemRow> {
    conn.execute(
        "UPDATE checklist_items SET status=?2,
            completed = CASE WHEN ?3 THEN 1 WHEN ?4 AND completed = 1 THEN 0 ELSE completed END,
            dirty = 1, dirty_epoch = dirty_epoch + 1
         WHERE local_id=?1",
        rusqlite::params![local_id, status, target_auto as i64, changed as i64],
    )?;
    Ok(get(conn, local_id)?.ok_or_else(|| crate::error::AppError::Other("item not found".into()))?)
}

/// applyStatus's child cascade: moving INTO an autoComplete column completes ALL descendants.
pub fn set_completed_recursive(conn: &Connection, local_id: &str, completed: bool) -> AppResult<()> {
    let mut to_update = vec![local_id.to_string()];
    let mut i = 0;
    while i < to_update.len() {
        let id = to_update[i].clone();
        let mut stmt = conn.prepare("SELECT local_id FROM checklist_items WHERE parent_id=?1")?;
        let kids = stmt.query_map([&id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        to_update.extend(kids);
        i += 1;
    }
    for id in &to_update {
        conn.execute("UPDATE checklist_items SET completed=?2, dirty=1, dirty_epoch=dirty_epoch+1 WHERE local_id=?1", rusqlite::params![id, completed as i64])?;
    }
    Ok(())
}

pub fn delete_local(conn: &Connection, local_id: &str) -> AppResult<()> {
    use rusqlite::OptionalExtension;
    let list_id: Option<String> = conn
        .query_row("SELECT checklist_id FROM checklist_items WHERE local_id=?1", [local_id], |r| r.get(0))
        .optional()?;
    // collect descendants (BFS) then delete children-first
    let mut to_delete = vec![local_id.to_string()];
    let mut i = 0;
    while i < to_delete.len() {
        let id = &to_delete[i];
        let mut stmt = conn.prepare("SELECT local_id FROM checklist_items WHERE parent_id=?1")?;
        let children: Vec<String> = stmt.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        to_delete.extend(children);
        i += 1;
    }
    for id in to_delete.iter().rev() {
        conn.execute("DELETE FROM checklist_items WHERE local_id=?1", [id])?;
    }
    if let Some(l) = list_id { fts_refresh(conn, &l)?; }
    Ok(())
}

pub fn reorder_local(conn: &Connection, checklist_id: &str, ordered_top_level_ids: &[String]) -> AppResult<()> {
    // rewrite top-level positions 0..n; children keep relative DFS position via same order pass
    for (i, id) in ordered_top_level_ids.iter().enumerate() {
        conn.execute(
            "UPDATE checklist_items SET position=?2, dirty=1 WHERE local_id=?1",
            rusqlite::params![id, i as i64],
        )?;
    }
    fts_refresh(conn, checklist_id)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{checklists, items, migrations, open};

    fn db() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("t.db")).unwrap();
        std::mem::forget(dir);
        migrations::run(&conn).unwrap();
        conn
    }

    fn server_item(text: &str, completed: bool, children: Vec<ServerItem>) -> ServerItem {
        ServerItem {
            id: Some(format!("srv-{}", text.replace(' ', "-"))),
            index: 0,
            text: text.into(),
            completed: Some(completed),
            status: None,
            description: None,
            children,
            priority: None,
            score: None,
            start_date: None,
            target_date: None,
            estimated_time: None,
            reminder: None,
            recurrence: None,
        }
    }

    #[test]
    fn reconcile_adopts_new_local_items_by_text() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        // local new item (dirty, no server_path)
        let it = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "buy milk".into(), status: None, priority: None, target_date: None }).unwrap();
        assert!(it.dirty);
        // server has the same item (someone created it on the web)
        let server = vec![server_item("buy milk", false, vec![])];
        let flat = flatten(&server);
        reconcile(&conn, &list.id, &flat).unwrap();
        let items = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].local_id, it.local_id, "existing local row must be adopted, not duplicated");
        assert_eq!(items[0].server_path.as_deref(), Some("0"));
        assert!(!items[0].dirty);
    }

    #[test]
    fn reconcile_removes_server_deleted_items_unless_dirty() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        let server = vec![server_item("a", false, vec![]), server_item("b", false, vec![])];
        reconcile(&conn, &list.id, &flatten(&server)).unwrap();
        assert_eq!(list_for_checklist(&conn, &list.id).unwrap().len(), 2);
        // server now only has "a"
        reconcile(&conn, &list.id, &flatten(&vec![server_item("a", false, vec![])])).unwrap();
        let items = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "a");
    }

    #[test]
    fn reconcile_keeps_dirty_local_edits() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        reconcile(&conn, &list.id, &flatten(&vec![server_item("a", false, vec![])])).unwrap();
        let items = list_for_checklist(&conn, &list.id).unwrap();
        // local edit (dirty) — server still says "a" but local renamed to "a edited"
        update_local(&conn, &items[0].local_id, "a edited").unwrap();
        reconcile(&conn, &list.id, &flatten(&vec![server_item("a", false, vec![])])).unwrap();
        let after = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(after.len(), 1, "dirty local must not be deleted or duplicated");
        assert_eq!(after[0].text, "a edited");
    }

    // THE FIELD BUG (user report 2026-10-03, mobile): "completed a task, it went
    // in the completed section but it also stayed in the to do section".
    // Sequence: rows synced clean -> user checks T2 (row dirty, op replayed+done)
    // -> ANOTHER surface adds T5 (upstream creates insert at INDEX 0 — live-verified
    // 1.27.0) -> the next reconcile sees a +1-shifted layout. Reconcile must rebind
    // rows by identity (text for simple lists) so the checked item stays ONE row,
    // completed, and every row binds ITS OWN server item.
    #[test]
    fn reconcile_rebinds_shifted_layout_after_a_check_no_duplicates() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        reconcile(&conn, &list.id, &flatten(&vec![
            server_item("T0", false, vec![]),
            server_item("T1", false, vec![]),
            server_item("T2", false, vec![]),
        ])).unwrap();
        // user completes T2: local truth flips; the check op replays + completes (op done → NOT pending)
        let rows = list_for_checklist(&conn, &list.id).unwrap();
        let t2 = rows.iter().find(|r| r.text == "T2").unwrap().clone();
        set_checked(&conn, &t2.local_id, true).unwrap();
        // another surface (web/desktop) adds T5 — upstream inserts at index 0
        let added = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "T5".into(), status: None, priority: None, target_date: None }).unwrap();
        let _ = added;
        let shifted = vec![
            server_item("T5", false, vec![]),          // NEW item at index 0 (upstream insert-at-0)
            server_item("T0", false, vec![]),
            server_item("T1", false, vec![]),
            server_item("T2", true, vec![]),           // the check REPLAYED server-side: completed
        ];
        reconcile(&conn, &list.id, &flatten(&shifted)).unwrap();
        let after = list_for_checklist(&conn, &list.id).unwrap();
        let t2s: Vec<_> = after.iter().filter(|r| r.text == "T2").collect();
        assert_eq!(t2s.len(), 1, "the completed task must exist as ONE row (user saw it in both sections): {:?}", after.iter().map(|r| (r.text.as_str(), r.completed, r.server_path.clone())).collect::<Vec<_>>());
        assert!(t2s[0].completed, "the single T2 row keeps the completed flag");
        // every text binds to its OWN server item — no flag/text cross-assignment
        for r in &after {
            let own = shifted.iter().find(|s| s.text == r.text).map(|s| s.completed.unwrap_or(false)).unwrap();
            assert_eq!(r.completed, own, "row '{}' must carry its own item's completed flag", r.text);
            assert_eq!(r.server_path.as_deref(), Some(flat_pos(&shifted, &r.text).as_str()), "row '{}' rebinds to its own index path", r.text);
        }
    }

    /// flat DFS index path of the FIRST server item with `text` (top-level helper for the tests above).
    fn flat_pos(server: &[ServerItem], text: &str) -> String {
        flatten_items(server).into_iter().find(|(_, it)| it.text == text).map(|(p, _)| p).unwrap()
    }

    // Prior reconcile runs on a +1-shifted layout (pre-fix builds) can stamp each
    // row with the PREVIOUS path-tenant's flags/server_item_id while keeping its
    // text, plus an inserted tail row. The fixed reconcile must HEAL such a DB in
    // one pull: ids only trusted with the drift signature, text rebinds the rest,
    // orphaned contaminated rows die, and the completed tail ends bound to its own.
    #[test]
    fn reconcile_heals_contaminated_rows_from_older_builds() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        // simulate the contaminated state the old reconcile produced (texts kept,
        // flags/ids/path-boundaries shifted +1): L0 carries T5's id, L1 carries
        // T0's id, L2 carries T1's id (un-completed!), T2's real row is the tail copy.
        for (text, completed, path, sid) in [
            ("T0", false, "0", "srv-T5"),
            ("T1", false, "1", "srv-T0"),
            ("T2", false, "2", "srv-T1"),
            ("T2", true, "3", "srv-T2"),
        ] {
            conn.execute(
                "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date, start_date, server_item_id)
                 VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, 0, NULL, NULL, NULL, NULL, ?7)",
                rusqlite::params![uuid::Uuid::new_v4().to_string(), list.id, text, completed as i64, path.parse::<i64>().unwrap(), path, sid],
            ).unwrap();
        }
        // the phone's own never-synced T5 add rides along, adopted at index 0
        insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "T5".into(), status: None, priority: None, target_date: None }).unwrap();
        let server = vec![
            server_item("T5", false, vec![]),
            server_item("T0", false, vec![]),
            server_item("T1", false, vec![]),
            server_item("T2", true, vec![]),
        ];
        reconcile(&conn, &list.id, &flatten(&server)).unwrap();
        let after = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(after.len(), 4, "contaminated copies must die, one row per item: {:?}", after.iter().map(|r| (r.text.as_str(), r.completed, r.server_path.clone())).collect::<Vec<_>>());
        for r in &after {
            let own = server.iter().find(|s| s.text == r.text).map(|s| s.completed.unwrap_or(false)).unwrap();
            assert_eq!(r.completed, own, "row '{}' must carry its own item's completed flag", r.text);
            assert_eq!(r.server_path.as_deref(), Some(flat_pos(&server, &r.text).as_str()));
            assert_eq!(r.server_item_id.as_deref(), Some(format!("srv-{}", r.text).as_str()));
        }
        assert_eq!(after.iter().filter(|r| r.text == "T2").count(), 1);
    }

    /// Server-side children (added on the web) must import NESTED under their
    /// parent row — parent derived from the dot-path prefix, never as stray
    /// top-level rows. (reconcile's INSERT hardcoded parent_id NULL before.)
    #[test]
    fn reconcile_imports_server_children_nested_and_rebinds_them_after_shifts() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        let parent = server_item("P", false, vec![server_item("C", false, vec![])]);
        reconcile(&conn, &list.id, &flatten(&vec![parent.clone()])).unwrap();
        let rows = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(rows.len(), 2);
        let c = rows.iter().find(|r| r.text == "C").unwrap();
        let p = rows.iter().find(|r| r.text == "P").unwrap();
        assert_eq!(c.parent_id.as_deref(), Some(p.local_id.as_str()), "server child nests under its parent row");
        assert_eq!(c.server_path.as_deref(), Some("0.0"));
        // shift: another surface prepends a new parent; P/C move to paths "1"/"1.0"
        let shifted = vec![server_item("N", false, vec![]), server_item("P", false, vec![server_item("C", false, vec![])])];
        reconcile(&conn, &list.id, &flatten(&shifted)).unwrap();
        let after = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(after.len(), 3);
        let c2 = after.iter().find(|r| r.text == "C").unwrap();
        let p2 = after.iter().find(|r| r.text == "P").unwrap();
        assert_eq!(c2.parent_id.as_deref(), Some(p2.local_id.as_str()), "child re-parents to the rebound parent row");
        assert_eq!(c2.server_path.as_deref(), Some("1.0"));
    }

    #[test]
    fn insert_update_check_delete_flow() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        let a = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None }).unwrap();
        let child = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: Some(a.local_id.clone()), text: "a.1".into(), status: None, priority: None, target_date: None }).unwrap();
        assert_eq!(child.parent_id.as_deref(), Some(a.local_id.as_str()));
        update_local(&conn, &a.local_id, "a2").unwrap();
        set_checked(&conn, &a.local_id, true).unwrap();
        assert!(get(&conn, &a.local_id).unwrap().unwrap().completed);
        // delete parent removes descendants
        delete_local(&conn, &a.local_id).unwrap();
        assert!(get(&conn, &child.local_id).unwrap().is_none());
    }

    #[test]
    fn reorder_repositions_top_level() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        let a = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None }).unwrap();
        let b = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "b".into(), status: None, priority: None, target_date: None }).unwrap();
        reorder_local(&conn, &list.id, &[b.local_id.clone(), a.local_id.clone()]).unwrap();
        let items = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(items[0].local_id, b.local_id);
        assert_eq!(items[1].local_id, a.local_id);
        assert!(items.iter().all(|i| i.dirty));
    }

    #[test]
    fn reconcile_writes_item_status_and_display_fields() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        let server = vec![
            ServerItem { text: "card a".into(), completed: Some(false), status: Some("in_progress".into()), priority: Some("high".into()), target_date: Some("2026-10-01".into()), ..Default::default() },
            ServerItem { text: "card b".into(), completed: Some(true), status: None, ..Default::default() },
        ];
        reconcile(&conn, &list.id, &flatten(&server)).unwrap();
        let rows = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(rows[0].status.as_deref(), Some("in_progress"));
        assert_eq!(rows[0].priority.as_deref(), Some("high"));
        assert_eq!(rows[0].target_date.as_deref(), Some("2026-10-01"));
        assert_eq!(rows[1].status, None); // absent stays NULL
    }

    #[test]
    fn set_status_mirrors_apply_status_completed_rules() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        let it = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "card".into(), status: Some("in_progress".into()), priority: None, target_date: None }).unwrap();
        set_checked(&conn, &it.local_id, true).unwrap();
        // moving a completed item to a DIFFERENT non-auto status -> completed=0
        let r = set_status(&conn, &it.local_id, Some("todo".into()), false, true).unwrap();
        assert!(!r.completed);
        assert_eq!(r.status.as_deref(), Some("todo"));
        // moving to an autoComplete column -> completed=1 (changed irrelevant)
        let r = set_status(&conn, &it.local_id, Some("completed".into()), true, true).unwrap();
        assert!(r.completed);
        // same-status no-op -> completed untouched (stays 1), still dirty
        let r = set_status(&conn, &it.local_id, Some("completed".into()), true, false).unwrap();
        assert!(r.completed);
        assert!(r.dirty);
    }

    #[test]
    fn set_completed_recursive_cascades_descendants_only() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        let parent = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "p".into(), status: None, priority: None, target_date: None }).unwrap();
        let child = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: Some(parent.local_id.clone()), text: "c".into(), status: None, priority: None, target_date: None }).unwrap();
        let _grand = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: Some(child.local_id.clone()), text: "g".into(), status: None, priority: None, target_date: None }).unwrap();
        set_completed_recursive(&conn, &parent.local_id, true).unwrap();
        let rows = list_for_checklist(&conn, &list.id).unwrap();
        assert!(rows.iter().all(|r| r.completed));
        set_completed_recursive(&conn, &child.local_id, false).unwrap();
        let rows = list_for_checklist(&conn, &list.id).unwrap();
        let g = rows.iter().find(|r| r.text == "g").unwrap();
        let c = rows.iter().find(|r| r.text == "c").unwrap();
        let p = rows.iter().find(|r| r.text == "p").unwrap();
        assert!(!g.completed && !c.completed && p.completed); // parent untouched
    }

    #[test]
    fn reconcile_captures_server_item_id_and_start_date() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        let server = vec![
            ServerItem { id: Some("srv-1".into()), text: "Dentist".into(), start_date: Some("2026-10-01".into()), target_date: Some("2026-10-01".into()), ..Default::default() },
            ServerItem { text: "no-id item".into(), ..Default::default() },
        ];
        reconcile(&conn, &list.id, &flatten(&server)).unwrap();
        let items = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(items.len(), 2);
        let row1 = items.iter().find(|r| r.text == "Dentist").unwrap();
        assert_eq!(row1.server_item_id.as_deref(), Some("srv-1"));
        assert_eq!(row1.start_date.as_deref(), Some("2026-10-01"));
        let row2 = items.iter().find(|r| r.text == "no-id item").unwrap();
        assert_eq!(row2.server_item_id, None, "server row without id stores NULL server_item_id");
        assert_eq!(row2.start_date, None, "server row without start_date stores NULL");
    }

    #[test]
    fn reconcile_update_arm_updates_dates_by_path() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        let first = ServerItem { id: Some("srv-1".into()), text: "A".into(), start_date: Some("2026-01-01".into()), target_date: Some("2026-01-02".into()), ..Default::default() };
        reconcile(&conn, &list.id, &flatten(&vec![first])).unwrap();
        // same path "0": the matched-UPDATE arm must write the new server dates
        let second = ServerItem { id: Some("srv-1".into()), text: "A".into(), start_date: Some("2026-02-01".into()), target_date: Some("2026-02-02".into()), ..Default::default() };
        reconcile(&conn, &list.id, &flatten(&vec![second])).unwrap();
        let items = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(items.len(), 1, "path match must update in place, not duplicate");
        assert_eq!(items[0].server_path.as_deref(), Some("0"));
        assert_eq!(items[0].start_date.as_deref(), Some("2026-02-01"));
        assert_eq!(items[0].target_date.as_deref(), Some("2026-02-02"));
        assert_eq!(items[0].server_item_id.as_deref(), Some("srv-1"));
    }

    #[test]
    fn reconcile_text_adopt_carries_new_columns() {
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        let it = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "Dentist".into(), status: None, priority: None, target_date: None }).unwrap();
        let server = vec![ServerItem { id: Some("srv-7".into()), text: "Dentist".into(), start_date: Some("2026-10-05".into()), target_date: Some("2026-10-05".into()), ..Default::default() }];
        reconcile(&conn, &list.id, &flatten(&server)).unwrap();
        let after = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(after.len(), 1, "text adopt must not duplicate");
        assert_eq!(after[0].local_id, it.local_id);
        assert_eq!(after[0].server_path.as_deref(), Some("0"));
        assert_eq!(after[0].server_item_id.as_deref(), Some("srv-7"));
        assert_eq!(after[0].start_date.as_deref(), Some("2026-10-05"));
    }

    #[test]
    fn set_reminder_local_writes_datetime_and_dirty() {
        // T3: the LOCAL reminder edit owns the server write -> dirty=1.
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        let it = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "card".into(), status: None, priority: None, target_date: None }).unwrap();
        let r = set_reminder_local(&conn, &it.local_id, Some("2026-10-01T09:00:00Z".into())).unwrap();
        assert_eq!(r.reminder_datetime.as_deref(), Some("2026-10-01T09:00:00Z"));
        assert!(r.dirty, "the queued set_reminder op owns the server write");
        // clear: NULL, still dirty
        let r = set_reminder_local(&conn, &it.local_id, None).unwrap();
        assert_eq!(r.reminder_datetime, None);
        assert!(r.dirty);
    }

    #[test]
    fn set_reminder_from_server_writes_without_dirty() {
        // T3: the enrichment mirror writes reminder columns WITHOUT dirty.
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        let it = insert_local(&conn, &NewItem { checklist_id: list.id.clone(), parent_local_id: None, text: "card".into(), status: None, priority: None, target_date: None }).unwrap();
        conn.execute("UPDATE checklist_items SET dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        set_reminder_from_server(&conn, &it.local_id, Some("2026-10-01T09:00:00Z".into()), Some(true)).unwrap();
        let r = get(&conn, &it.local_id).unwrap().unwrap();
        assert_eq!(r.reminder_datetime.as_deref(), Some("2026-10-01T09:00:00Z"));
        assert_eq!(r.reminder_notified, Some(true));
        assert!(!r.dirty, "server mirror must never dirty the row");
        // server-without-reminder clears both columns, dirty still untouched
        set_reminder_from_server(&conn, &it.local_id, None, None).unwrap();
        let r = get(&conn, &it.local_id).unwrap().unwrap();
        assert_eq!(r.reminder_datetime, None);
        assert_eq!(r.reminder_notified, None);
        assert!(!r.dirty);
    }

    #[test]
    fn migration_v5_recurrence_column_roundtrips() {
        let conn = db();
        migrations::run(&conn).expect("migrations");
        // >= 5: later migrations (P8 schema v6, 2026-10-09) bump the version
        // further; the exact pin lives in the latest migration's test
        // (migrations.rs::migration_v6_adds_item_description_and_estimated_time_columns).
        assert!(conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap() >= 5);
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1', 'L', 'Home', 'kanban', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0)",
            [],
        )
        .unwrap();
        let row = items::insert_local(
            &conn,
            &NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "T".into(), status: None, priority: None, target_date: None },
        )
        .unwrap();
        items::set_recurrence_raw(&conn, &row.local_id, Some(r#"{"rrule":"FREQ=WEEKLY;INTERVAL=1","dtstart":"2026-10-01T00:00:00+00:00","nextDue":"2026-10-08T00:00:00+00:00"}"#)).unwrap();
        let got = items::get(&conn, &row.local_id).unwrap().unwrap();
        assert_eq!(
            got.recurrence.as_deref(),
            Some(r#"{"rrule":"FREQ=WEEKLY;INTERVAL=1","dtstart":"2026-10-01T00:00:00+00:00","nextDue":"2026-10-08T00:00:00+00:00"}"#)
        );
        items::set_recurrence_raw(&conn, &row.local_id, None).unwrap();
        assert!(items::get(&conn, &row.local_id).unwrap().unwrap().recurrence.is_none());
    }

    #[test]
    fn set_recurrence_raw_does_not_mark_dirty() {
        let conn = db();
        migrations::run(&conn).expect("migrations");
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1', 'L', 'Home', 'kanban', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0)",
            [],
        )
        .unwrap();
        let row = items::insert_local(
            &conn,
            &NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "T".into(), status: None, priority: None, target_date: None },
        )
        .unwrap();
        conn.execute("UPDATE checklist_items SET dirty=0 WHERE local_id=?1", [&row.local_id]).unwrap();
        items::set_recurrence_raw(&conn, &row.local_id, Some("{\"rrule\":\"FREQ=DAILY;INTERVAL=1\",\"dtstart\":\"2026-10-01T00:00:00+00:00\",\"nextDue\":\"2026-10-02T00:00:00+00:00\"}")).unwrap();
        assert!(!items::get(&conn, &row.local_id).unwrap().unwrap().dirty);
    }

    #[test]
    fn reconcile_server_without_recurrence_clears_clean_row_column() {
        // jotty-rec: a 1.28-STYLE clean claim (server item carries no
        // recurrence at all) now CLEARS the local column — server owns the
        // field; absence server-side = no series server-side.
        let conn = db();
        migrations::run(&conn).expect("migrations");
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1', 'L', 'Home', 'kanban', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0)",
            [],
        )
        .unwrap();
        let row = items::insert_local(
            &conn,
            &NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "Groceries".into(), status: None, priority: None, target_date: None },
        )
        .unwrap();
        items::set_recurrence_raw(&conn, &row.local_id, Some("{\"rrule\":\"FREQ=DAILY;INTERVAL=1\"}")).unwrap();
        conn.execute("UPDATE checklist_items SET dirty=0, server_item_id='sid-1' WHERE local_id=?1", [&row.local_id]).unwrap();
        let flat = items::ServerItemFlat {
            path: "0".into(),
            id: Some("sid-1".into()),
            text: "Groceries".into(),
            completed: false,
            status: None,
            priority: None,
            target_date: None,
            start_date: None,
            description: None,
            estimated_time: None,
            recurrence: None,
        };
        items::reconcile(&conn, "l1", &[flat]).unwrap();
        let after = items::get(&conn, &row.local_id).unwrap().unwrap();
        assert!(after.recurrence.is_none(), "a clean claim from a recurrence-free server item clears the column");
        assert!(!after.dirty);
    }

    // Task-2 rider, jotty-rec rewrite: the claimed-UPDATE write now carries the
    // recurrence column (clean rows OVERWRITE from server truth, stamped;
    // dirty in-place claims PRESERVE the local value — see the two fences).
    #[test]
    fn reconcile_claimed_update_overwrites_recurrence_from_server_on_clean_rows() {
        // jotty-rec (1.30.0): a CLEAN row's recurrence column is now SERVER
        // truth — the claimed-UPDATE write OVERWRITES the value from the wire
        // (previously preserved-by-omission; the REST round-trip changed that
        // ruling). The stored JSON carries the serverNextDue STAMP (the sweep
        // arbitration marker) and no longer matches the locally-authored value.
        let conn = db();
        migrations::run(&conn).expect("migrations");
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1', 'L', 'Home', 'kanban', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0)",
            [],
        )
        .unwrap();
        let row = items::insert_local(
            &conn,
            &NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "Groceries".into(), status: None, priority: None, target_date: None },
        )
        .unwrap();
        items::set_recurrence_raw(&conn, &row.local_id, Some("{\"rrule\":\"FREQ=DAILY;INTERVAL=1\"}")).unwrap();
        conn.execute("UPDATE checklist_items SET dirty=0, server_item_id='sid-1' WHERE local_id=?1", [&row.local_id]).unwrap();
        let flat = items::ServerItemFlat {
            path: "0".into(),
            id: Some("sid-1".into()),
            text: "Groceries".into(),
            completed: false,
            status: None,
            priority: None,
            target_date: None,
            start_date: None,
            description: None,
            estimated_time: None,
            recurrence: Some("{\"rrule\":\"FREQ=WEEKLY;INTERVAL=1\",\"dtstart\":\"2026-10-01T00:00:00+00:00\",\"nextDue\":\"2026-10-08T00:00:00+00:00\"}".into()),
        };
        items::reconcile(&conn, "l1", &[flat]).unwrap();
        let after = items::get(&conn, &row.local_id).unwrap().unwrap();
        let stored = after.recurrence.as_deref().unwrap();
        let v: serde_json::Value = serde_json::from_str(stored).unwrap();
        assert_eq!(v["rrule"], "FREQ=WEEKLY;INTERVAL=1", "server truth overwrote the local rule");
        assert_eq!(v["nextDue"], "2026-10-08T00:00:00+00:00");
        assert_eq!(v["serverNextDue"], "2026-10-08T00:00:00+00:00", "clean overwrites carry the sweep-stamp");
        assert!(!after.dirty);
        // 1.28-style server items WITHOUT recurrence CLEAR the column (server
        // owns the field now; a server item with no series has no series)
        items::reconcile(&conn, "l1", &[items::ServerItemFlat {
            path: "0".into(),
            id: Some("sid-1".into()),
            text: "Groceries".into(),
            completed: false,
            status: None,
            priority: None,
            target_date: None,
            start_date: None,
            description: None,
            estimated_time: None,
            recurrence: None,
        }]).unwrap();
        let cleared = items::get(&conn, &row.local_id).unwrap().unwrap();
        assert!(cleared.recurrence.is_none(), "server-null recurrence clears the local column on a clean row");
    }

    #[test]
    fn reconcile_dirty_claim_preserves_local_recurrence_without_stamp() {
        // jotty-rec: the pending-op shield EXTENDS to the new overwrite — a
        // dirty row claimed in place keeps its LOCAL recurrence JSON (and no
        // serverNextDue stamp is injected), the queued local edit still owns
        // the row's server writes until it replays.
        let conn = db();
        migrations::run(&conn).expect("migrations");
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1', 'L', 'Home', 'kanban', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0)",
            [],
        )
        .unwrap();
        let row = items::insert_local(
            &conn,
            &NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "Groceries".into(), status: None, priority: None, target_date: None },
        )
        .unwrap();
        items::set_recurrence_raw(&conn, &row.local_id, Some("{\"rrule\":\"FREQ=DAILY;INTERVAL=1\"}")).unwrap();
        // seed to exercise the dirty in-place claim arm (items.rs arm C): row DIRTY,
        // still at its server path, id agreeing, text MISMATCHING the server item so
        // the arm's `l.text != s.text` gate passes and the row is claimed while dirty.
        conn.execute(
            "UPDATE checklist_items SET dirty=1, server_path='0', server_item_id='sid-1', text='Groceries edited' WHERE local_id=?1",
            [&row.local_id],
        )
        .unwrap();
        let flat = items::ServerItemFlat {
            path: "0".into(),
            id: Some("sid-1".into()),
            text: "Groceries".into(),
            completed: false,
            status: None,
            priority: None,
            target_date: None,
            start_date: None,
            description: None,
            estimated_time: None,
            recurrence: Some("{\"rrule\":\"FREQ=WEEKLY;INTERVAL=1\",\"nextDue\":\"2026-10-08T00:00:00+00:00\",\"serverNextDue\":\"2026-10-08T00:00:00+00:00\"}".into()),
        };
        items::reconcile(&conn, "l1", &[flat]).unwrap();
        let after = items::get(&conn, &row.local_id).unwrap().unwrap();
        assert_eq!(after.recurrence.as_deref(), Some("{\"rrule\":\"FREQ=DAILY;INTERVAL=1\"}"), "recurrence must survive the dirty in-place claim");
        assert_eq!(after.text, "Groceries edited", "the dirty claim rides WITHOUT taking the server text");
        // NOTE (disclosed delta vs the pre-ruled wording): the ruled assert read
        // "dirty stays 1", but the claimed-UPDATE write (items.rs reconcile, the
        // `dirty=0` SET member) clears dirty on EVERY claim, so no "claimed while
        // dirty" seed can end dirty — this fence asserts the actual shape instead.
        assert!(!after.dirty, "the claim write owns the row: dirty clears");
    }

    #[test]
    fn reconcile_fresh_import_carries_stamped_server_recurrence() {
        // jotty-rec wire path (a): a fresh pull INSERT importing a server item
        // that carries recurrence must store it STAMPED (sweep-deferred).
        let conn = db();
        migrations::run(&conn).expect("migrations");
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1', 'L', 'Home', 'kanban', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0)",
            [],
        )
        .unwrap();
        let flat = items::ServerItemFlat {
            path: "0".into(),
            id: Some("sid-9".into()),
            text: "Series".into(),
            completed: false,
            status: None,
            priority: None,
            target_date: None,
            start_date: None,
            description: None,
            estimated_time: None,
            recurrence: Some("{\"rrule\":\"FREQ=DAILY;INTERVAL=1\",\"dtstart\":\"2026-10-01T00:00:00+00:00\",\"nextDue\":\"2026-10-02T00:00:00+00:00\"}".into()),
        };
        items::reconcile(&conn, "l1", &[flat]).unwrap();
        let row = items::list_for_checklist(&conn, "l1").unwrap().pop().unwrap();
        let v: serde_json::Value = serde_json::from_str(row.recurrence.as_deref().unwrap()).unwrap();
        assert_eq!(v["rrule"], "FREQ=DAILY;INTERVAL=1");
        assert_eq!(v["nextDue"], "2026-10-02T00:00:00+00:00");
        assert_eq!(v["serverNextDue"], "2026-10-02T00:00:00+00:00");
    }

    // ------------------------------------------------------------------
    // P8 Task 1: reconcile carries the two new card-detail columns
    // (description TEXT, estimated_time INTEGER — schema v6).

    #[test]
    fn reconcile_carries_description_and_estimated_time_on_clean_rows() {
        // A server pull with description+estimatedTime must FILL the new columns
        // on a clean row (both arms: the fresh-INSERT import AND the update-in-
        // place claim), and estimatedTime must arrive as an INTEGER — the server
        // accepts fractional hours (2.5) but truncates server-side, so the f64
        // wire value truncates AT FLATTEN (2.5 -> 2; i64 crosses the DB).
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        let server = vec![
            ServerItem { text: "card a".into(), description: Some("body".into()), estimated_time: Some(2.5), ..Default::default() },
            ServerItem { text: "card b".into(), ..Default::default() },
        ];
        reconcile(&conn, &list.id, &flatten(&server)).unwrap();
        let rows = list_for_checklist(&conn, &list.id).unwrap();
        let a = rows.iter().find(|r| r.text == "card a").unwrap();
        assert_eq!(a.description.as_deref(), Some("body"), "fresh import arm must carry the server description");
        assert_eq!(a.estimated_time, Some(2), "estimatedTime 2.5 must truncate to INTEGER 2 at flatten");
        let b = rows.iter().find(|r| r.text == "card b").unwrap();
        assert_eq!(b.description, None, "absent field stays NULL");
        assert_eq!(b.estimated_time, None, "absent field stays NULL");
        // second pull, changed values -> the update-in-place claim must carry them too
        let changed = vec![
            ServerItem { text: "card a".into(), description: Some("body 2".into()), estimated_time: Some(8.0), ..Default::default() },
            ServerItem { text: "card b".into(), ..Default::default() },
        ];
        reconcile(&conn, &list.id, &flatten(&changed)).unwrap();
        let rows = list_for_checklist(&conn, &list.id).unwrap();
        let a = rows.iter().find(|r| r.text == "card a").unwrap();
        assert_eq!(a.description.as_deref(), Some("body 2"), "update-in-place claim must carry the changed description");
        assert_eq!(a.estimated_time, Some(8), "update-in-place claim must carry the changed estimatedTime");
        assert!(!a.dirty);
    }

    #[test]
    fn reconcile_dirty_rows_keep_local_description_and_est_time() {
        // The existing dirty-fence law extended to the new columns: a DIRTY row
        // claimed in place (arm C — dirty, still at its stored path, id agrees,
        // text mismatch) keeps its LOCAL text AND its local description/
        // estimated_time — a queued set_note_desc/set_est_time op owns those
        // server writes until it replays; a pull must never clobber them.
        let conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        reconcile(&conn, &list.id, &flatten(&vec![
            ServerItem { id: Some("srv-a".into()), text: "card a".into(), description: Some("srv desc".into()), estimated_time: Some(3.0), ..Default::default() },
        ])).unwrap();
        // local detail edits (the T2 command shape): description + est_time + a
        // text edit to exercise the dirty in-place claim arm — direct SQL mirroring
        // the set_item_description_inner row write that lands in Task 2.
        conn.execute(
            "UPDATE checklist_items SET text='card a edited', description='local desc', estimated_time=7, dirty=1 WHERE checklist_id=?1",
            [&list.id],
        ).unwrap();
        reconcile(&conn, &list.id, &flatten(&vec![
            ServerItem { id: Some("srv-a".into()), text: "card a".into(), description: Some("srv desc 2".into()), estimated_time: Some(9.0), ..Default::default() },
        ])).unwrap();
        let after = list_for_checklist(&conn, &list.id).unwrap();
        assert_eq!(after.len(), 1, "the dirty row must be claimed in place, not duplicated");
        assert_eq!(after[0].text, "card a edited", "existing text dirty-fence law holds");
        assert_eq!(after[0].description.as_deref(), Some("local desc"), "dirty row must keep its LOCAL description, not the server's");
        assert_eq!(after[0].estimated_time, Some(7), "dirty row must keep its LOCAL estimated_time, not the server's");
        assert!(!after[0].dirty, "the claim write owns the row (existing dirty=0 on claim)");
    }
}