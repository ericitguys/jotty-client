use crate::error::AppResult;
use crate::jotty::models::ServerNote;
use chrono::Utc;
use rusqlite::Connection;
use rusqlite::OptionalExtension;

#[derive(Debug, Clone, PartialEq)]
pub struct NoteRow {
    pub id: String,
    pub title: String,
    pub content: String,
    pub category: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub deleted_at: Option<String>,
    pub dirty: bool,
    pub audio_path: Option<String>,
    pub audio_duration_secs: Option<f64>,
    pub server_shadow: Option<String>,
    pub dirty_epoch: i64,
}

#[derive(Debug, Clone)]
pub struct NewNote {
    pub title: String,
    pub content: String,
    pub category: String,
}

#[derive(Debug, Clone, Default)]
pub struct NotePatch {
    pub title: Option<String>,
    pub content: Option<String>,
    pub category: Option<String>,
}

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn fts_refresh(conn: &Connection, id: &str) -> AppResult<()> {
    conn.execute("DELETE FROM notes_fts WHERE id=?1", [id])?;
    conn.execute(
        "INSERT INTO notes_fts(id, title, content)
         SELECT id, title, content FROM notes WHERE id=?1",
        [id],
    )?;
    Ok(())
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<NoteRow> {
    Ok(NoteRow {
        id: r.get(0)?,
        title: r.get(1)?,
        content: r.get(2)?,
        category: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
        deleted_at: r.get(6)?,
        dirty: r.get::<_, i64>(7)? != 0,
        audio_path: r.get(8)?,
        audio_duration_secs: r.get(9)?,
        server_shadow: r.get(10)?,
        dirty_epoch: r.get(11)?,
    })
}

const COLS: &str = "id, title, content, category, created_at, updated_at, deleted_at, dirty, audio_path, audio_duration_secs, server_shadow, dirty_epoch";

/// RFC3339-safe LWW compare (2026-12-12 audit leaf-P MEDIUM): the metadata
/// gates compared RAW strings, so `…+00:00` vs `…Z` / precision variants
/// misordered. Parse both sides as instants; fall back to the raw string
/// comparison only when a side does not parse. `local=None` = no local wall
/// knowledge → server metadata applies.
pub(crate) fn local_stamp_not_older(local: Option<&str>, server: &str) -> bool {
    let parse = |s: &str| s.parse::<chrono::DateTime<chrono::FixedOffset>>().ok();
    match (local, parse(server)) {
        (Some(l), Some(s)) => match parse(l) {
            Some(li) => li >= s,
            None => l >= server,
        },
        (Some(l), None) => l >= server,
        (None, _) => false,
    }
}

/// keep-server conflict resolution (2026-12-12 audit leaf-P HIGH): the old
/// path marked the op done but left `dirty=1`, so the pull's dirty-shield
/// blocked the very server truth the user chose. `dirty=0, updated_at=NULL`
/// means "no local edit, no local wall knowledge": every LWW gate lets the
/// server's metadata through and content divergence truth-wins regardless.
pub fn clear_local_edit(conn: &Connection, id: &str) -> AppResult<()> {
    conn.execute("UPDATE notes SET dirty=0, updated_at=NULL WHERE id=?1", [id])?;
    Ok(())
}

/// The preflight YIELD path (closure-round fix B1): the server moved past the
/// op's captured edit clock, but "server is master" does not mean "throw away
/// every field the user touched". The 3-way merge runs here with the dirty
/// shield OFF (the shield is bypassed deliberately — this row is about to be
/// handed to the server) and fields the server NEVER touched survive: local
/// title edit + server content move = title kept (re-armed as dirty for the
/// next push), server content adopted. Fields the server moved AND the edit
/// changed (both-moved) surface as a conflict exactly like the pull's 3-way.
/// Returns true when the row changed.
pub fn merge_yielded_server_note(conn: &Connection, n: &crate::jotty::models::ServerNote) -> AppResult<bool> {
    let row = match get(conn, &n.id)? {
        Some(r) => r,
        None => return Ok(false),
        None => return Ok(false),
    };
    let base = row
        .server_shadow
        .as_deref()
        .and_then(parse_note_shadow)
        .unwrap_or_else(|| note_shadow_from_row(&row, row.updated_at.as_deref().unwrap_or(""), 0));

    let title_merge = merge_string_field(&base.title, &row.title, &n.title);
    let cat_merge = merge_string_field(&base.category, &row.category, &n.category);
    let content_merge = merge_content_field(base.content.as_deref(), &row.content, n.content.as_deref());

    if title_merge == FieldMerge::Conflict
        || cat_merge == FieldMerge::Conflict
        || content_merge == FieldMerge::Conflict
    {
        surface_note_conflict(conn, &n.id, &base, &row, n)?;
        // the surviving local intent needs a fresh carrier even here: keep the
        // row dirty (nothing adopted) so the conflict UI owns it.
        return Ok(false);
    }

    // (computed BEFORE the match arms move the FieldMerge variants)
    let surviving_edit = (matches!(title_merge, FieldMerge::Keep) && row.title != base.title)
        || (matches!(cat_merge, FieldMerge::Keep) && row.category != base.category)
        || (matches!(content_merge, FieldMerge::Keep)
            && !content_equal_for_pull(&row.content, base.content.as_deref().unwrap_or("")));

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
    let new_content = match content_merge {
        FieldMerge::Adopt(v) => Some(v),
        FieldMerge::Keep => Some(row.content.clone()),
        FieldMerge::Conflict => unreachable!(),
    };

    let merged_content = new_content.unwrap_or_else(|| row.content.clone());

    let shadow = note_shadow_from_server(n, row.dirty_epoch);
    // No field truly moved (only trailing-trim-normalized diffs) → the server
    // bytes are the SAME row post-normalization: adopt them verbatim (the
    // pre-L2 rule-4 behavior: the client stores the server's normalized bytes,
    // incl. the server's trailing trim) + stamps + shadow.
    if new_title == row.title
        && new_category == row.category
        && content_equal_for_pull(&merged_content, &row.content)
    {
        conn.execute(
            "UPDATE notes SET title=?2, content=?3, category=?4, created_at=?5, updated_at=?6, server_shadow=?7, dirty=0, deleted_at=NULL WHERE id=?1",
            rusqlite::params![n.id, n.title, n.content.clone().unwrap_or_else(|| row.content.clone()), n.category, n.created_at, n.updated_at, note_shadow_json(&shadow)],
        )?;
        fts_refresh(conn, &n.id)?;
        return Ok(false);
    }

    let shadow = note_shadow_from_server(n, row.dirty_epoch);
    let epoch = row.dirty_epoch;
    conn.execute(
        "UPDATE notes SET title=?2, content=?3, category=?4, created_at=?5, updated_at=?6, server_shadow=?7, dirty=?8, dirty_epoch=?9, deleted_at=NULL WHERE id=?1",
        rusqlite::params![
            n.id,
            new_title,
            merged_content,
            new_category,
            n.created_at,
            n.updated_at,
            note_shadow_json(&shadow),
            if surviving_edit { 1 } else { 0 },
            if surviving_edit { epoch + 1 } else { epoch },
        ],
    )?;
    fts_refresh(conn, &n.id)?;
    if surviving_edit {
        // re-arm the surviving field as a fresh queued update (its payload is the
        // POST-merge row bytes: the server already carries the adopted fields, the
        // next guard cycle replays this op only if the server has not moved since).
        crate::db::outbox::enqueue(
            conn,
            "update",
            "note",
            &n.id,
            &serde_json::json!({
                "id": n.id,
                "title": new_title,
                "content": merged_content,
                "category": new_category,
                "yieldSurvivor": true,
            }),
        )?;
    }
    Ok(surviving_edit || new_title != row.title || new_category != row.category ||
        !content_equal_for_pull(&merged_content, &row.content))
}

pub fn upsert_from_server(conn: &Connection, n: &ServerNote) -> AppResult<bool> {
    let existing = get(conn, &n.id)?;
    if let Some(row) = existing {
        // A local row that has never been synced (shadow NULL) and is dirty is
        // a local insert: shield it from a server row with the same id. A clean
        // never-synced row adopts server truth (pre-L2 rows or a delete-resurrect).
        if row.server_shadow.is_none() && row.dirty_epoch > 0 {
            return Ok(false);
        }

        let base = row
            .server_shadow
            .as_deref()
            .and_then(parse_note_shadow)
            .unwrap_or_else(|| note_shadow_from_row(&row, row.updated_at.as_deref().unwrap_or(""), 0));
        let ack_epoch = base.ack_epoch;
        // Dirty rows are shielded from server pulls: their queued local edits own
        // the row until they replay and ack a new shadow.
        if row.dirty_epoch > ack_epoch {
            return Ok(false);
        }

        let title_merge = merge_string_field(&base.title, &row.title, &n.title);
        let cat_merge = merge_string_field(&base.category, &row.category, &n.category);
        let content_merge = merge_content_field(base.content.as_deref(), &row.content, n.content.as_deref());

        if title_merge == FieldMerge::Conflict
            || cat_merge == FieldMerge::Conflict
            || content_merge == FieldMerge::Conflict
        {
            surface_note_conflict(conn, &n.id, &base, &row, n)?;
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
        let new_content = match content_merge {
            FieldMerge::Adopt(v) => Some(v),
            FieldMerge::Keep => Some(row.content.clone()),
            FieldMerge::Conflict => unreachable!(),
        };

        let any_field_moved = new_title != row.title
            || new_category != row.category
            || new_content.as_deref().map(|c| !content_equal_for_pull(c, &row.content)).unwrap_or(false);

        if !any_field_moved {
            // No field movement. Metadata-only churn skip using instant LWW.
            if local_stamp_not_older(row.updated_at.as_deref(), &n.updated_at) {
                return Ok(false);
            }
            let shadow = note_shadow_from_server(n, row.dirty_epoch);
            conn.execute(
                "UPDATE notes SET title=?2, category=?3, created_at=?4, updated_at=?5, server_shadow=?6, dirty=0, deleted_at=NULL WHERE id=?1",
                rusqlite::params![n.id, new_title, new_category, n.created_at, n.updated_at, note_shadow_json(&shadow)],
            )?;
            fts_refresh(conn, &n.id)?;
            return Ok(true);
        }

        let merged_content = new_content.unwrap_or_else(|| row.content.clone());
        let shadow = note_shadow_from_server(n, row.dirty_epoch);
        conn.execute(
            "UPDATE notes SET title=?2, content=?3, category=?4, created_at=?5, updated_at=?6, server_shadow=?7, dirty=0, deleted_at=NULL WHERE id=?1",
            rusqlite::params![
                n.id,
                new_title,
                merged_content,
                new_category,
                n.created_at,
                n.updated_at,
                note_shadow_json(&shadow)
            ],
        )?;
        fts_refresh(conn, &n.id)?;
        return Ok(true);
    }

    // Brand-new server row: adopt verbatim and stamp its first shadow.
    let shadow = note_shadow_from_server(n, 0);
    conn.execute(
        "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty, server_shadow, dirty_epoch) VALUES (?1,?2,?3,?4,?5,?6,0,?7,0)",
        rusqlite::params![
            n.id,
            n.title,
            n.content.clone().unwrap_or_default(),
            n.category,
            n.created_at,
            n.updated_at,
            note_shadow_json(&shadow)
        ],
    )?;
    fts_refresh(conn, &n.id)?;
    Ok(true)
}

/// Pull-equality normalize: the server trims trailing newlines/whitespace on
/// every write, so a trailing-only difference is the SAME note (converged).
/// ZWSP spacer markers (U+200B) are CONTENT — the predicate matches ASCII
/// whitespace only, so markers never get normalized away.
pub(crate) fn content_equal_for_pull(local: &str, server: &str) -> bool {
    let end = |c: char| matches!(c, '\n' | '\r' | ' ' | '\t');
    local.trim_end_matches(end) == server.trim_end_matches(end)
}

fn normalize_content_for_shadow(s: &str) -> String {
    let end = |c: char| matches!(c, '\n' | '\r' | ' ' | '\t');
    s.trim_end_matches(end).to_string()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct NoteShadow {
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    category: String,
    updated_at: String,
    ack_epoch: i64,
}

fn note_shadow_json(shadow: &NoteShadow) -> String {
    serde_json::to_string(shadow).unwrap_or_else(|_| "{}".into())
}

fn parse_note_shadow(s: &str) -> Option<NoteShadow> {
    serde_json::from_str(s).ok()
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

fn merge_content_field(base: Option<&str>, mine: &str, theirs: Option<&str>) -> FieldMerge {
    let base_norm = base.map(normalize_content_for_shadow);
    let theirs_norm = theirs.map(normalize_content_for_shadow);
    let base_eq_mine = base_norm.as_deref().map(|b| content_equal_for_pull(mine, b)).unwrap_or(false);
    let base_eq_theirs = match (&base_norm, &theirs_norm) {
        (Some(b), Some(t)) => content_equal_for_pull(b, t),
        (None, None) => true,
        _ => false,
    };
    if base_eq_mine {
        if base_eq_theirs {
            FieldMerge::Keep
        } else {
            FieldMerge::Adopt(theirs.unwrap_or_else(|| mine.into()).into())
        }
    } else if base_eq_theirs {
        FieldMerge::Keep
    } else {
        FieldMerge::Conflict
    }
}

fn note_shadow_from_row(row: &NoteRow, updated_at: &str, ack_epoch: i64) -> NoteShadow {
    NoteShadow {
        title: row.title.clone(),
        content: Some(normalize_content_for_shadow(&row.content)),
        category: row.category.clone(),
        updated_at: updated_at.into(),
        ack_epoch,
    }
}

fn note_shadow_from_server(n: &ServerNote, ack_epoch: i64) -> NoteShadow {
    NoteShadow {
        title: n.title.clone(),
        content: n.content.as_ref().map(|c| normalize_content_for_shadow(c)),
        category: n.category.clone(),
        updated_at: n.updated_at.clone(),
        ack_epoch,
    }
}

fn surface_note_conflict(
    conn: &Connection,
    id: &str,
    base: &NoteShadow,
    local: &NoteRow,
    server: &ServerNote,
) -> AppResult<()> {
    let payload = serde_json::json!({
        "shadow": {
            "title": base.title,
            "content": base.content,
            "category": base.category,
            "updated_at": base.updated_at,
        },
        "local": {
            "title": local.title,
            "content": local.content,
            "category": local.category,
            "updated_at": local.updated_at,
        },
        "server": {
            "title": server.title,
            "content": server.content,
            "category": server.category,
            "updated_at": server.updated_at,
        },
    });
    crate::db::outbox::enqueue(conn, "conflict", "note", id, &payload)?;
    let seq: i64 = conn.query_row("SELECT last_insert_rowid()", [], |r| r.get(0))?;
    crate::db::outbox::mark_conflict(conn, seq, "L2 3-way field conflict")?;
    Ok(())
}

/// Adopt the server's verbatim copy (clobber-guard yield): title + category +
/// the server's stamp, dirty cleared, search index refreshed. Same write shape
/// as upsert_from_server's apply branch. An OMITTED content field must never
/// substitute "" (metadata-only merge, kimi round MEDIUM). A server-present
/// note clears the tombstone too (stage-1 review MEDIUM: a push-side yield on
/// a soft-deleted-but-server-alive row must resurrect it, matching the pull
/// rule — otherwise the note stays hidden while its row is "clean").
pub fn adopt_server(conn: &Connection, n: &ServerNote) -> AppResult<()> {
    let row = get(conn, &n.id)?;
    let ack_epoch = row.as_ref().map(|r| r.dirty_epoch).unwrap_or(0);
    match &n.content {
        Some(content) => {
            conn.execute(
                "UPDATE notes SET title=?2, content=?3, category=?4, updated_at=?5, dirty=0, deleted_at=NULL, server_shadow=?6 WHERE id=?1",
                rusqlite::params![n.id, n.title, content, n.category, n.updated_at, note_shadow_json(&note_shadow_from_server(n, ack_epoch))],
            )?;
        }
        None => {
            conn.execute(
                "UPDATE notes SET title=?2, category=?3, updated_at=?4, dirty=0, deleted_at=NULL, server_shadow=?5 WHERE id=?1",
                rusqlite::params![n.id, n.title, n.category, n.updated_at, note_shadow_json(&note_shadow_from_server(n, ack_epoch))],
            )?;
        }
    }
    fts_refresh(conn, &n.id)
}

/// Entropy title for capture-zone notes (spec 2026-10-06 section 3): `cap_<epochms>_<rand4>`.
/// Titles are filename-deriving upstream — uniqueness inside !INBOX is LOAD-BEARING
/// (concurrent same-title creates lose data silently; probed 2026-10-06, see spec appendix).
/// Uses uuid::Uuid bytes for the random part (no rand dep). Check-unique loop vs live !INBOX rows.
pub fn capture_title(conn: &Connection) -> String {
    loop {
        let ms = Utc::now().timestamp_millis();
        let b = uuid::Uuid::new_v4().into_bytes();
        let title = format!("cap_{}_{:02x}{:02x}", ms, b[0], b[1]);
        let taken: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM notes WHERE category = '!INBOX' AND title = ?1 AND deleted_at IS NULL",
                [&title],
                |r| r.get(0),
            )
            .unwrap_or(1);
        if taken == 0 {
            return title;
        }
    }
}

pub fn insert_local(conn: &Connection, n: &NewNote) -> AppResult<NoteRow> {
    let id = uuid::Uuid::new_v4().to_string();
    let ts = now();
    conn.execute(
        "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty, dirty_epoch) VALUES (?1,?2,?3,?4,?5,?5,1,1)",
        rusqlite::params![id, n.title, n.content, n.category, ts],
    )?;
    fts_refresh(conn, &id)?;
    Ok(get(conn, &id)?.unwrap())
}

pub fn update_local(conn: &Connection, id: &str, p: &NotePatch) -> AppResult<NoteRow> {
    let existing = get(conn, id)?.ok_or_else(|| crate::error::AppError::Other(format!("note {id} not found")))?;
    conn.execute(
        // Stamp the EDIT's wall clock (kimi design round 2026-12-11): the row's
        // updated_at is what the clobber guard compares against the server's
        // write time ("did the server move after I made this edit?"). The base
        // version is lost here — the guard's stamp is now event-time, not the
        // old base-stamp proxy.
        "UPDATE notes SET title=?2, content=?3, category=?4, updated_at=?5, dirty=1, dirty_epoch=dirty_epoch+1 WHERE id=?1",
        rusqlite::params![
            id,
            p.title.clone().unwrap_or(existing.title),
            p.content.clone().unwrap_or(existing.content),
            p.category.clone().unwrap_or(existing.category),
            now()
        ],
    )?;
    fts_refresh(conn, id)?;
    Ok(get(conn, id)?.unwrap())
}

pub fn soft_delete_local(conn: &Connection, id: &str) -> AppResult<()> {
    conn.execute(
        "UPDATE notes SET deleted_at=?2, dirty=1 WHERE id=?1",
        rusqlite::params![id, now()],
    )?;
    // audit 2.1: purge the FTS row so soft-deleted notes stay unsearchable.
    // Purge-only (the DELETE half of fts_refresh): full fts_refresh would
    // re-INSERT the row from the still-present notes row and keep it searchable.
    conn.execute("DELETE FROM notes_fts WHERE id=?1", [id])?;
    Ok(())
}

pub fn tombstone(conn: &Connection, id: &str) -> AppResult<()> {
    conn.execute("UPDATE notes SET deleted_at=?2 WHERE id=?1", rusqlite::params![id, chrono::Utc::now().to_rfc3339()])?;
    // audit 2.1: purge the FTS row so tombstoned notes stay unsearchable.
    // Purge-only (the DELETE half of fts_refresh): full fts_refresh would
    // re-INSERT the row from the still-present notes row and keep it searchable.
    conn.execute("DELETE FROM notes_fts WHERE id=?1", [id])?;
    Ok(())
}

pub fn get(conn: &Connection, id: &str) -> AppResult<Option<NoteRow>> {
    let sql = format!("SELECT {COLS} FROM notes WHERE id=?1");
    Ok(conn.query_row(&sql, [id], |r| row(r)).optional()?)
}

pub fn list(conn: &Connection, include_deleted: bool) -> AppResult<Vec<NoteRow>> {
    let where_clause = if include_deleted { "" } else { " WHERE deleted_at IS NULL" };
    let sql = format!("SELECT {COLS} FROM notes{where_clause} ORDER BY updated_at DESC, id");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| row(r))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn mark_synced(conn: &Connection, id: &str, server_updated_at: &str) -> AppResult<()> {
    let row = get(conn, id)?;
    let ack_epoch = row.as_ref().map(|r| r.dirty_epoch).unwrap_or(0);
    let shadow = row
        .as_ref()
        .map(|r| note_shadow_from_row(r, server_updated_at, ack_epoch))
        .unwrap_or_else(|| NoteShadow {
            title: String::new(),
            content: None,
            category: String::new(),
            updated_at: server_updated_at.into(),
            ack_epoch,
        });
    conn.execute(
        "UPDATE notes SET dirty=0, updated_at=?2, server_shadow=?3 WHERE id=?1",
        rusqlite::params![id, server_updated_at, note_shadow_json(&shadow)],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{migrations, open};
    use std::path::Path;

    fn db() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("t.db")).unwrap();
        // leak tempdir for test lifetime
        std::mem::forget(dir);
        migrations::run(&conn).unwrap();
        conn
    }

    fn server_note(id: &str, title: &str, updated: &str) -> ServerNote {
        ServerNote {
            id: id.into(),
            title: title.into(),
            category: "Work".into(),
            content: Some("hello".into()),
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: updated.into(),
            owner: None,
        }
    }

    #[test]
    fn insert_local_is_dirty_and_searchable() {
        let conn = db();
        let n = insert_local(&conn, &NewNote { title: "Groceries".into(), content: "milk".into(), category: "Home".into() }).unwrap();
        assert!(n.dirty);
        let hits: Vec<String> = conn
            .prepare("SELECT id FROM notes_fts WHERE notes_fts MATCH 'milk'")
            .unwrap().query_map([], |r| r.get(0)).unwrap()
            .map(Result::unwrap).collect();
        assert_eq!(hits, vec![n.id]);
    }

    #[test]
    fn upsert_respects_lww_and_dirty() {
        let conn = db();
        let local = insert_local(&conn, &NewNote { title: "mine".into(), content: "".into(), category: "Home".into() }).unwrap();
        // dirty local: server copy must not clobber
        assert!(!upsert_from_server(&conn, &server_note(&local.id, "theirs", "2099-01-01T00:00:00.000Z")).unwrap());
        mark_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        // older server copy with the SAME content loses (stamp LWW, no churn;
        // truth-win only fires on real content divergence)
        let mut same = server_note(&local.id, "old", "2025-01-01T00:00:00.000Z");
        same.content = Some("".into());
        same.category = "Home".into();
        same.title = "mine".into();
        assert!(!upsert_from_server(&conn, &same).unwrap());
        // newer server update wins
        assert!(upsert_from_server(&conn, &server_note(&local.id, "new-title", "2027-01-01T00:00:00.000Z")).unwrap());
        let after = get(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.title, "new-title");
        assert!(!after.dirty);
    }

    #[test]
    fn adopt_server_resurrects_a_tombstoned_row_and_clear_local_edit_drops_the_clock() {
        // stage-1 review MEDIUM: a push-side yield (adopt_server) on a row that
        // is soft-deleted locally but alive server-side must resurrect it, and
        // the keep-server repair (clear_local_edit) must drop the stale edit
        // clock entirely so the next pull's LWW gates let server truth through.
        let conn = db();
        let local = insert_local(&conn, &NewNote { title: "mine".into(), content: "mine".into(), category: "Home".into() }).unwrap();
        mark_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        conn.execute("UPDATE notes SET deleted_at='2026-02-01T00:00:00.000Z', dirty=1 WHERE id=?1", [&local.id]).unwrap();
        let mut theirs = server_note(&local.id, "server-won", "2026-05-01T00:00:00.000Z");
        theirs.content = Some("server truth".into());
        adopt_server(&conn, &theirs).unwrap();
        let after = get(&conn, &local.id).unwrap().unwrap();
        assert!(after.deleted_at.is_none(), "adopting a server-present copy must resurrect");
        assert_eq!(after.content, "server truth");
        // the keep-server repair
        clear_local_edit(&conn, &local.id).unwrap();
        let row = get(&conn, &local.id).unwrap().unwrap();
        assert!(!row.dirty && row.updated_at.is_none(), "clear_local_edit drops dirty + the edit clock");
    }

    #[test]
    fn resurrected_server_row_clears_a_local_tombstone() {
        // 2026-12-12 audit (leaf-P MEDIUM): a server recreate/restore of a note
        // id we tombstoned must resurrect the local row — the UPDATE branches
        // never touched deleted_at, so the note stayed hidden forever.
        let conn = db();
        let local = insert_local(&conn, &NewNote { title: "mine".into(), content: "v1".into(), category: "Home".into() }).unwrap();
        mark_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        conn.execute("UPDATE notes SET deleted_at='2026-02-01T00:00:00.000Z', dirty=0 WHERE id=?1", [&local.id]).unwrap();
        let gone = crate::db::notes::list(&conn, false).unwrap();
        assert!(gone.iter().all(|n| n.id != local.id), "tombstoned rows are hidden first");
        // the server now presents the row again (restore/import path)
        let mut theirs = server_note(&local.id, "restored", "2026-03-01T00:00:00.000Z");
        theirs.content = Some("hello".into());
        assert!(upsert_from_server(&conn, &theirs).unwrap());
        let after = get(&conn, &local.id).unwrap().unwrap();
        assert!(after.deleted_at.is_none(), "a live server row must clear the tombstone");
        assert_eq!(after.title, "restored");
    }

    #[test]
    fn metadata_lww_parses_rfc3339_format_variants() {
        // 2026-12-12 audit (leaf-P MEDIUM): the raw-string gate read
        // "…00Z" NEWER than "…00.500+00:00" ('Z' sorts above '.' in ASCII),
        // hiding a server stamp that is 0.5s NEWER in real time. The instant
        // compare catches it; identical instants still skip (no churn).
        let conn = db();
        let local = insert_local(&conn, &NewNote { title: "mine".into(), content: "same".into(), category: "Home".into() }).unwrap();
        // (a) newer-instant server stamp in the OTHER format → metadata applies
        mark_synced(&conn, &local.id, "2026-02-01T00:00:00Z").unwrap();
        let mut server = server_note(&local.id, "server", "2026-02-01T00:00:00.500+00:00");
        server.content = Some("same".into());
        server.category = "Home".into();
        assert!(
            upsert_from_server(&conn, &server).unwrap(),
            "an instant-newer server stamp must merge metadata even when the string sort says older"
        );
        assert_eq!(get(&conn, &local.id).unwrap().unwrap().title, "server");
        // (b) the SAME instant in a different format → skip (no churn)
        mark_synced(&conn, &local.id, "2026-02-01T00:00:00.000Z").unwrap();
        let mut same_instant = server_note(&local.id, "server", "2026-02-01T00:00:00+00:00");
        same_instant.content = Some("same".into());
        same_instant.category = "Home".into();
        assert!(!upsert_from_server(&conn, &same_instant).unwrap());
        assert_eq!(get(&conn, &local.id).unwrap().unwrap().title, "server", "equal instants must not churn the row");
    }

    #[test]
    fn pull_truth_wins_on_content_divergence_even_when_the_stamp_sorts_older() {
        // Staleness report (2026-12-11, phone sync): desktop pushed v2, the web
        // UI showed v2, but the phone's clean local row kept v1 because its
        // LWW stamp sorted newer than the server's (upstream updatedAt is
        // downstream of file writes). A CLEAN row owns no pending push work —
        // the server's real content is authoritative whenever the contents
        // differ (normalized: the server trims trailing newlines on write; the
        // ZWSP spacer markers are CONTENT, never normalized away).
        let conn = db();
        let local = insert_local(&conn, &NewNote { title: "mine".into(), content: "v1".into(), category: "Home".into() }).unwrap();
        mark_synced(&conn, &local.id, "2099-01-01T00:00:00.000Z").unwrap(); // newest-sorting stamp
        let mut theirs = server_note(&local.id, "theirs", "2020-01-01T00:00:00.000Z"); // older-sorting stamp
        theirs.content = Some("v2 with\n\nblank line\n".into());
        assert!(
            upsert_from_server(&conn, &theirs).unwrap(),
            "content divergence must beat the stamp for a clean row"
        );
        let after = get(&conn, &local.id).unwrap().unwrap();
        // stored content = the server's verbatim bytes (trailing trim is the
        // server's own write artifact, applied at its END, not by the client)
        assert_eq!(after.content, "v2 with\n\nblank line\n");
        assert!(!after.dirty);
    }

    #[test]
    fn trailing_trim_difference_does_not_churn_pulls() {
        // Convergence guard: mark_synced-stamped rows whose pushed content only
        // differs from the server copy by trailing newlines (the server trims
        // them on every write) must stay skipped — no infinite pull churn.
        let conn = db();
        let local = insert_local(&conn, &NewNote { title: "t".into(), content: "body\n\n\u{200b}\n".into(), category: "Home".into() }).unwrap();
        let stamp = "2026-02-02T00:00:00.000Z";
        mark_synced(&conn, &local.id, stamp).unwrap();
        let mut theirs = server_note(&local.id, "t", stamp);
        theirs.content = Some("body\n\n\u{200b}".into()); // same content, server-trimmed
        theirs.category = "Home".into();
        assert!(
            !upsert_from_server(&conn, &theirs).unwrap(),
            "trailing-trim-equal content must not re-apply"
        );
        let after = get(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.content, "body\n\n\u{200b}\n"); // local copy untouched
        assert!(!after.dirty);
    }

    #[test]
    fn server_note_without_content_never_blanks_the_local_copy() {
        // Defense: the catalog normally carries content, but an omitted field
        // (None) must fall back to metadata-only merge — never unwrap_or_default
        // the local content into "" (the pre-fix behavior would blank it).
        let conn = db();
        let local = insert_local(&conn, &NewNote { title: "t".into(), content: "precious".into(), category: "Home".into() }).unwrap();
        mark_synced(&conn, &local.id, "2026-02-02T00:00:00.000Z").unwrap();
        let mut theirs = server_note(&local.id, "renamed", "2099-01-01T00:00:00.000Z");
        theirs.content = None;
        assert!(
            upsert_from_server(&conn, &theirs).unwrap(),
            "metadata (title) changes still merge"
        );
        let after = get(&conn, &local.id).unwrap().unwrap();
        assert_eq!(after.title, "renamed");
        assert_eq!(after.content, "precious"); // content preserved
        assert!(!after.dirty);
    }

    #[test]
    fn upsert_from_server_never_touches_local_audio_columns() {
        let conn = db();
        let n = insert_local(&conn, &NewNote { title: "t".into(), content: "".into(), category: "Home".into() }).unwrap();
        conn.execute("UPDATE notes SET audio_path='/tmp/x.wav', audio_duration_secs=12.5 WHERE id=?1", [&n.id]).unwrap();
        // clear the dirty flag (insert_local always sets it) so the newer server
        // copy can win on LWW — mirrors upsert_respects_lww_and_dirty
        mark_synced(&conn, &n.id, "2026-01-01T00:00:00.000Z").unwrap();
        // a NEWER server copy must win on LWW but must not clobber the local-only columns
        assert!(upsert_from_server(&conn, &server_note(&n.id, "theirs", "2099-01-01T00:00:00.000Z")).unwrap());
        let after = get(&conn, &n.id).unwrap().unwrap();
        assert_eq!(after.audio_path.as_deref(), Some("/tmp/x.wav"));
        assert_eq!(after.audio_duration_secs, Some(12.5));
        assert!(!after.dirty);
    }

    #[test]
    fn soft_delete_tombstones_and_list_filters() {
        let conn = db();
        let n = insert_local(&conn, &NewNote { title: "t".into(), content: "".into(), category: "Home".into() }).unwrap();
        soft_delete_local(&conn, &n.id).unwrap();
        assert_eq!(list(&conn, false).unwrap().len(), 0);
        assert_eq!(list(&conn, true).unwrap().len(), 1);
    }

    #[test]
    fn tombstone_purges_fts_row() {
        let conn = db();
        let n = insert_local(&conn, &NewNote { title: "Falcon Ledger".into(), content: "quartz beacon".into(), category: "Home".into() }).unwrap();
        // pre-state: searchable through the user-facing search surface
        let pre = crate::commands::search_inner(&conn, "quartz").unwrap();
        assert_eq!(pre.notes.len(), 1, "note must be searchable before tombstone");
        tombstone(&conn, &n.id).unwrap();
        assert!(get(&conn, &n.id).unwrap().unwrap().deleted_at.is_some());
        let post = crate::commands::search_inner(&conn, "quartz").unwrap();
        assert!(
            post.notes.is_empty(),
            "tombstoned note must not remain searchable (audit 2.1: FTS row must be purged)"
        );
    }

    #[test]
    fn soft_delete_purges_fts_row() {
        let conn = db();
        let n = insert_local(&conn, &NewNote { title: "Heron Ledger".into(), content: "magnetite path".into(), category: "Home".into() }).unwrap();
        let pre = crate::commands::search_inner(&conn, "magnetite").unwrap();
        assert_eq!(pre.notes.len(), 1, "note must be searchable before soft delete");
        soft_delete_local(&conn, &n.id).unwrap();
        let after = get(&conn, &n.id).unwrap().unwrap();
        assert!(after.deleted_at.is_some());
        assert!(after.dirty, "soft delete keeps dirty=1 (outbox contract)");
        let post = crate::commands::search_inner(&conn, "magnetite").unwrap();
        assert!(
            post.notes.is_empty(),
            "soft-deleted note must not remain searchable (audit 2.1: FTS row must be purged)"
        );
    }

    #[test]
    fn update_local_patch_merges_marks_dirty_and_refreshes_fts() {
        let conn = db();
        let n = insert_local(&conn, &NewNote { title: "Old Title".into(), content: "stale bread".into(), category: "Home".into() }).unwrap();
        // partial patch: only content provided — title/category must be left untouched
        let merged = update_local(
            &conn,
            &n.id,
            &NotePatch { title: None, content: Some("fresh mango".into()), category: None },
        ).unwrap();
        assert!(merged.dirty);
        assert_eq!(merged.title, "Old Title");
        assert_eq!(merged.content, "fresh mango");
        assert_eq!(merged.category, "Home");
        // full patch: all three fields replaced
        let full = update_local(
            &conn,
            &n.id,
            &NotePatch { title: Some("New Title".into()), content: Some("ripe mango".into()), category: Some("Work".into()) },
        ).unwrap();
        assert!(full.dirty);
        assert_eq!(full.title, "New Title");
        assert_eq!(full.content, "ripe mango");
        assert_eq!(full.category, "Work");
        // FTS refreshed: new content matches, replaced content is gone
        let hits: Vec<String> = conn
            .prepare("SELECT id FROM notes_fts WHERE notes_fts MATCH 'mango'")
            .unwrap().query_map([], |r| r.get(0)).unwrap()
            .map(Result::unwrap).collect();
        assert_eq!(hits, vec![n.id]);
        let stale_count: i64 = conn
            .query_row("SELECT count(*) FROM notes_fts WHERE notes_fts MATCH 'stale'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stale_count, 0, "FTS must not retain replaced content");
    }

    #[test]
    fn capture_title_matches_spec_format() {
        let conn = db();
        for _ in 0..20 {
            let t = super::capture_title(&conn);
            let parts: Vec<&str> = t.split('_').collect();
            assert_eq!(parts.len(), 3, "format cap_<epochms>_<rand4>, got {t}");
            assert_eq!(parts[0], "cap");
            assert_eq!(parts[1].len(), 13, "epochms, got {t}");
            assert!(parts[1].parse::<i64>().is_ok(), "epochms numeric, got {t}");
            assert_eq!(parts[2].len(), 4, "rand4, got {t}");
            assert!(
                parts[2].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "rand4 lowercase hex, got {t}"
            );
        }
    }

    #[test]
    fn capture_title_is_unique_under_same_millisecond() {
        let conn = db();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            assert!(seen.insert(super::capture_title(&conn)), "duplicate title in 200 same-ms calls");
        }
    }

    #[test]
    fn capture_title_avoids_existing_inbox_titles() {
        let conn = db();
        let first = super::capture_title(&conn);
        super::insert_local(
            &conn,
            &super::NewNote {
                title: first.clone(),
                content: "x".into(),
                category: "!INBOX".into(),
            },
        )
        .expect("seed inbox note");
        let second = super::capture_title(&conn);
        assert_ne!(first, second, "must not reuse a live !INBOX title");
    }

    // L2 3-way envelope merge + shadow-stamping fences.

    #[test]
    fn upsert_conflicts_when_both_sides_moved() {
        // mutation: surface_note_conflict — both local and server moved the same
        // field relative to the acknowledged shadow.
        let conn = db();
        let local = insert_local(
            &conn,
            &NewNote {
                title: "base".into(),
                content: "base body".into(),
                category: "Home".into(),
            },
        )
        .unwrap();
        mark_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        // clean local move relative to the acknowledged shadow (do NOT use
        // update_local, which would bump dirty_epoch and engage the dirty shield).
        conn.execute(
            "UPDATE notes SET title='mine', dirty=0 WHERE id=?1",
            [&local.id],
        )
        .unwrap();
        let mut server = server_note(&local.id, "theirs", "2026-02-01T00:00:00.000Z");
        server.content = Some("base body".into());
        server.category = "Home".into();
        assert!(!upsert_from_server(&conn, &server).unwrap());
        let row = get(&conn, &local.id).unwrap().unwrap();
        assert_eq!(row.title, "mine", "conflict must keep the local edit");
        let payload: serde_json::Value = conn
            .query_row(
                "SELECT payload FROM outbox WHERE entity='note' AND state='conflict' AND op_type='conflict' ORDER BY seq DESC LIMIT 1",
                [],
                |r| {
                    let s: String = r.get(0)?;
                    Ok(serde_json::from_str::<serde_json::Value>(&s).unwrap_or_default())
                },
            )
            .unwrap();
        assert_eq!(payload["local"]["title"], "mine");
        assert_eq!(payload["server"]["title"], "theirs");
    }

    #[test]
    fn dirty_rows_are_exempt_from_the_shadow_merge() {
        // mutation: upsert_from_server dirty-shield — a row with dirty_epoch ahead
        // of its shadow ack_epoch must be skipped entirely (no conflict, no clobber).
        let conn = db();
        let local = insert_local(
            &conn,
            &NewNote {
                title: "mine".into(),
                content: "".into(),
                category: "Home".into(),
            },
        )
        .unwrap();
        let server = server_note(&local.id, "theirs", "2099-01-01T00:00:00.000Z");
        assert!(!upsert_from_server(&conn, &server).unwrap(), "dirty row must be skipped");
        let row = get(&conn, &local.id).unwrap().unwrap();
        assert_eq!(row.title, "mine");
        assert!(row.dirty);
        assert!(row.dirty_epoch > 0);
        let conflicts: i64 = conn
            .query_row("SELECT COUNT(*) FROM outbox WHERE entity='note' AND state='conflict'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(conflicts, 0, "dirty rows must not generate conflicts");
    }

    #[test]
    fn shadow_stamped_on_mark_synced_and_adopt_server() {
        // mutation: mark_synced and adopt_server must both stamp server_shadow.
        let conn = db();
        let local = insert_local(
            &conn,
            &NewNote {
                title: "mine".into(),
                content: "body".into(),
                category: "Home".into(),
            },
        )
        .unwrap();
        mark_synced(&conn, &local.id, "2026-03-01T00:00:00.000Z").unwrap();
        let row = get(&conn, &local.id).unwrap().unwrap();
        assert!(!row.dirty);
        let shadow: NoteShadow = serde_json::from_str(row.server_shadow.as_deref().unwrap()).unwrap();
        assert_eq!(shadow.title, "mine");
        assert_eq!(shadow.updated_at, "2026-03-01T00:00:00.000Z");
        assert_eq!(shadow.ack_epoch, row.dirty_epoch, "mark_synced ack_epoch must match the row's dirty_epoch");

        let server = server_note(&local.id, "server", "2026-05-01T00:00:00.000Z");
        adopt_server(&conn, &server).unwrap();
        let row = get(&conn, &local.id).unwrap().unwrap();
        assert_eq!(row.title, "server");
        assert!(!row.dirty);
        let shadow: NoteShadow = serde_json::from_str(row.server_shadow.as_deref().unwrap()).unwrap();
        assert_eq!(shadow.title, "server");
        assert_eq!(shadow.updated_at, "2026-05-01T00:00:00.000Z");
        assert_eq!(shadow.ack_epoch, row.dirty_epoch, "adopt_server ack_epoch must match the row's dirty_epoch");
    }

    #[test]
    fn upsert_heals_un_acked_local_residue() {
        // theirs==base case: server unchanged from shadow, clean row has a local
        // residue. The implementation keeps the local value (no conflict) and
        // refreshes metadata/shadow to the server stamp.
        let conn = db();
        let local = insert_local(
            &conn,
            &NewNote {
                title: "base".into(),
                content: "body".into(),
                category: "Home".into(),
            },
        )
        .unwrap();
        mark_synced(&conn, &local.id, "2026-01-01T00:00:00.000Z").unwrap();
        // clean residue: title changed without dirty_epoch/updated_at bump
        conn.execute(
            "UPDATE notes SET title='residue', dirty=0, dirty_epoch=0, updated_at='2025-01-01T00:00:00.000Z' WHERE id=?1",
            [&local.id],
        )
        .unwrap();
        let mut server = server_note(&local.id, "base", "2026-02-01T00:00:00.000Z");
        server.content = Some("body".into());
        server.category = "Home".into();
        assert!(upsert_from_server(&conn, &server).unwrap(), "metadata refresh must apply");
        let row = get(&conn, &local.id).unwrap().unwrap();
        assert_eq!(row.title, "residue", "local residue must be kept when server did not move");
        assert!(!row.dirty);
        let conflicts: i64 = conn
            .query_row("SELECT COUNT(*) FROM outbox WHERE entity='note' AND state='conflict'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(conflicts, 0);
    }
}
