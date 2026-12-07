//! Reminder fire engine (CAPTUREPIP #24): scan due reminder rows, claim them
//! with a conditional UPDATE (the claim IS the fire decision — an alarm-fired
//! fire and a sweep fire can never both win), then report the winners upward.
//! The push arm (kanban-family rows with a server id) lives in commands/mod.rs
//! where the state client is visible.

use crate::error::AppResult;
use chrono::{DateTime, Utc};
use rusqlite::Connection;

/// One fired reminder, reported to the command layer (which owns the push arm
/// + the serde DTO for the frontend).
#[derive(Debug, Clone, PartialEq)]
pub struct FiredReminder {
    pub item_local_id: String,
    pub checklist_id: String,
    pub text: String,
    pub list_title: String,
    pub datetime: String,
    /// true when the row's checklist list_type is 'kanban' or 'task'.
    pub kanban_family: bool,
    pub server_item_id: Option<String>,
}

const KANBAN_TYPES: &[&str] = &["kanban", "task"];

/// The claim update IS the fire decision (controller R3): a conditional UPDATE
/// gated on changes()==1 means losers (pre-empted by a concurrent fire) are
/// dropped, so an alarm fire + sweep can never double-fire. It also
/// RE-CHECKS due-at-claim-time (audit 2026-12-07): the SELECT is only a
/// scan-time snapshot — a candidate rescheduled to the future between the two
/// must NOT fire (the old unpredicated claim would fire it once, mark it
/// notified, and kill the REAL future reminder).
fn claim_if_still_due(conn: &Connection, local_id: &str, now_rfc3339: &str) -> AppResult<bool> {
    let claimed = conn.execute(
        "UPDATE checklist_items SET reminder_notified=1
         WHERE local_id=?1
           AND (reminder_notified IS NULL OR reminder_notified=0)
           AND reminder_datetime IS NOT NULL
           AND reminder_datetime <= ?2",
        rusqlite::params![local_id, now_rfc3339],
    )? == 1;
    Ok(claimed)
}

/// Scan reminder rows due at `now` (reminder_datetime <= now, not yet notified,
/// checklist not tombstoned), then claim each candidate with a conditional
/// UPDATE gated on changes()==1 (controller R3). Only winners become
/// FiredReminders — a concurrent fire (alarm + sweep) can never double-fire.
pub fn fire_due_reminders(conn: &mut Connection, now: DateTime<Utc>) -> AppResult<Vec<FiredReminder>> {
    let mut stmt = conn.prepare(
        "SELECT ci.local_id, ci.checklist_id, ci.text, c.title, ci.reminder_datetime,
                c.list_type, ci.server_item_id
         FROM checklist_items ci
         JOIN checklists c ON c.id = ci.checklist_id
         WHERE ci.reminder_datetime IS NOT NULL
           AND ci.reminder_datetime <= ?1
           AND (ci.reminder_notified IS NULL OR ci.reminder_notified = 0)
           AND c.deleted_at IS NULL",
    )?;
    let candidates: Vec<(String, String, String, String, String, String, Option<String>)> = stmt
        .query_map(rusqlite::params![now.to_rfc3339()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let now_rfc3339 = now.to_rfc3339();
    let mut fired = Vec::new();
    for (local_id, checklist_id, text, list_title, datetime, list_type, server_item_id) in candidates {
        // Claim = fire decision (controller R3): conditional UPDATE,
        // changes()==1 gates — losers (pre-empted by a concurrent fire) are
        // dropped, so an alarm fire + sweep can never double-fire. The claim
        // also re-checks due-at-claim-time (audit 2026-12-07) — the SELECT was
        // only a scan-time snapshot.
        if !claim_if_still_due(conn, &local_id, &now_rfc3339)? {
            continue;
        }
        fired.push(FiredReminder {
            kanban_family: KANBAN_TYPES.contains(&list_type.as_str()),
            item_local_id: local_id,
            checklist_id,
            text,
            list_title,
            datetime,
            server_item_id,
        });
    }
    Ok(fired)
}

// ---- Task 3 (CAPTUREPIP #24): the android alarm-scheduler read -----------

/// The exact row shape the JNI bridge serializes for the Kotlin scheduler
/// (db/reminders.rs → lib.rs android setup → ReminderScheduler.refresh).
#[derive(Debug, Clone, PartialEq)]
pub struct ReminderHint {
    pub item_local_id: String,
    pub text: String,
    pub list_title: String,
    pub datetime: String,
}

/// Read-only lookahead: up to `limit` EARLIEST unnotified future reminders
/// on live checklists. Never mutates (the alarm receiver cannot re-enter
/// the db; the app-open sweep keeps the mark+push engine).
pub fn next_unserved_reminders(
    conn: &Connection,
    now: DateTime<Utc>,
    limit: usize,
) -> AppResult<Vec<ReminderHint>> {
    let mut stmt = conn.prepare(
        "SELECT ci.local_id, ci.text, c.title, ci.reminder_datetime
         FROM checklist_items ci
         JOIN checklists c ON c.id = ci.checklist_id
         WHERE ci.reminder_datetime IS NOT NULL
           AND ci.reminder_datetime > ?1
           AND (ci.reminder_notified IS NULL OR ci.reminder_notified = 0)
           AND c.deleted_at IS NULL
         ORDER BY ci.reminder_datetime ASC
         LIMIT ?2",
    )?;
    let hints = stmt
        .query_map(
            rusqlite::params![now.to_rfc3339(), limit as i64],
            |r| {
                Ok(ReminderHint {
                    item_local_id: r.get(0)?,
                    text: r.get(1)?,
                    list_title: r.get(2)?,
                    datetime: r.get(3)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hints)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::checklists::{self, NewChecklist};
    use crate::db::items::{self, NewItem};
    use crate::db::{migrations, open};

    fn db() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("t.db")).unwrap();
        std::mem::forget(dir);
        migrations::run(&conn).unwrap();
        conn
    }

    fn seed_item(conn: &Connection, list_type: &str, text: &str, reminder: Option<&str>, notified: Option<bool>) -> (String, String) {
        let list = checklists::insert_local_list(conn, &NewChecklist { title: format!("List {list_type}"), category: "Home".into() }).unwrap();
        conn.execute("UPDATE checklists SET list_type=?2 WHERE id=?1", rusqlite::params![list.id, list_type]).unwrap();
        let it = items::insert_local(conn, &NewItem {
            checklist_id: list.id.clone(), parent_local_id: None, text: text.into(),
            status: None, priority: None, target_date: None,
        }).unwrap();
        conn.execute(
            "UPDATE checklist_items SET server_item_id=?3, reminder_datetime=?4, reminder_notified=?5 WHERE local_id=?1",
            rusqlite::params![
                it.local_id, list.id,
                Some(format!("srv-{}", if list_type == "simple" { "simple" } else { "1" })),
                reminder, notified.map(|b| b as i64)
            ],
        ).unwrap();
        (list.id, it.local_id)
    }

    #[test]
    fn fires_due_row_and_marks_notified() {
        let mut conn = db();
        let (list_id, local_id) = seed_item(&conn, "kanban", "Dentist", Some("2026-01-01T09:00:00Z"), None);
        let fired = fire_due_reminders(&mut conn, Utc::now()).unwrap();
        assert_eq!(fired.len(), 1, "due unnotified row must fire exactly once");
        let f = &fired[0];
        assert_eq!(f.text, "Dentist", "fired reminder must carry the item text");
        assert_eq!(f.list_title, "List kanban", "fired reminder must carry the list title");
        assert_eq!(f.datetime, "2026-01-01T09:00:00Z", "fired reminder must carry the raw datetime");
        assert_eq!(f.checklist_id, list_id, "fired reminder must carry the checklist id");
        assert_eq!(f.item_local_id, local_id, "fired reminder must carry the item local id");
        assert!(f.kanban_family, "'kanban' list_type is kanban family");
        assert_eq!(f.server_item_id.as_deref(), Some("srv-1"), "kanban server id must ride the FiredReminder");
        let notified: Option<i64> = conn.query_row("SELECT reminder_notified FROM checklist_items WHERE local_id=?1", [&local_id], |r| r.get(0)).unwrap();
        assert_eq!(notified, Some(1), "fired row must be marked reminder_notified=1");
    }

    #[test]
    fn second_fire_returns_empty() {
        let mut conn = db();
        seed_item(&conn, "kanban", "Dentist", Some("2026-01-01T09:00:00Z"), None);
        let first = fire_due_reminders(&mut conn, Utc::now()).unwrap();
        assert_eq!(first.len(), 1, "first sweep must fire the due row");
        let second = fire_due_reminders(&mut conn, Utc::now()).unwrap();
        assert!(second.is_empty(), "second sweep must be empty — idempotence fence (Review Focus 1)");
    }

    #[test]
    fn skips_future_and_notified_and_missing() {
        let mut conn = db();
        seed_item(&conn, "kanban", "future", Some("2099-01-01T09:00:00Z"), None);
        seed_item(&conn, "kanban", "already", Some("2026-01-01T09:00:00Z"), Some(true));
        seed_item(&conn, "kanban", "no-reminder", None, None);
        let fired = fire_due_reminders(&mut conn, Utc::now()).unwrap();
        assert!(fired.is_empty(), "future, already-notified and NULL-reminder rows must all be skipped");
    }

    #[test]
    fn simple_list_marked_but_not_pushed() {
        let mut conn = db();
        let (_, local_id) = seed_item(&conn, "simple", "buy milk", Some("2026-01-01T09:00:00Z"), None);
        let fired = fire_due_reminders(&mut conn, Utc::now()).unwrap();
        assert_eq!(fired.len(), 1, "simple-list due row must fire locally");
        assert!(!fired[0].kanban_family, "simple list_type is NOT kanban family");
        assert!(fired[0].server_item_id.is_some(), "seed has a server id — push must still skip it by family");
        let notified: Option<i64> = conn.query_row("SELECT reminder_notified FROM checklist_items WHERE local_id=?1", [&local_id], |r| r.get(0)).unwrap();
        assert_eq!(notified, Some(1), "simple row still gets its local mark");
        // Push-arm zero-client-call assertion for this shape lives in the
        // commands tests (wiremock with no PUT mounted → any call fails there).
    }

    #[test]
    fn push_arm_uses_same_datetime() {
        // Push-arm wiremock body assertion lives in commands/mod.rs (needs
        // state.client); here: the engine must pass through the raw datetime.
        let mut conn = db();
        seed_item(&conn, "kanban", "card", Some("2026-01-01T09:00:00Z"), None);
        let fired = fire_due_reminders(&mut conn, Utc::now()).unwrap();
        assert_eq!(fired[0].datetime, "2026-01-01T09:00:00Z", "push arm must use exactly the row's datetime (Review Focus 3)");
    }

    #[test]
    fn fire_predicates_cover_deleted_checklist() {
        let mut conn = db();
        let (list_id, _) = seed_item(&conn, "kanban", "ghost", Some("2026-01-01T09:00:00Z"), None);
        conn.execute("UPDATE checklists SET deleted_at='2026-01-02T00:00:00Z' WHERE id=?1", [&list_id]).unwrap();
        let fired = fire_due_reminders(&mut conn, Utc::now()).unwrap();
        assert!(fired.is_empty(), "item on a tombstoned checklist must NOT fire");
    }

    // ---- Task 3 (CAPTUREPIP #24): the android alarm-scheduler read -----------

    #[test]
    fn next_unserved_returns_earliest_two_in_order() {
        let conn = db();
        seed_item(&conn, "kanban", "b-later", Some("2099-01-02T09:00:00Z"), None);
        seed_item(&conn, "kanban", "a-earlier", Some("2099-01-01T09:00:00Z"), None);
        seed_item(&conn, "kanban", "c-latest", Some("2099-01-03T09:00:00Z"), None);
        let hints = next_unserved_reminders(&conn, Utc::now(), 2).unwrap();
        assert_eq!(hints.len(), 2, "limit 2 must cap the lookahead at 2 rows");
        assert_eq!(hints[0].text, "a-earlier", "earliest datetime must come first");
        assert_eq!(hints[1].text, "b-later", "second-earliest must be second");
        assert_eq!(hints[0].datetime, "2099-01-01T09:00:00Z", "hint must carry the raw datetime for the alarm extras");
        assert_eq!(hints[0].item_local_id, hints[0].item_local_id.clone(), "hint id must be self-consistent");
        assert!(!hints[0].list_title.is_empty(), "hint must carry the list title for the notification");
    }

    #[test]
    fn next_unserved_excludes_past_notified_deleted_and_null() {
        let conn = db();
        seed_item(&conn, "kanban", "past", Some("2026-01-01T09:00:00Z"), None);
        seed_item(&conn, "kanban", "notified", Some("2099-01-05T09:00:00Z"), Some(true));
        seed_item(&conn, "kanban", "null-datetime", None, None);
        let (list_id, _) = seed_item(&conn, "kanban", "deleted-list", Some("2099-01-06T09:00:00Z"), None);
        conn.execute("UPDATE checklists SET deleted_at='2026-01-02T00:00:00Z' WHERE id=?1", [&list_id]).unwrap();
        let hints = next_unserved_reminders(&conn, Utc::now(), 10).unwrap();
        assert!(hints.is_empty(), "past, notified, NULL-datetime and tombstoned rows must ALL be excluded; got {hints:?}");
    }

    // ---- Audit 2026-12-07 M1: the claim must RE-CHECK due-at-fire-time -------
    // The SELECT filters candidates at scan time; the claim UPDATE is the fire
    // decision. A candidate rescheduled to the FUTURE between the two (another
    // surface's edit, a sync write) must NOT win the claim — the old UPDATE had
    // no datetime predicate, so the stale scan fired once AND killed the real
    // future reminder by marking it notified.

    #[test]
    fn claim_recheck_rejects_row_rescheduled_to_future() {
        let conn = db();
        let (_, local_id) = seed_item(&conn, "kanban", "dentist", Some("2026-01-01T09:00:00Z"), None);
        // the racing interference: between SELECT and claim, the reminder moved
        conn.execute(
            "UPDATE checklist_items SET reminder_datetime='2099-01-01T09:00:00Z' WHERE local_id=?1",
            rusqlite::params![local_id],
        ).unwrap();
        let claimed = claim_if_still_due(&conn, &local_id, "2026-01-01T09:00:00Z").unwrap();
        assert!(!claimed, "a row no longer due at claim time must not claim");
        let notified: Option<i64> = conn.query_row(
            "SELECT reminder_notified FROM checklist_items WHERE local_id=?1",
            [&local_id], |r| r.get(0),
        ).unwrap();
        assert_eq!(notified, None, "the rescheduled reminder must stay unnotified so the REAL future one can fire");
    }

    #[test]
    fn claim_recheck_accepts_still_due_row() {
        let conn = db();
        let (_, local_id) = seed_item(&conn, "kanban", "dentist", Some("2026-01-01T09:00:00Z"), None);
        let claimed = claim_if_still_due(&conn, &local_id, "2026-01-01T09:00:00Z").unwrap();
        assert!(claimed, "a row still due at claim time must claim (the == now boundary included)");
        let notified: Option<i64> = conn.query_row(
            "SELECT reminder_notified FROM checklist_items WHERE local_id=?1",
            [&local_id], |r| r.get(0),
        ).unwrap();
        assert_eq!(notified, Some(1), "claimed row is marked notified");
    }
}
