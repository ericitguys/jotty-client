use crate::db::{checklists, items, notes, outbox};
use crate::error::{AppError, AppResult};
use crate::jotty::client::JottyClient;
use crate::jotty::models::{ServerChecklist, ServerItem, ServerNote};
use crate::sync::resolve::resolve;
use rusqlite::{Connection, OptionalExtension};

#[derive(Debug, Default, Clone)]
pub struct PushStats {
    pub pushed: usize,
    pub conflicts: usize,
    pub verified: Vec<VerifyOutcome>,
}

#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub entity: String,
    pub id: String,
    pub matched: bool,
}

/// server stamp newer than the local edit's base stamp (RFC3339 instants when
/// both parse; string fallback only when a side is unparseable — which then
/// behaves like the old string LWW).
fn stamp_newer(server_stamp: &str, local_stamp: &Option<String>) -> bool {
    match (
        chrono::DateTime::parse_from_rfc3339(server_stamp),
        local_stamp
            .as_deref()
            .and_then(|l| chrono::DateTime::parse_from_rfc3339(l).ok()),
    ) {
        (Ok(s), Some(l)) => s > l,
        // no local stamp at all: the server's copy governs
        (Ok(_), None) => true,
        _ => server_stamp > local_stamp.as_deref().unwrap_or(""),
    }
}

/// POST a pending note/create + remap the local temp id to the server note
/// (id, stamp, fts, pending-op rewrites). Shared by the first-attempt path and
/// the retry path (after the fingerprint dedupe finds nothing). Returns the
/// server note id for L3 verify-after-write batching.
async fn post_create_note(
    conn: &mut Connection,
    client: &JottyClient,
    op: &outbox::OutboxOp,
    payload: &serde_json::Value,
) -> AppResult<String> {
    match client.create_note(
        payload["title"].as_str().unwrap_or(""),
        payload["content"].as_str().unwrap_or(""),
        payload["category"].as_str().unwrap_or("Uncategorized"),
    ).await {
        Ok(created) => {
            let temp_id = payload["temp_id"].as_str().unwrap_or(&op.entity_id).to_string();
            remap_note_create(conn, &temp_id, &created)?;
            Ok(created.id.clone())
        }
        Err(e) => Err(e),
    }
}

/// Remap a local temp-id note row to its server identity after a create.
fn remap_note_create(conn: &mut Connection, old_id: &str, created: &ServerNote) -> AppResult<()> {
    let new_id = created.id.clone();
    let tx = conn.transaction()?;
    tx.execute("UPDATE notes SET id=?2, dirty=0 WHERE id=?1", rusqlite::params![old_id, new_id])?;
    tx.execute("UPDATE notes SET updated_at=?2 WHERE id=?1", rusqlite::params![new_id, created.updated_at])?;
    tx.execute("DELETE FROM notes_fts WHERE id=?1", rusqlite::params![old_id])?;
    tx.execute(
        "INSERT INTO notes_fts(id, title, content) SELECT id, title, content FROM notes WHERE id=?1",
        rusqlite::params![new_id],
    )?;
    outbox::remap_entity_id(&tx, "note", old_id, &new_id)?;
    tx.commit()?;
    Ok(())
}

/// Clobber guard (2026-12-11): judge a pending note/update op against the
/// CURRENT server copy before replaying it. A queued op carries the edit-time
/// payload and its EDIT-clock stamp (update_local stamps updated_at=now());
/// if the server moved after that edit, the blind PUT used to overwrite the
/// newer server copy. Decisions:
/// 1a. The row's edit-clock stamp is captured FIRST-SIGHT (before any adopt in
///     this cycle can restamp the row).
/// 1. A later pending update op for the same note exists -> this op is an
///    INTERMEDIATE state of an op chain that converges on its last op: consume
///    without sending (the intermediate content only widens the clobber window).
/// 2. Catalog unreachable/failed -> DEFER: keep the op pending with NO attempt
///    tick and end the cycle — the old "blind replay" rule was the clobber
///    hazard itself (the guard could not see a raced writer). Bounded: one
///    cycle of deferral, then it converges on a clean cycle.
/// 3. Server note missing -> plain replay (GET error rules own it; PUT's own
///    404/conflict handling follows).
/// 4. Server copy matches the PUT's full field set (title+category trimmed-
///    exact, content trailing-normalized) -> idempotent: consume and adopt the
///    server's verbatim bytes (restamps; no write, no churn).
/// 5. Server stamp newer than the edit clock -> yield: consume and adopt the
///    server's verbatim copy.
/// 6. Otherwise -> replay the op (the client edit is the newest thing in its
///    lineage: server-master is not contradicted because the server had not
///    spoken after the edit).
async fn preflight_note_update(
    conn: &Connection,
    client: &JottyClient,
    guard: &mut Option<SyncGuardState>,
    this_seq: i64,
    entity_id: &str,
    payload: &serde_json::Value,
) -> AppResult<NotePreflight> {
    // (2) the CURRENT server copy — refetched per op (race window shrinking to
    // the fetch→PUT gap, which only a server-side If-Match could close)
    let state = match guard {
        Some(s) => s,
        None => {
            *guard = Some(SyncGuardState {
                stamps: std::collections::HashMap::new(),
                catalog_failed: false,
            });
            guard.as_mut().expect("guard inserted above")
        }
    };
    // (0) GUARD-ABLE-ONLY: a queued edit without its local row (older enqueue
    // paths, pre-cutover ops) cannot be guard-evaluated — legacy replay; the
    // PUT error rules own it (and no catalog fetch is spent on it).
    let row_present: bool = conn.query_row(
        "SELECT COUNT(*) FROM notes WHERE id=?1",
        [entity_id],
        |r| r.get::<_, i64>(0),
    ).map(|c| c > 0)?;
    if !row_present {
        return Ok(NotePreflight::Replay);
    }
    // (1a) stamp CAPTURE FIRST-SIGHT — before any adoption/restamp this cycle
    // can move the row (kimi closure-2 HIGH: the FINAL op's compare must use
    // its own edit clock, not a stamp an intermediate's adoption left behind)
    // (closure round: survivor re-capture) an op the YIELD re-armed carries
    // yieldSurvivor=true — its edit clock is AFTER the merge (the row now
    // carries the server's restamp); a stale first-sight capture (the yield's
    // read, taken pre-merge) would make the survivor's guard see the server as
    // newer FOREVER → yield-of-the-survivor loop. Re-capture it once.
    let key = ("note".to_string(), entity_id.to_string());
    let is_survivor = payload.get("yieldSurvivor").and_then(serde_json::Value::as_bool).unwrap_or(false);
    if !state.stamps.contains_key(&key) || (is_survivor && state.stamps.contains_key(&key)) {
        let stamp: Option<String> = conn
            .query_row("SELECT updated_at FROM notes WHERE id=?1", [entity_id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()
            .map(|o| o.flatten())?;
        state.stamps.insert(key, stamp);
    }
    // (1) an op chain converges on its LAST pending update op for the note:
    //    intermediates are CONSUMED WITHOUT A ROW WRITE (their transient
    //    content would only widen the clobber window; adopting it would also
    //    restamp the row mid-chain); the final op carries the converged state.
    //    Pure outbox-SQL decision — no catalog fetch needed.
    let later: i64 = conn.query_row(
        "SELECT COUNT(*) FROM outbox WHERE state='pending' AND entity='note'
         AND entity_id=?1 AND op_type='update' AND seq>?2",
        rusqlite::params![entity_id, this_seq],
        |r| r.get(0),
    )?;
    if later > 0 {
        return Ok(NotePreflight::Consume);
    }
    if state.catalog_failed {
        return Err(AppError::Other("defer cycle: notes catalog already failed this cycle — deferring".into()));
    }
    // (3) the CURRENT server copy: an unreachable catalog no longer degrades to
    // a blind replay — the write DEFERS to a clean cycle (stage-2 L1); a
    // successful fetch WITHOUT this id is a normal miss -> Replay (the PUT
    // error rules own it)
    let server = match client.get_notes().await {
        Err(_) => {
            state.catalog_failed = true;
            // stage-2 L1 catalog law (leaf-Q MEDIUM): the old rule degraded the
            // cycle to a BLIND replay — the exact clobber hazard (we cannot see
            // a raced writer). The write DEFERS: kept pending, retried on a
            // clean cycle, no attempt tick.
            return Err(AppError::Other("defer cycle: notes catalog unreachable — the note write is deferred to the next clean cycle".into()));
        }
        Ok(list) => list.into_iter().find(|n| n.id == entity_id),
    };
    let server = match server {
        Some(n) => n,
        None => return Ok(NotePreflight::Replay),
    };
    // (4) the server already carries this edit EXACTLY as the PUT would send it
    // (title + category trimmed-exact, content trailing-normalized): consume +
    // adopt. Content-ONLY equality is NOT idempotent — kimi round (HIGH): a
    // content-equal gate silently consumed title-only / category-only edits and
    // wrote the server's stale fields over the local ones.
    let payload_title = payload["title"].as_str().unwrap_or("");
    let payload_category = payload["category"].as_str().unwrap_or("Uncategorized");
    let payload_content = payload["content"].as_str().unwrap_or("");
    let title_matches = payload_title.trim() == server.title.trim();
    let category_matches = payload_category.trim() == server.category.trim();
    let content_matches = server
        .content
        .as_ref()
        .map(|sc| notes::content_equal_for_pull(payload_content, sc))
        .unwrap_or(false);
    if title_matches && category_matches && content_matches {
        return Ok(NotePreflight::YieldAndAdopt(server.clone()));
    }
    // rule (5) (edit stamping): the captured stamp is the EDIT's wall clock, so
    // "server newer" answers "did the server write after I made this edit?"
    let local_stamp: Option<String> = state
        .stamps
        .get(&("note".to_string(), entity_id.to_string()))
        .cloned()
        .ok_or_else(|| AppError::Other("note guard: stamp capture missing at first sight".into()))?;
    if stamp_newer(&server.updated_at, &local_stamp) {
        return Ok(NotePreflight::YieldAndAdopt(server.clone()));
    }
    // (6) nothing superseded the op
    Ok(NotePreflight::Replay)
}

// Per-cycle guard state for the preflighted note/update ops AND the
// checklist envelope guards. The server copy is REFETCHED per guard call
// (check-then-act race window: kimi round — the once-per-cycle snapshot left
// intra-cycle writes by other clients invisible until the next run), while
// the per-entity stamp is captured AT FIRST SIGHT (before any op touches the
// row — the edit clock must not be re-read after a PUT/adopt restamps the
// row). `catalog_failed` defers the whole cycle's guarded writes — the guard
// must never make sync worse.
struct SyncGuardState {
    // (entity, entity_id) -> Some(row updated_at) | None (row absent/unguardable)
    stamps: std::collections::HashMap<(String, String), Option<String>>,
    catalog_failed: bool,
}

enum NotePreflight {
    /// Consume the op WITHOUT a server write; carries the server copy to adopt.
    YieldAndAdopt(ServerNote),
    /// Consume WITHOUT any row write (an intermediate of an op chain): the
    /// outer wrapper just marks it done.
    Consume,
    /// Nothing superseded the op: replay it.
    Replay,
}

/// L3 verify-after-write expected bytes for a single note.
#[derive(Debug, Clone)]
struct NoteVerifyExpected {
    is_delete: bool,
    title: String,
    category: String,
    content: String,
}

/// L3 verify-after-write expected bytes for a single checklist envelope.
#[derive(Debug, Clone)]
struct ChecklistVerifyExpected {
    is_delete: bool,
    title: String,
    category: String,
}

/// L3 verify-after-write batching: compare a fetched server note against the
/// ack'd op's bytes (the bytes we believe the server now holds). MATCH or
/// MISMATCH both adopt the server's verbatim copy; only `matched` differs.
/// Returns true if the readback matches the expected bytes.
fn reconcile_verified_note(
    conn: &Connection,
    server: &ServerNote,
    expected: &NoteVerifyExpected,
) -> AppResult<bool> {
    let title_matches = expected.title.trim() == server.title.trim();
    let category_matches = expected.category.trim() == server.category.trim();
    let content_matches = server
        .content
        .as_ref()
        .map(|sc| notes::content_equal_for_pull(&expected.content, sc))
        .unwrap_or(true);
    notes::adopt_server(conn, server)?;
    Ok(title_matches && category_matches && content_matches)
}

/// L3 verify-after-write batching for checklist envelopes: compare the ack'd
/// op's title/category (trimmed) against the readback and adopt the server's
/// envelope bytes either way.
fn reconcile_verified_checklist(
    conn: &Connection,
    server: &ServerChecklist,
    expected: &ChecklistVerifyExpected,
) -> AppResult<bool> {
    let matches = expected.title.trim() == server.title.trim()
        && expected.category.trim() == server.category.trim();
    checklists::adopt_server(conn, server)?;
    Ok(matches)
}

/// L3: flush all pending note verifies with a single GET /api/notes. Network
/// failures are fail-soft: they become `matched=false` outcomes, the ops stay
/// done, and the next pull cycle re-proves.
async fn flush_note_verifies(
    conn: &Connection,
    client: &JottyClient,
    pending: &mut std::collections::HashMap<String, NoteVerifyExpected>,
    verified: &mut Vec<VerifyOutcome>,
) -> AppResult<()> {
    if pending.is_empty() {
        return Ok(());
    }
    match client.get_notes().await {
        Ok(list) => {
            for (id, expected) in pending.drain() {
                let server = list.iter().find(|n| n.id == id);
                let matched = match (server, expected.is_delete) {
                    (None, true) => true,     // delete readback absent: end state reached
                    (None, false) => false,   // create/update vanished: divergence
                    (Some(_), true) => false, // delete recreated: divergence, adopt nothing
                    (Some(s), false) => reconcile_verified_note(conn, s, &expected)?,
                };
                verified.push(VerifyOutcome { entity: "note".into(), id, matched });
            }
        }
        Err(e) => {
            log::warn!("verify-after-write: notes catalog fetch failed: {e}");
            for (id, _) in pending.drain() {
                verified.push(VerifyOutcome { entity: "note".into(), id, matched: false });
            }
        }
    }
    Ok(())
}

/// L3: flush all pending checklist verifies with a single GET /api/checklists.
async fn flush_checklist_verifies(
    conn: &Connection,
    client: &JottyClient,
    pending: &mut std::collections::HashMap<String, ChecklistVerifyExpected>,
    verified: &mut Vec<VerifyOutcome>,
) -> AppResult<()> {
    if pending.is_empty() {
        return Ok(());
    }
    match client.get_checklists().await {
        Ok(list) => {
            for (id, expected) in pending.drain() {
                let server = list.iter().find(|c| c.id == id);
                let matched = match (server, expected.is_delete) {
                    (None, true) => true,
                    (None, false) => false,
                    (Some(_), true) => false,
                    (Some(s), false) => reconcile_verified_checklist(conn, s, &expected)?,
                };
                verified.push(VerifyOutcome { entity: "checklist".into(), id, matched });
            }
        }
        Err(e) => {
            log::warn!("verify-after-write: checklists catalog fetch failed: {e}");
            for (id, _) in pending.drain() {
                verified.push(VerifyOutcome { entity: "checklist".into(), id, matched: false });
            }
        }
    }
    Ok(())
}

pub async fn push_pending(conn: &mut Connection, client: &JottyClient) -> AppResult<PushStats> {
    let mut stats = PushStats::default();
    // Stale-op guard state (2026-12-11 clobber report): lazily built on the
    // first pending note/update op of the cycle.
    let mut guard: Option<SyncGuardState> = None;
    // checklist_item ops replay as per-checklist groups: each op re-resolves its target
    // against a freshly fetched index (v1 correctness rule), and the group closes with one
    // re-fetch + reconcile + mark_list_synced after the checklist's last queued op.
    let mut group: Option<String> = None;
    // Review ruling 2026-09-17: claims are (item_local_id, path, text@path-at-claim)
    // triples; the plain `claimed` vec that resolve() consumes is DERIVED per op from
    // OTHER items' claims (own-claim exclusion) — see resolve_with_claims.
    let mut claims: Vec<(String, String, String)> = Vec::new();
    // L3 verify-after-write batching: ids + expected bytes accumulated during the
    // cycle and flushed with a single catalog fetch when the next op is a different
    // family or at cycle end. `is_delete` means the readback must be absent.
    let mut verify_notes: std::collections::HashMap<String, NoteVerifyExpected> = std::collections::HashMap::new();
    let mut verify_checklists: std::collections::HashMap<String, ChecklistVerifyExpected> = std::collections::HashMap::new();
    loop {
        let ops = outbox::next_batch(conn, 1)?;
        if ops.is_empty() {
            if let Some(list_id) = group.take() {
                close_item_group(conn, client, &list_id).await?;
            }
            // L3: flush any pending verifies before ending the cycle; failures are
            // fail-soft and already recorded in stats.verified.
            flush_note_verifies(conn, client, &mut verify_notes, &mut stats.verified).await?;
            flush_checklist_verifies(conn, client, &mut verify_checklists, &mut stats.verified).await?;
            break;
        }
        for op in ops {
            let payload: serde_json::Value = serde_json::from_str(&op.payload)
                .unwrap_or_else(|_| serde_json::json!({}));
            // L3: an op leaving its family's batch forces a flush of the prior
            // family's pending verifies. Same-family ops stay batched.
            let is_note_op = op.entity == "note" && matches!(op.op_type.as_str(), "create" | "update" | "delete");
            let is_checklist_op = op.entity == "checklist" && matches!(op.op_type.as_str(), "create" | "update" | "delete");
            if !is_note_op {
                flush_note_verifies(conn, client, &mut verify_notes, &mut stats.verified).await?;
            }
            if !is_checklist_op {
                flush_checklist_verifies(conn, client, &mut verify_checklists, &mut stats.verified).await?;
            }
            // T3 replay-time reminder gate (defense; UI + set_item_reminder_inner gate
            // too): a set_reminder op on a NON-kanban-family list conflicts BEFORE the
            // item group even opens — zero server traffic (no group-close catalog
            // fetch, no snapshot fetch, no reminder write). Missing/NULL list_type is
            // treated as non-kanban. The "unresolved item op" prefix routes it to the
            // existing conflict classification.
            if op.entity == "checklist_item" && op.op_type == "set_reminder" {
                let gate_list_id = payload["checklist_id"].as_str().unwrap_or(&op.entity_id).to_string();
                let is_kanban = checklists::get_checklist(conn, &gate_list_id)?
                    .map(|c| c.list_type == "kanban" || c.list_type == "task")
                    .unwrap_or(false);
                if !is_kanban {
                    outbox::mark_conflict(conn, op.seq, "unresolved item op: reminders only work on kanban boards")?;
                    stats.conflicts += 1;
                    continue;
                }
            }
            let item_list_id: String = if op.entity == "checklist_item" {
                let list_id = payload["checklist_id"].as_str().unwrap_or(&op.entity_id).to_string();
                if group.as_deref() != Some(list_id.as_str()) {
                    if let Some(prev) = group.take() {
                        close_item_group(conn, client, &prev).await?;
                    }
                    claims.clear();
                    group = Some(list_id.clone());
                }
                list_id
            } else {
                String::new()
            };
            let result: AppResult<()> = match (op.entity.as_str(), op.op_type.as_str()) {
                ("note", "create") => {
                    // Retry idempotency (kimi design round, HIGH): a create whose
                    // FIRST attempt may have reached the server (response lost to a
                    // timeout/crash) must not POST twice — a retry fingerprint-
                    // matches the catalog (title+category+content) and ADOPTS the
                    // existing note instead of creating a duplicate. First attempts
                    // never dedupe (two deliberately identical notes stay distinct).
                    // Unreachable catalog on a retry = DEFER (stage-2 closure round:
                    // .ok() treated "cannot see" as "not there" and re-POSTed the
                    // duplicate the rule exists to prevent).
                    let create_res: AppResult<String> = if op.attempts >= 1 {
                        match client.get_notes().await {
                            Err(_) => Err(AppError::Other("defer cycle: notes catalog unreachable for create retry".into())),
                            Ok(list) => {
                                let fingerprint = list.into_iter().find(|n| {
                                    n.title.trim() == payload["title"].as_str().unwrap_or("").trim()
                                        && n.category.trim()
                                            == payload["category"].as_str().unwrap_or("Uncategorized").trim()
                                        && n.content.as_ref().map(|c| {
                                            notes::content_equal_for_pull(
                                                payload["content"].as_str().unwrap_or(""),
                                                c,
                                            )
                                        })
                                        .unwrap_or(false)
                                });
                                if let Some(existing) = fingerprint {
                                    let temp_id = payload["temp_id"].as_str().unwrap_or(&op.entity_id).to_string();
                                    remap_note_create(conn, &temp_id, &existing)?;
                                    Ok(existing.id.clone())
                                } else {
                                    post_create_note(conn, client, &op, &payload).await
                                }
                            }
                        }
                    } else {
                        post_create_note(conn, client, &op, &payload).await
                    };
                    match create_res {
                        Ok(new_id) => {
                            // L3 verify-after-write: queue the server id for batch verification.
                            verify_notes.insert(new_id, NoteVerifyExpected {
                                is_delete: false,
                                title: payload["title"].as_str().unwrap_or("").to_string(),
                                category: payload["category"].as_str().unwrap_or("Uncategorized").to_string(),
                                content: payload["content"].as_str().unwrap_or("").to_string(),
                            });
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
                ("note", "update") => {
                    // NOTE: no `?` after the preflight call — a Defer (catalog
                    // unreachable) must reach the outer Err classification
                    // (keep-pending + cycle end), not escape the loop.
                    let pre_result = preflight_note_update(conn, client, &mut guard, op.seq, &op.entity_id, &payload).await;
                    match pre_result {
                        Err(e) => Err(e),
                        Ok(NotePreflight::Consume) => {
                            // intermediate of an op chain: consumed without any
                            // row write or server write (the outer wrapper does
                            // mark_done + pushed)
                            Ok(())
                        }
                        Ok(NotePreflight::YieldAndAdopt(server)) => {
                            // Consume + converge: the yield now runs the L2 3-way
                            // field merge (closure round, fix B1) — fields the
                            // server never touched SURVIVE the yield (re-armed for
                            // the next push), both-moved fields surface as a
                            // conflict, server-moved fields adopt; never a blind
                            // whole-row overwrite.
                            notes::merge_yielded_server_note(conn, &server)?;
                            Ok(())
                        }
                        Ok(NotePreflight::Replay) => match client.update_note(
                            &op.entity_id,
                            payload["title"].as_str().unwrap_or(""),
                            payload["content"].as_str().unwrap_or(""),
                            payload["category"].as_str().unwrap_or("Uncategorized"),
                            // move/rename primitive: originalCategory stamped by update_note_inner
                            // ONLY on category changes — absent on pre-existing 3-key payloads.
                            payload.get("originalCategory").and_then(serde_json::Value::as_str),
                        ).await {
                            Ok(updated) => {
                                let tx = conn.transaction()?;
                                notes::mark_synced(&tx, &op.entity_id, &updated.updated_at)?;
                                tx.commit()?;
                                // L3 verify-after-write: queue the server id after a real PUT.
                                verify_notes.insert(op.entity_id.clone(), NoteVerifyExpected {
                                    is_delete: false,
                                    title: payload["title"].as_str().unwrap_or("").to_string(),
                                    category: payload["category"].as_str().unwrap_or("Uncategorized").to_string(),
                                    content: payload["content"].as_str().unwrap_or("").to_string(),
                                });
                                Ok(())
                            }
                            Err(e) => Err(e),
                        },
                    }
                }
                ("note", "delete") => match client.delete_note(&op.entity_id).await {
                    Ok(()) => {
                        verify_notes.insert(op.entity_id.clone(), NoteVerifyExpected { is_delete: true, title: String::new(), category: String::new(), content: String::new() });
                        Ok(())
                    }
                    // L1 idempotent delete (stage-2): a 404 on a delete means the
                    // desired end state ALREADY exists server-side (a crash-lost
                    // ack, or another device got there first) — consume it, do
                    // not bury the user in a conflict for a no-op.
                    Err(AppError::Api { status: 404 | 410, .. }) => {
                        verify_notes.insert(op.entity_id.clone(), NoteVerifyExpected { is_delete: true, title: String::new(), category: String::new(), content: String::new() });
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                ("checklist", "create") => {
                    // L1 create idempotency (stage-2, leaf-Q HIGH): a RETRY of a
                    // checklist create whose first attempt may have landed (lost
                    // ack / crash before mark_done) must fingerprint-match the
                    // catalog (title+category) and ADOPT the existing list
                    // instead of POSTing a duplicate.
                    if op.attempts >= 1 {
                        match client.get_checklists().await {
                            Err(_) => Err(AppError::Other("defer cycle: checklist catalog unreachable for create retry".into())),
                            Ok(list) => match list.into_iter().find(|c| {
                                c.title.trim() == payload["title"].as_str().unwrap_or("").trim()
                                    && c.category.trim() == payload["category"].as_str().unwrap_or("Uncategorized").trim()
                            }) {
                                Some(existing) => {
                                    let temp_id = payload["temp_id"].as_str().unwrap_or(&op.entity_id).to_string();
                                    adopt_created_checklist(conn, &temp_id, &existing.id, &existing.updated_at)?;
                                    // L3: the adopted existing list is the server copy; record verify.
                                    verify_checklists.insert(existing.id.clone(), ChecklistVerifyExpected {
                                        is_delete: false,
                                        title: existing.title.clone(),
                                        category: existing.category.clone(),
                                    });
                                    Ok(())
                                }
                                None => {
                                    match post_create_checklist(conn, client, &payload, &op.entity_id).await {
                                        Ok(new_id) => {
                                            verify_checklists.insert(new_id, ChecklistVerifyExpected {
                                                is_delete: false,
                                                title: payload["title"].as_str().unwrap_or("").to_string(),
                                                category: payload["category"].as_str().unwrap_or("Uncategorized").to_string(),
                                            });
                                            Ok(())
                                        }
                                        Err(e) => Err(e),
                                    }
                                }
                            }
                        }
                    } else {
                        match post_create_checklist(conn, client, &payload, &op.entity_id).await {
                            Ok(new_id) => {
                                verify_checklists.insert(new_id, ChecklistVerifyExpected {
                                    is_delete: false,
                                    title: payload["title"].as_str().unwrap_or("").to_string(),
                                    category: payload["category"].as_str().unwrap_or("Uncategorized").to_string(),
                                });
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    }
                }
                ("checklist", "update") => {
                    // L1 server-master guard (stage-2, leaf-Q HIGH): the
                    // checklist envelope PUT used to be blind — an offline
                    // rename clobbered a newer server rename. Judge against the
                    // live catalog like the note/update guard: full-field
                    // idempotency already-satisfied → consume; server moved
                    // past the edit clock → adopt; else replay.
                    // (closure-4 round, rule-3 verdict VIOLATED → fixed): the
                    // edit clock is captured AT FIRST SIGHT (a chained op must
                    // not read the stamp an earlier same-cycle adopt left
                    // behind) and intermediates of a same-list op chain are
                    // consumed outbox-SQL-only — the note guard's laws 1/1a
                    // mirrored for the envelope.
                    let state = guard
                        .get_or_insert_with(|| SyncGuardState {
                            stamps: std::collections::HashMap::new(),
                            catalog_failed: false,
                        });
                    let key = ("checklist".to_string(), op.entity_id.clone());
                    if !state.stamps.contains_key(&key) {
                        let stamp: Option<String> = checklists::get_checklist(conn, &op.entity_id)?.and_then(|c| c.updated_at);
                        state.stamps.insert(key.clone(), stamp);
                    }
                    if state.catalog_failed {
                        Err(AppError::Other("defer cycle: checklist catalog already failed this cycle — deferring".into()))
                    } else {
                        // rule (1) chain convergence: a later pending envelope
                        // update for the same list consumes THIS op without
                        // any row write or server write.
                        let later: i64 = conn.query_row(
                            "SELECT COUNT(*) FROM outbox WHERE state='pending' AND entity='checklist'
                             AND entity_id=?1 AND op_type='update' AND seq>?2",
                            rusqlite::params![op.entity_id, op.seq],
                            |r| r.get(0),
                        )?;
                        if later > 0 {
                            Ok(())
                        } else {
                            let row_present = checklists::get_checklist(conn, &op.entity_id)?.is_some();
                            if !row_present {
                                // GUARD-ABLE-ONLY (mirrors the note guard's rule 0): a
                                // queued envelope edit without its local row (legacy ops)
                                // replays; the PUT's own error rules own it — no catalog
                                // fetch is spent on an unguardable op.
                                match client.update_checklist(
                                    &op.entity_id,
                                    payload["title"].as_str().unwrap_or(""),
                                    payload["category"].as_str().unwrap_or("Uncategorized"),
                                ).await {
                                    Ok(()) => {
                                        let tx = conn.transaction()?;
                                        checklists::mark_list_synced(&tx, &op.entity_id, &chrono::Utc::now().to_rfc3339())?;
                                        tx.commit()?;
                                        // L3 verify-after-write.
                                        verify_checklists.insert(op.entity_id.clone(), ChecklistVerifyExpected {
                                            is_delete: false,
                                            title: payload["title"].as_str().unwrap_or("").to_string(),
                                            category: payload["category"].as_str().unwrap_or("Uncategorized").to_string(),
                                        });
                                        Ok(())
                                    }
                                    Err(e) => Err(e),
                                }
                            } else {
                                match client.get_checklists().await {
                                    Err(_) => Err(AppError::Other("defer cycle: checklist catalog unreachable — refusing a blind envelope PUT".into())),
                                    Ok(list) => match list.into_iter().find(|c| c.id == op.entity_id) {
                                        None => {
                                            // server list gone: the PUT's own 404 rules own it
                                            match client.update_checklist(
                                                &op.entity_id,
                                                payload["title"].as_str().unwrap_or(""),
                                                payload["category"].as_str().unwrap_or("Uncategorized"),
                                            ).await {
                                                Ok(()) => {
                                                    let tx = conn.transaction()?;
                                                    checklists::mark_list_synced(&tx, &op.entity_id, &chrono::Utc::now().to_rfc3339())?;
                                                    tx.commit()?;
                                                    // L3 verify-after-write.
                                                    verify_checklists.insert(op.entity_id.clone(), ChecklistVerifyExpected {
                                                        is_delete: false,
                                                        title: payload["title"].as_str().unwrap_or("").to_string(),
                                                        category: payload["category"].as_str().unwrap_or("Uncategorized").to_string(),
                                                    });
                                                    Ok(())
                                                }
                                                Err(e) => Err(e),
                                            }
                                        }
                                        Some(server) => {
                                            let title = payload["title"].as_str().unwrap_or("");
                                            let category = payload["category"].as_str().unwrap_or("Uncategorized");
                                            if server.title.trim() == title.trim() && server.category.trim() == category.trim() {
                                                // idempotent: the server already carries this envelope
                                                checklists::mark_list_synced(conn, &op.entity_id, &server.updated_at)?;
                                                // L3 verify-after-write.
                                                verify_checklists.insert(op.entity_id.clone(), ChecklistVerifyExpected {
                                                    is_delete: false,
                                                    title: title.to_string(),
                                                    category: category.to_string(),
                                                });
                                                Ok(())
                                            } else {
                                                // (closure-4, rule-3 fix): the edit clock is the
                                                // CAPTURED first-sight stamp, never the row's
                                                // maybe-restamped one.
                                                let row_clock: Option<String> = state
                                                    .stamps
                                                    .get(&key)
                                                    .cloned()
                                                    .flatten();
                                                if !notes::local_stamp_not_older(row_clock.as_deref(), &server.updated_at) {
                                                    // the server wrote AFTER this edit: yield + adopt
                                                    checklists::adopt_server(conn, &server)?;
                                                    // L3 verify-after-write.
                                                    verify_checklists.insert(op.entity_id.clone(), ChecklistVerifyExpected {
                                                        is_delete: false,
                                                        title: payload["title"].as_str().unwrap_or("").to_string(),
                                                        category: payload["category"].as_str().unwrap_or("Uncategorized").to_string(),
                                                    });
                                                    Ok(())
                                                } else {
                                                    match client.update_checklist(&op.entity_id, title, category).await {
                                                        Ok(()) => {
                                                            let tx = conn.transaction()?;
                                                            checklists::mark_list_synced(&tx, &op.entity_id, &server.updated_at)?;
                                                            tx.commit()?;
                                                            // L3 verify-after-write.
                                                            verify_checklists.insert(op.entity_id.clone(), ChecklistVerifyExpected {
                                                                is_delete: false,
                                                                title: payload["title"].as_str().unwrap_or("").to_string(),
                                                                category: payload["category"].as_str().unwrap_or("Uncategorized").to_string(),
                                                            });
                                                            Ok(())
                                                        }
                                                        Err(e) => Err(e),
                                                    }
                                                }
                                            }
                                        }
                                    },
                                }
                            }
                        }
                    }
                }
                ("checklist", "delete") => match client.delete_checklist(&op.entity_id).await {
                    Ok(()) => {
                        verify_checklists.insert(op.entity_id.clone(), ChecklistVerifyExpected { is_delete: true, title: String::new(), category: String::new() });
                        Ok(())
                    }
                    // L1 idempotent delete (mirror of notes)
                    Err(AppError::Api { status: 404 | 410, .. }) => {
                        verify_checklists.insert(op.entity_id.clone(), ChecklistVerifyExpected { is_delete: true, title: String::new(), category: String::new() });
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                ("checklist_item", "create") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_parent_path(conn, &snap.items, &payload, &mut claims) {
                        Ok(parent_path) => {
                            // L1 create idempotency (stage-2, leaf-Q HIGH): a
                            // RETRY whose first POST may have landed must not
                            // duplicate the card — fingerprint on text+status
                            // within the intended parent.
                            if op.attempts >= 1 {
                                let flat = items::flatten(&snap.items);
                                let want_status = payload["status"].as_str().map(|s| s.to_string());
                                let parent_prefix = parent_path.as_ref().map(|p| format!("{p}."));
                                let dup = flat.iter().find(|f| {
                                    f.text.trim() == payload["text"].as_str().unwrap_or("").trim()
                                        && match (&want_status, &f.status) {
                                            (Some(w), Some(s)) => s == w,
                                            (Some(_), None) => false,
                                            _ => true,
                                        }
                                        && match &parent_prefix {
                                            Some(prefix) => f.path.starts_with(prefix.as_str()),
                                            None => !f.path.contains('.'),
                                        }
                                });
                                if dup.is_some() {
                                    Ok(())
                                } else {
                                    client.create_item(
                                        &item_list_id,
                                        payload["text"].as_str().unwrap_or(""),
                                        parent_path.as_deref(),
                                        payload["status"].as_str(),
                                    ).await
                                }
                            } else {
                                client.create_item(
                                    &item_list_id,
                                    payload["text"].as_str().unwrap_or(""),
                                    parent_path.as_deref(),
                                    // kanban cards carry their create-time column (T2 ruling):
                                    // plain-list payloads have no status key -> as_str() -> None
                                    // -> body unchanged (Ruling D byte-identical).
                                    payload["status"].as_str(),
                                ).await
                            }
                        }
                        Err(e) => Err(e),
                    },
                    // closure-4 (rule-5 verdict PARTIALLY VIOLATED → fixed): a
                    // RETRIED create whose dedupe can't see the catalog DEFERS
                    // (keep pending, no attempt tick) — the error used to tick
                    // the ceiling and eventually re-POST the landed duplicate.
                    Err(e) if op.attempts >= 1 =>
                        Err(AppError::Other(format!("defer cycle: checklist item create retry cannot see the catalog ({e})"))),
                    Err(e) => Err(e),
                }
                ("checklist_item", "update") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_item_target(conn, &snap.items, payload["item_local_id"].as_str().unwrap_or(&op.entity_id), &mut claims, true) {
                        Ok(path) => match client.patch_item(&item_list_id, &path, payload["text"].as_str().unwrap_or("")).await {
                            Ok(()) => Ok(()),
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
                ("checklist_item", "check") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_item_target(conn, &snap.items, payload["item_local_id"].as_str().unwrap_or(&op.entity_id), &mut claims, false) {
                        Ok(path) => match client.check_item(&item_list_id, &path, payload["checked"].as_bool().unwrap_or(false)).await {
                            Ok(()) => Ok(()),
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
                ("checklist_item", "status") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_item_target(conn, &snap.items, payload["item_local_id"].as_str().unwrap_or(&op.entity_id), &mut claims, false) {
                        // text-verified (check-op class): a mis-targeted status move
                        // edits the wrong card — same hazard family as mis-targeted checks.
                        Ok(path) => match client.update_item_status(&item_list_id, &path, payload["status"].as_str().unwrap_or("todo")).await {
                            Ok(()) => Ok(()),
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
                ("checklist_item", "set_date") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_item_target(conn, &snap.items, payload["item_local_id"].as_str().unwrap_or(&op.entity_id), &mut claims, false) {
                        // text-verified (check-op class): a mis-targeted date write
                        // stamps a date on the WRONG card — same hazard family as
                        // mis-targeted checks/status moves.
                        Ok(path) => {
                            // T3 startDate extension: the payload key's PRESENCE decides.
                            // ABSENT (get() on a missing key) -> the existing single
                            // targetDate PATCH, byte-identical legacy wire behavior
                            // (pinned by item_set_date_ops_replay_as_target_date_patches).
                            // PRESENT (string OR null -> clear) -> targetDate FIRST
                            // (preserves the single-op semantics it extends), then
                            // startDate — both PATCHes ride the ONE resolved path from
                            // the ONE snapshot; either failing fails the op.
                            match payload.get("startDate") {
                                None => match client.update_item_target_date(
                                    &item_list_id, &path,
                                    // payload targetDate null/absent -> None -> PATCH null (clears)
                                    payload["targetDate"].as_str(),
                                ).await {
                                    Ok(()) => Ok(()),
                                    Err(e) => Err(e),
                                },
                                Some(_) => match client.update_item_target_date(
                                    &item_list_id, &path, payload["targetDate"].as_str(),
                                ).await {
                                    Ok(()) => match client.update_item_start_date(
                                        &item_list_id, &path, payload["startDate"].as_str(),
                                    ).await {
                                        Ok(()) => Ok(()),
                                        Err(e) => Err(e),
                                    },
                                    Err(e) => Err(e),
                                },
                            }
                        }
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
                // P8 card details: description/estimatedTime/priority are TEXT-VERIFIED
                // writes (check-op class — a mis-targeted detail write stamps the WRONG
                // card), so resolve_item_target passes update_arm=false like set_date;
                // each op then rides ONE single-field PATCH. Payload keys are exactly
                // what the arms read: description / estimatedTime / priority (null =
                // clear, key may be absent from legacy payloads = None = clear too);
                // estimatedTime travels as a JSON integer (i64) — a fractional value
                // can never appear (the command layer truncates), any non-integer
                // payload form maps to None -> upstream null (clear).
                ("checklist_item", "set_note_desc") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_item_target(conn, &snap.items, payload["item_local_id"].as_str().unwrap_or(&op.entity_id), &mut claims, false) {
                        Ok(path) => match client.update_item_description(
                            &item_list_id, &path,
                            // payload description null/absent -> None -> PATCH null (clears)
                            payload["description"].as_str(),
                        ).await {
                            Ok(()) => Ok(()),
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
                ("checklist_item", "set_est_time") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_item_target(conn, &snap.items, payload["item_local_id"].as_str().unwrap_or(&op.entity_id), &mut claims, false) {
                        Ok(path) => match client.update_item_estimated_time(
                            &item_list_id, &path,
                            // payload estimatedTime null/absent -> None -> PATCH null (clears)
                            payload["estimatedTime"].as_i64(),
                        ).await {
                            Ok(()) => Ok(()),
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
                ("checklist_item", "set_prio") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_item_target(conn, &snap.items, payload["item_local_id"].as_str().unwrap_or(&op.entity_id), &mut claims, false) {
                        Ok(path) => match client.update_item_priority(
                            &item_list_id, &path,
                            // payload priority null/absent -> None -> PATCH null (clears)
                            payload["priority"].as_str(),
                        ).await {
                            Ok(()) => Ok(()),
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
                ("checklist_item", "set_reminder") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_item_target(conn, &snap.items, payload["item_local_id"].as_str().unwrap_or(&op.entity_id), &mut claims, false) {
                        Ok(path) => {
                            // Stable id: the row's server_item_id FIRST — but only after the
                            // T3-I1 row-text cross-check. reconcile stamps server_item_id via
                            // its TEXT-AGNOSTIC path-match (its UPDATE never rewrites text), so
                            // a crossed server-side reorder can leave the row carrying the
                            // OTHER item's id while keeping its text. Trust the id only when
                            // the item now at the row's STAMPED server_path still has the row's
                            // text (the review's drift signature: row.text !=
                            // snapshot[server_path].text); on mismatch resolve by EXACT text
                            // scan over the snapshot items — unique match -> that item's id,
                            // zero or ambiguous -> sentinel conflict (existing "unresolved
                            // item op" classification). The snapshot-id fallback (row id
                            // ABSENT) stays ungated: it is the resolved path's own item
                            // (base-engine, invariant-7-sanctioned).
                            let local_id = payload["item_local_id"].as_str().unwrap_or(&op.entity_id).to_string();
                            let flat = items::flatten(&snap.items);
                            let snap_id = flat.iter().find(|f| f.path == path).and_then(|f| f.id.clone());
                            let crossed: AppResult<Option<String>> = match items::get(conn, &local_id)? {
                                Some(row) => match row.server_item_id.clone() {
                                    None => Ok(None),
                                    Some(id) => {
                                        let stamped_ok = row.server_path.as_deref()
                                            .and_then(|p| flat.iter().find(|f| f.path == p))
                                            .is_some_and(|f| f.text == row.text);
                                        if stamped_ok {
                                            Ok(Some(id))
                                        } else {
                                            let text_hits: Vec<&items::ServerItemFlat> = flat.iter()
                                                .filter(|f| f.text == row.text)
                                                .collect();
                                            match text_hits.len() {
                                                1 => Ok(text_hits[0].id.clone()),
                                                _ => Err(AppError::Other(format!(
                                                    "unresolved item op {local_id}: reminder row-id {id} failed the row-text cross-check ({} snapshot items match the row text)",
                                                    text_hits.len(),
                                                ))),
                                            }
                                        }
                                    }
                                },
                                None => Ok(None),
                            };
                            match crossed {
                                Ok(row_id) => match row_id.or(snap_id) {
                                    Some(id) => match client.set_item_reminder(
                                        &item_list_id, &id,
                                        // payload datetime null (clear) -> None -> DELETE
                                        payload["datetime"].as_str(),
                                    ).await {
                                        Ok(()) => Ok(()),
                                        Err(e) => Err(e),
                                    },
                                    None => Err(AppError::Other("unresolved item op: server does not expose stable item ids".into())),
                                },
                                Err(e) => Err(e),
                            }
                        }
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
                ("checklist_item", "delete") => match fetch_list_snapshot(client, &item_list_id).await {
                    Ok(snap) => match resolve_delete_target(conn, &snap.items, &payload, &mut claims) {
                        Ok(path) => match client.delete_item(&item_list_id, &path).await {
                            Ok(()) => {
                                items::delete_local(conn, payload["item_local_id"].as_str().unwrap_or(&op.entity_id))?;
                                Ok(())
                            }
                            // L1 idempotent delete: the card is already gone server-side
                            Err(AppError::Api { status: 404 | 410, .. }) => {
                                items::delete_local(conn, payload["item_local_id"].as_str().unwrap_or(&op.entity_id))?;
                                Ok(())
                            }
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
                ("checklist_item", "reorder") => match reorder_endpoint_replay(conn, client, &item_list_id, &payload).await {
                    Ok(()) => Ok(()),
                    Err(e) => Err(e),
                }
                _ => Err(crate::error::AppError::Other(format!("unknown op {}/{}", op.entity, op.op_type))),
            };
            match result {
                Ok(()) => {
                    outbox::mark_done(conn, op.seq)?;
                    stats.pushed += 1;
                }
                // client-error refusals are permanent for this op as-written:
                // 400 "Permission denied" (shared item the api user can't edit,
                // vanished grant, ...) would otherwise stay pending forever AND
                // the FIFO stop below would block every op queued behind it.
                // The REAL status/body ride the stored error (audit 2026-12-07:
                // the synthesized Api{status:0, "gone"} placeholder discarded
                // them, leaving the conflict UI without an actionable reason).
                Err(e) if matches!(&e, AppError::Api { status: 400 | 403 | 404 | 409 | 410, .. }) => {
                    outbox::mark_conflict(conn, op.seq, &e.to_string())?;
                    stats.conflicts += 1;
                }
                Err(e) if e.to_string().starts_with("unknown op") => {
                    outbox::mark_conflict(conn, op.seq, &e.to_string())?;
                    stats.conflicts += 1;
                }
                // (ruled 2026-09-17): an item op whose target can't be resolved is a CONFLICT
                // (state='conflict', UI offers keep-mine/take-server) — string-sentinel
                // precedent per the unknown-op arm.
                Err(e) if e.to_string().starts_with("unresolved item op") => {
                    outbox::mark_conflict(conn, op.seq, &e.to_string())?;
                    stats.conflicts += 1;
                }
                // L1 catalog law (stage-2, leaf-Q MEDIUM): a preflight/snapshot
                // fetch that failed means we could not SEE a raced writer — a
                // blind write here is the exact clobber hazard. The op is kept
                // pending with NO attempt tick and the cycle ends; everything
                // converges on a clean cycle.
                Err(e) if e.to_string().starts_with("defer cycle") => {
                    return Ok(stats);
                }
                Err(e) => {
                    outbox::record_attempt(conn, op.seq, &e.to_string())?;
                    // transient error: stop FIFO replay this run
                    return Ok(stats);
                }
            }
        }
    }
    Ok(stats)
}

/// POST the checklist-create payload; on success remap the local temp id the
/// same way the legacy inline arm did (single transaction, FK deferred).
/// `fallback_old_id` = op.entity_id (the legacy temp-id fallback).
/// Returns the server checklist id for L3 verify-after-write batching.
async fn post_create_checklist(conn: &mut Connection, client: &JottyClient, payload: &serde_json::Value, fallback_old_id: &str) -> AppResult<String> {
    match client.create_checklist(
        payload["title"].as_str().unwrap_or(""),
        payload["category"].as_str().unwrap_or("Uncategorized"),
    ).await {
        Ok(created) => {
            let temp_id = payload["temp_id"].as_str().unwrap_or(fallback_old_id).to_string();
            adopt_created_checklist(conn, &temp_id, &created.id, &created.updated_at)?;
            Ok(created.id.clone())
        }
        Err(e) => Err(e),
    }
}

/// Bind a created checklist's server id onto a local temp-id row (both the
/// fresh-create path and the retry-fingerprint adopt path converge here).
fn adopt_created_checklist(conn: &mut Connection, temp_id: &str, new_id: &str, server_updated_at: &str) -> AppResult<()> {
    let tx = conn.transaction()?;
    tx.execute_batch("PRAGMA defer_foreign_keys=ON")?;
    tx.execute("UPDATE checklists SET id=?2, dirty=0 WHERE id=?1", rusqlite::params![temp_id, new_id])?;
    tx.execute("UPDATE checklists SET updated_at=?2 WHERE id=?1", rusqlite::params![new_id, server_updated_at])?;
    tx.execute("UPDATE checklist_items SET checklist_id=?2 WHERE checklist_id=?1", rusqlite::params![temp_id, new_id])?;
    tx.execute("UPDATE outbox SET payload=json_set(payload, '$.checklist_id', ?2) WHERE state='pending' AND json_extract(payload, '$.checklist_id')=?1", rusqlite::params![temp_id, new_id])?;
    tx.execute("DELETE FROM lists_fts WHERE id=?1", rusqlite::params![temp_id])?;
    outbox::remap_entity_id(&tx, "checklist", temp_id, new_id)?;
    tx.commit()?;
    Ok(())
}

async fn fetch_list_snapshot(client: &JottyClient, list_id: &str) -> AppResult<crate::jotty::models::ServerChecklist> {
    // v1 correctness rule: re-fetch the catalog before EACH item op's resolve —
    // index paths drift under concurrent edits, stored paths go stale.
    let lists = client.get_checklists().await?;
    lists
        .into_iter()
        .find(|c| c.id == list_id)
        .ok_or_else(|| AppError::Api { status: 404, body: format!("checklist {list_id} absent from index during item replay") })
}

async fn close_item_group(conn: &Connection, client: &JottyClient, list_id: &str) -> AppResult<()> {
    // group end: one re-fetch, reconcile that list, then mark synced with the server
    // updatedAt (LWW binding note: push WRITES timestamps, never COMPARES them).
    // A failed group-end fetch does NOT abort the run (unlike the pull's catalog rule —
    // no tombstone pass depends on it; ops are already done/conflicted): skip the
    // reconcile + mark_list_synced, the next pull imports server state. (T11's
    // checklist_create test pins this: its mock has no GET /api/checklists route.)
    if let Ok(lists) = client.get_checklists().await {
        if let Some(c) = lists.iter().find(|c| c.id == list_id) {
            items::reconcile(conn, list_id, &items::flatten(&c.items))?;
            // T3 (R-rec-5): recurrence sweep AFTER the group-close reconcile,
            // BEFORE mark_list_synced — a server-checked recurring card rolls
            // the moment its group lands. Non-fatal: a sweep failure NEVER
            // fails the push run (warn and carry on).
            if let Err(e) = crate::db::recurrence::sweep(conn, chrono::Utc::now()) {
                log::warn!("recurrence sweep after group close: {e}");
            }
            checklists::mark_list_synced(conn, list_id, &c.updated_at)?;
        }
    }
    Ok(())
}

// Review ruling 2026-09-17: per-op target resolution over (item_local_id, path,
// text@path-at-claim) claims, shared by resolve_item_target (update/check/delete arms)
// and resolve_parent_path (create arm).
// (a) PRUNE: a claim whose (path, text@path) no longer matches the FRESH snapshot is
//     released — the claimed server item moved/changed, and a stale claim must not
//     block a different item now at that path.
// (b) IDENTITY: a surviving own claim resolves WITHOUT text equality in EVERY arm —
//     the own-claim memo stays all-arm (check→uncheck of the SAME item must keep
//     replaying at its path). The row's stored server_path hit, by contrast, is
//     UPDATE-ARM-ONLY (fix round 2, re-review N1): check/delete/create-parent ops at a
//     present-but-drifted stored path must fall through to the text fallback (baseline
//     6f9702d semantics — resolve()'s fast path is text-validated), never resolve a
//     drifted path without text verification. The claim for this item is (re)recorded
//     with the snapshot text at the resolved path either way.
// (c) FALLBACK: resolve() sees only OTHER items' claim paths (resolve.rs untouched);
//     two DIFFERENT identical-text items still never share a server item within a run.
fn resolve_with_claims(
    item_local_id: &str,
    server_path: Option<&str>,
    server_item_id: Option<&str>,
    text: &str,
    snap_items: &[ServerItem],
    claims: &mut Vec<(String, String, String)>,
    update_arm: bool,
) -> Option<String> {
    let flat = items::flatten(snap_items);
    let text_at = |p: &str| flat.iter().find(|f| f.path == p).map(|f| f.text.clone());
    // (a) snapshot pruning
    claims.retain(|(_, p, t)| flat.iter().any(|f| f.path == *p && f.text == *t));
    // (b) own-claim memo
    if let Some((p, t)) = claims
        .iter()
        .find(|(id, _, _)| id == item_local_id)
        .and_then(|(_, p, _)| text_at(p).map(|t| (p.clone(), t)))
    {
        claims.retain(|(id, _, _)| id != item_local_id);
        claims.push((item_local_id.to_string(), p.clone(), t));
        return Some(p);
    }
    // (b) stored-path identity hit — UPDATE-ARM-ONLY (fix round 2, re-review N1:
    // check/delete/create-parent ops at a present-but-drifted stored path fall through
    // to the text fallback below; only the update arm may patch without text equality)
    // stage-2 (leaf-Q MEDIUM, wrong-card class): the path tenant must also carry
    // the row's server_item_id when BOTH are known — a replaced card (deleted +
    // re-added at the same index) gets a NEW id; patching through the stale path
    // targeted the WRONG card. Id mismatch falls through to the text fallback
    // (and to conflict when the renamed target cannot be re-resolved), which is
    // exactly the check-arm's proven discipline.
    if update_arm {
        if let Some(p) = server_path {
            if let Some(f) = flat.iter().find(|f| f.path == p) {
                let id_ok = match (server_item_id, &f.id) {
                    (Some(row_id), Some(snapshot_id)) => snapshot_id == row_id,
                    _ => true, // either side id-less: cannot verify, legacy behavior
                };
                if id_ok {
                    if let Some(t) = Some(f.text.clone()) {
                        claims.retain(|(id, _, _)| id != item_local_id);
                        claims.push((item_local_id.to_string(), p.to_string(), t));
                        return Some(p.to_string());
                    }
                }
            }
        }
    }
    // (c) text fallback against OTHER items' claims only
    let mut claimed: Vec<String> = claims
        .iter()
        .filter(|(id, _, _)| id != item_local_id)
        .map(|(_, p, _)| p.clone())
        .collect();
    let found = resolve(snap_items, server_path, text, &mut claimed);
    if let Some(p) = &found {
        if let Some(t) = text_at(p) {
            claims.retain(|(id, _, _)| id != item_local_id);
            claims.push((item_local_id.to_string(), p.clone(), t));
        }
    }
    found
}

fn resolve_item_target(
    conn: &Connection,
    snap_items: &[ServerItem],
    item_local_id: &str,
    claims: &mut Vec<(String, String, String)>,
    update_arm: bool,
) -> AppResult<String> {
    let row = items::get(conn, item_local_id)?
        .ok_or_else(|| AppError::Other(format!("unresolved item op {item_local_id}")))?;
    // F1 (review ruling 2026-09-17, update arm ONLY): a stored path that has VANISHED
    // from the fresh snapshot must not text-fallback for a patch (the row text is the
    // NEW text — a rename's target cannot be safely re-resolved) → sentinel conflict
    // directly. server_path None (created offline; its create replayed earlier this
    // run) keeps the normal text fallback below — bounded edge, may conflict.
    if update_arm {
        if let Some(p) = row.server_path.as_deref() {
            if !items::flatten(snap_items).iter().any(|f| f.path == p) {
                return Err(AppError::Other(format!("unresolved item op {item_local_id}")));
            }
        }
    }
    resolve_with_claims(
        item_local_id,
        row.server_path.as_deref(),
        row.server_item_id.as_deref(),
        &row.text,
        snap_items,
        claims,
        update_arm,
    )
    .ok_or_else(|| AppError::Other(format!("unresolved item op {item_local_id}")))
}

/// Delete-arm resolver, v0.21.3: the row is gone at replay time (delete_item_inner
/// removed it when enqueueing), so the op's own snapshot is the authority:
/// stored-path identity hit in the fresh snapshot first, then a UNIQUE text match.
/// Both miss -> a conflict that names the card (not an internal id).
fn resolve_delete_target(
    conn: &Connection,
    snap_items: &[ServerItem],
    payload: &serde_json::Value,
    claims: &mut Vec<(String, String, String)>,
) -> AppResult<String> {
    let item_local_id = payload["item_local_id"].as_str().unwrap_or("");
    let snap_text = payload["snapshot"]["text"].as_str();
    // row somehow still present (older enqueue path) -> the normal resolve
    if let Ok(Some(row)) = items::get(conn, item_local_id) {
        if let Some(p) = resolve_with_claims(
            item_local_id,
            row.server_path.as_deref(),
            row.server_item_id.as_deref(),
            &row.text,
            snap_items,
            claims,
            false,
        ) {
            return Ok(p);
        }
    }
    if let Some(p) = payload["snapshot"]["server_path"].as_str() {
        if !p.is_empty() {
            // delete arm: a stored-path hit REQUIRES the item at that path to still
            // carry the snapshot text — paths shift under peer edits (crossed-drift
            // class), and a delete to the wrong card is not recoverable.
            let at_path = items::flatten(snap_items).into_iter().find(|f| f.path == p);
            if let Some(f) = at_path {
                let drifted = snap_text.is_none_or(|t| t != f.text);
                if drifted {
                    return Err(AppError::Other(format!(
                        "unresolved item op {item_local_id}: the card this delete was queued for has drifted on the server (path {p} now holds \"{}\"); take server to dismiss, keep the server copy", f.text
                    )));
                }
                return Ok(p.to_string());
            }
        }
    }
    if let Some(t) = snap_text {
        let flat = items::flatten(snap_items);
        let text_hits: Vec<&crate::db::items::ServerItemFlat> =
            flat.iter().filter(|f| f.text == t).collect();
        if text_hits.len() == 1 {
            return Ok(text_hits[0].path.clone());
        }
        if text_hits.is_empty() {
            return Err(AppError::Other(format!(
                "unresolved item op {item_local_id}: card \"{t}\" no longer exists on the server (deleted or archived elsewhere)"
            )));
        }
        return Err(AppError::Other(format!(
            "unresolved item op {item_local_id}: cannot locate \"{t}\" — {n} cards on the board now share that text; resolve manually on the server, then take server here",
            n = text_hits.len()
        )));
    }
    Err(AppError::Other(format!(
        "unresolved item op {item_local_id}: no resolve snapshot on this delete op"
    )))
}

fn resolve_parent_path(
    conn: &Connection,
    snap_items: &[ServerItem],
    payload: &serde_json::Value,
    claims: &mut Vec<(String, String, String)>,
) -> AppResult<Option<String>> {
    let Some(parent_local_id) = payload["parent_local_id"].as_str() else {
        return Ok(None); // top-level create
    };
    let row = items::get(conn, parent_local_id)?
        .ok_or_else(|| AppError::Other(format!("unresolved item op {parent_local_id}")))?;
    // parent synced -> TEXT fallback via the shared helper (the stored-path identity
    // hit is UPDATE-ARM-ONLY, fix round 2 re-review N1 — fix round 1's "parent synced
    // -> stored path identity hit" note is superseded; a drifted parent path must
    // text-verify); parent also new -> its create op replayed earlier in FIFO (Task 14
    // enqueue order) — the same text fallback resolves it from the snapshot.
    resolve_with_claims(
        parent_local_id,
        row.server_path.as_deref(),
        row.server_item_id.as_deref(),
        &row.text,
        snap_items,
        claims,
        false,
    )
    .map(Some)
    .ok_or_else(|| AppError::Other(format!("unresolved item op {parent_local_id}")))
}

/// #11 (2026-12-11): non-destructive replay of a queued reorder via the
/// upstream `PUT /api/checklists/{id}/items/reorder` endpoint (1.25.0+;
/// live-probed on 1.28.0 — stable ids are preserved, a moved parent carries
/// its subtree, completed/targetDate ride along; child anchors NEST, so
/// anchoring stays top-level-only). The desired top-level order comes from
/// the queued payload (local ids); each desired row resolves to a stable
/// server id (server_item_id first, exact stored text second); rows mapped
/// by text adopt the stable id for future resolves. ANY unresolvable row
/// falls back to the destructive `rebuild_replay` BEFORE any endpoint call
/// (locked design default: never partly reordered).
async fn reorder_endpoint_replay(
    conn: &Connection,
    client: &JottyClient,
    list_id: &str,
    payload: &serde_json::Value,
) -> AppResult<()> {
    let ordered: Vec<String> = payload["ordered_top_level_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let rows = items::list_for_checklist(conn, list_id)?;
    // M1-guard equivalent (rebuild pre-wipe ruling): every top-level local row
    // must appear in the payload's ordered ids — else sentinel conflict before
    // any call.
    if rows
        .iter()
        .any(|r| r.parent_id.is_none() && !ordered.contains(&r.local_id))
    {
        return Err(AppError::Other(format!(
            "unresolved item op {list_id} (reorder payload missing a top-level row)"
        )));
    }
    let snap = fetch_list_snapshot(client, list_id).await?;
    // snapshot top-level rows in server position order
    let server_top: Vec<(Option<&String>, &String)> = snap
        .items
        .iter()
        .map(|it| (it.id.as_ref(), &it.text))
        .collect();

    // map desired rows -> stable server ids
    let mut want: Vec<String> = Vec::with_capacity(ordered.len());
    let mut adopt: Vec<(String, String)> = Vec::new(); // (local_id, stable id) for text-mapped rows
    for local_id in &ordered {
        let row = rows
            .iter()
            .find(|r| r.parent_id.is_none() && &r.local_id == local_id)
            .ok_or_else(|| {
                AppError::Other(format!(
                    "unresolved item op {list_id} (reorder payload missing a top-level row)"
                ))
            })?;
        let by_id = match row.server_item_id.as_ref() {
            // drift cross-check (review finding, reconcile identity law): a
            // stamped stable id is trusted ONLY while the snapshot item holding
            // that id still carries the row's text — a crossed/migrated stamp
            // must NOT steer the endpoint at another item.
            Some(sid) => server_top
                .iter()
                .find(|(other, _)| other.map(|o| o.as_str()) == Some(sid.as_str()))
                .filter(|(_, text)| text.as_str() == row.text.as_str())
                .and_then(|(sid, _)| sid.as_deref().map(|s| s.to_string())),
            None => None,
        };
        // the id arm rejected/mismatched -> exact-text heal (also CORRECTS a
        // crossed stamp for the future by adopting the text-resolved id)
        let stable = match by_id {
            Some(sid) => (Some(sid), false),
            None => {
                let text_hit = server_top
                    .iter()
                    .find(|(_, text)| text.as_str() == row.text.as_str())
                    .and_then(|(sid, _)| sid.as_deref().map(|s| s.to_string()));
                let via_text = text_hit.is_some();
                (text_hit, via_text)
            }
        };
        match stable {
            (Some(sid), via_text) => {
                if row.server_item_id.is_none() || via_text {
                    adopt.push((row.local_id.clone(), sid.clone()));
                }
                want.push(sid);
            }
            // locked default: unresolvable -> the rebuild fallback, atomically
            (None, _) => return rebuild_replay(conn, client, list_id, payload).await,
        }
    }
    {
        let mut seen = std::collections::HashSet::new();
        if want.iter().any(|sid| !seen.insert(sid.clone())) {
            return Err(AppError::Other(format!(
                "unresolved item op {list_id} (duplicate stable id mapping in reorder payload)"
            )));
        }
    }

    let current: Vec<String> = server_top
        .iter()
        // id-less snapshot rows cannot be addressed by the endpoint: they are
        // excluded from anchors/derivation (a desired row mapping to one is
        // unresolvable and triggers the rebuild fallback — see `stable == None`)
        .filter_map(|(sid, _)| sid.as_deref().map(|s| s.to_string()))
        .collect();
    let steps = reorder_steps(&current, &want)?;
    for (active, over, before) in steps {
        client
            .reorder_item_move(list_id, &active, &over, before, false)
            .await?;
    }
    for (local_id, sid) in adopt {
        conn.execute(
            "UPDATE checklist_items SET server_item_id=?2 WHERE local_id=?1",
            rusqlite::params![local_id, sid],
        )?;
    }
    Ok(())
}

/// Minimal move sequence turning `current` (server top-level stable-id order)
/// into `want` (desired order): prefix-fixing simulation. Index `i` is fixed
/// once and never re-touched; each emitted step anchors on a TOP-LEVEL row
/// (position 0 anchors before the simulated current first item — upstream
/// child anchors nest, and these moves must stay top-level). Server rows that
/// are absent from `want` trail at the end (never deleted — the endpoint
/// replay is non-destructive by design).
fn reorder_steps(
    current: &[String],
    want: &[String],
) -> AppResult<Vec<(String, String, bool)>> {
    let mut sim: Vec<String> = current.to_vec();
    let mut steps: Vec<(String, String, bool)> = Vec::new();
    for (i, target) in want.iter().enumerate() {
        if sim.get(i) == Some(target) {
            continue;
        }
        let j = sim
            .iter()
            .position(|sid| sid == target)
            .ok_or_else(|| {
                AppError::Other("reorder target vanished from snapshot mid-derivation".into())
            })?;
        // the prefix [0..i) already equals want[0..i) and want entries are
        // unique/sourced from the snapshot, so j >= i strictly here
        let (anchor, before) = if i == 0 {
            (sim[0].clone(), true)
        } else {
            (want[i - 1].clone(), false)
        };
        sim.remove(j);
        sim.insert(i, target.clone());
        steps.push((target.clone(), anchor, before));
    }
    Ok(steps)
}

async fn rebuild_replay(
    conn: &Connection,
    client: &JottyClient,
    list_id: &str,
    payload: &serde_json::Value,
) -> AppResult<()> {
    // rebuild = fetch group snapshot -> delete every server item in REVERSE flatten order
    // (children before parents) -> re-create in local desired DFS order (top-level order
    // from the payload, children nested under their parents via parentIndex — never flat
    // ORDER BY position, R4) -> re-check recreated completed items.
    // M1 pre-wipe guard (review ruling 2026-09-17): every top-level local row must appear
    // in the payload's ordered ids; a stale/partial payload must become a sentinel
    // conflict BEFORE any client call, so the server list is never wiped by a payload we
    // cannot fully honor.
    let ordered: Vec<String> = payload["ordered_top_level_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let rows = items::list_for_checklist(conn, list_id)?;
    if rows
        .iter()
        .any(|r| r.parent_id.is_none() && !ordered.contains(&r.local_id))
    {
        return Err(AppError::Other(format!(
            "unresolved item op {list_id} (reorder payload missing a top-level row)"
        )));
    }
    let snap = fetch_list_snapshot(client, list_id).await?;
    let flat = items::flatten(&snap.items);
    for s in flat.iter().rev() {
        client.delete_item(list_id, &s.path).await?;
    }
    let dfs = desired_dfs_order(&ordered, &rows);
    for (text, _, parent_path, _) in &dfs {
        client.create_item(list_id, text, parent_path.as_deref(), None).await?;
    }
    for (_, completed, _, path) in &dfs {
        if *completed {
            client.check_item(list_id, path, true).await?;
        }
    }
    // NB ruling: clear dirty on this checklist's items BEFORE reconcile(empty) -> re-fetch
    // -> reconcile(new) at group end — reconcile step-2 adoption requires server_path IS
    // NULL and step-3 deletes only clean rows, so stale dirty rows would be skipped and
    // duplicated by fresh INSERTs (production reorder marks items dirty=1, T5).
    conn.execute("UPDATE checklist_items SET dirty=0 WHERE checklist_id=?1", [list_id])?;
    items::reconcile(conn, list_id, &[])?;
    Ok(())
}

fn desired_dfs_order(
    ordered_top: &[String],
    rows: &[items::ItemRow],
) -> Vec<(String, bool, Option<String>, String)> {
    // sibling order within a parent comes from stored positions (maintained by T5); the forbidden flat rebuild applies to TOP-LEVEL ordering only (R4: children follow parents via parent_id nesting)
    let mut children_of: std::collections::HashMap<String, Vec<usize>> = std::collections::HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        if let Some(p) = &r.parent_id {
            children_of.entry(p.clone()).or_default().push(i);
        }
    }
    let index_of: std::collections::HashMap<&str, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| (r.local_id.as_str(), i))
        .collect();
    let mut out: Vec<(String, bool, Option<String>, String)> = Vec::new();
    fn walk(
        level: &[usize],
        rows: &[items::ItemRow],
        children_of: &std::collections::HashMap<String, Vec<usize>>,
        parent_path: Option<&str>,
        out: &mut Vec<(String, bool, Option<String>, String)>,
    ) {
        for (i, &ri) in level.iter().enumerate() {
            let r = &rows[ri];
            let path = match parent_path {
                None => i.to_string(),
                Some(p) => format!("{p}.{i}"),
            };
            out.push((r.text.clone(), r.completed, parent_path.map(str::to_string), path.clone()));
            if let Some(kids) = children_of.get(&r.local_id) {
                walk(kids, rows, children_of, Some(&path), out);
            }
        }
    }
    let top: Vec<usize> = ordered_top.iter().filter_map(|id| index_of.get(id.as_str()).copied()).collect();
    walk(&top, rows, &children_of, None, &mut out);
    out
}

// checklist ops handled in same loop; shown as separate match arms — see tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{delete_item_inner, keep_mine_rowless_delete, list_conflicts_inner};
    use crate::db::{checklists, migrations, open};
    use crate::jotty::models::ServerChecklist;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn db() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("t.db")).unwrap();
        std::mem::forget(dir);
        migrations::run(&conn).unwrap();
        conn
    }

    #[tokio::test]
    async fn note_create_remaps_temp_id_and_pending_ops() {
        let s = MockServer::start().await;
        // the queued update op (remapped to srv-1) now passes the note guard:
        // the catalog (key "notes", per client.get_notes) carries srv-1 with an
        // OLD stamp → replay → PUT below.
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "notes": [{"id":"srv-1","title":"T","content":"c","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z","owner":"u"}]
            })))
            .mount(&s).await;
        Mock::given(method("POST")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"srv-1","title":"T","content":"c","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-02T00:00:00.000Z","owner":"u"}
            })))
            .mount(&s).await;
        // (binding ruling): one-op-per-fetch means the queued update op replays AFTER the
        // remap and targets srv-1 — it needs this PUT mock.
        Mock::given(method("PUT")).and(path("/api/notes/srv-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"srv-1","title":"T","content":"c2","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-03T00:00:00.000Z","owner":"u"}
            })))
            .mount(&s).await;
        let mut conn = db();
        let local = notes::insert_local(&conn, &notes::NewNote { title: "T".into(), content: "c".into(), category: "Home".into() }).unwrap();
        outbox::enqueue(&conn, "create", "note", &local.id, &serde_json::json!({"temp_id": local.id, "title":"T","content":"c","category":"Home"})).unwrap();
        // an update op queued behind create, referencing the temp id
        outbox::enqueue(&conn, "update", "note", &local.id, &serde_json::json!({"id": local.id, "title":"T","content":"c2","category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 2); // create + remapped update both replay (one op per fetch)
        let updated = notes::get(&conn, "srv-1").unwrap().unwrap();
        assert_eq!(updated.id, "srv-1");
        assert!(!updated.dirty);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        // (pre-review ruling): remap refreshes notes_fts — old temp-id row gone, new-id row searchable
        let fts: (String, i64) = conn.query_row(
            "SELECT id, (SELECT count(*) FROM notes_fts) FROM notes_fts WHERE notes_fts MATCH 'c'",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(fts, ("srv-1".into(), 1));
    }

    #[tokio::test]
    async fn checklist_update_yields_to_a_newer_server_envelope() {
        // stage-2 L1 (leaf-Q HIGH): the checklist envelope PUT used to be blind.
        // An offline rename (row stamp = edit clock 10:00) meets a server list
        // stamped 10:30 → the queued edit YIELDS: no PUT, the row adopts the
        // server envelope.
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"L1","title":"Server Title","category":"Work","type":"simple","items":[],"createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T10:30:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/L1"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('L1','Offline Rename','Work','simple','2026-12-15T10:00:00.000Z','2026-12-15T10:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "checklist", "L1", &serde_json::json!({"title":"Offline Rename","category":"Work"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1);
        let row = crate::db::checklists::get_checklist(&conn, "L1").unwrap().unwrap();
        assert_eq!(row.title, "Server Title", "the queued stale rename must yield to the master");
        assert!(!row.dirty);
    }

    #[tokio::test]
    async fn checklist_update_replays_when_the_server_has_not_moved() {
        // the edit is the newest thing in its lineage (server 09:00 < row clock
        // 10:00): the PUT fires and the server's post-PUT stamp syncs locally
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"L1","title":"Old","category":"Work","type":"simple","items":[],"createdAt":"2026-12-15T08:00:00.000Z","updatedAt":"2026-12-15T09:00:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/L1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true,"data":{"id":"L1","title":"Offline Rename","category":"Work","listType":"simple","items":[],"createdAt":"2026-12-15T08:00:00.000Z","updatedAt":"2026-12-15T11:00:00.000Z"}})))
            .expect(1)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('L1','Offline Rename','Work','simple','2026-12-15T08:00:00.000Z','2026-12-15T10:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "checklist", "L1", &serde_json::json!({"title":"Offline Rename","category":"Work"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1);
    }

    #[tokio::test]
    async fn checklist_update_server_already_matches_is_idempotent() {
        // full-field idempotency: the server ALREADY carries the envelope (a
        // crash-lost ack) → consume + sync to the server's stamp, zero PUT
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"L1","title":"Offline Rename","category":"Work","type":"simple","items":[],"createdAt":"2026-12-15T08:00:00.000Z","updatedAt":"2026-12-15T10:45:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/L1"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('L1','Offline Rename','Work','simple','2026-12-15T08:00:00.000Z','2026-12-15T10:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "checklist", "L1", &serde_json::json!({"title":"Offline Rename","category":"Work"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1);
        let row = crate::db::checklists::get_checklist(&conn, "L1").unwrap().unwrap();
        assert_eq!(row.updated_at, Some("2026-12-15T10:45:00.000Z".to_string()), "the server's stamp syncs without a write");
    }

    #[tokio::test]
    async fn checklist_create_retry_adopts_the_existing_server_list() {
        // stage-2 L1 (leaf-Q HIGH, duplicate class): a retried create whose
        // first POST may have landed never POSTs again — the catalog holds the
        // same title/category → the temp id remaps onto it.
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"srv-L1","title":"New List","category":"Work","type":"simple","items":[],"createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T10:05:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("POST")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('tmp-L1','New List','Work','simple','2026-12-15T10:00:00.000+00:00','2026-12-15T10:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "create", "checklist", "tmp-L1", &serde_json::json!({"temp_id":"tmp-L1","title":"New List","category":"Work"})).unwrap();
        outbox::record_attempt(&conn, 1, "lost response (seeded retry)").unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1);
        let row = crate::db::checklists::get_checklist(&conn, "srv-L1").unwrap();
        assert!(row.is_some(), "the temp id remapped onto the adopted server list");
        let pending: i64 = conn.query_row("SELECT COUNT(*) FROM outbox WHERE state='pending'", [], |r| r.get(0)).unwrap();
        assert_eq!(pending, 0);
    }

    #[tokio::test]
    async fn item_create_retry_does_not_duplicate_the_card() {
        // stage-2 L1 (leaf-Q HIGH): the create endpoint ack is text-only; a
        // retry whose POST may have landed fingerprint-matches the snapshot
        // (parent + text + status) and consumes without re-POSTing.
        let s = MockServer::start().await;
        // fetch_list_snapshot calls the WHOLE catalog (get_checklists) — b1
        // must be in it, with the card already present at a top-level path.
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"b1","title":"B","category":"Work","type":"simple","items":[{"id":"s1","text":"Buy milk","completed":false,"children":[]}],"createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T10:05:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("POST")).and(path("/api/checklists/b1/items"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('b1','B','Work','simple','2026-12-15T10:00:00.000+00:00','2026-12-15T10:00:00.000+00:00',1)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, text, position, server_path, dirty) VALUES ('it1','b1','Buy milk',0,'0',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "create", "checklist_item", "it1", &serde_json::json!({"checklist_id":"b1","item_local_id":"it1","text":"Buy milk"})).unwrap();
        outbox::record_attempt(&conn, 1, "lost response (seeded retry)").unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1);
        let pending: i64 = conn.query_row("SELECT COUNT(*) FROM outbox WHERE state='pending'", [], |r| r.get(0)).unwrap();
        assert_eq!(pending, 0, "the retried create consumed without re-POSTing");
    }

    #[tokio::test]
    async fn item_update_refuses_a_replaced_card_at_the_stored_path() {
        // stage-2 L1 (leaf-Q MEDIUM, wrong-card class): device B deleted the
        // card and added a DIFFERENT one at the same index — the stored path's
        // tenant id no longer matches the row's server_item_id, so the stored
        // path identity hit is refused; the text fallback cannot re-resolve a
        // rename's target → sentinel conflict (never a wrong-card PATCH).
        let s = MockServer::start().await;
        // the whole-catalog fetch must return b1 with the REPLACED card
        // (server_item_id NEW-ID ≠ the row's OLD-ID) at the same stored path.
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"b1","title":"B","category":"Work","type":"simple","items":[{"id":"NEW-ID","text":"Beta","completed":false,"status":null,"children":[]}],"createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T11:00:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("PATCH")).and(path("/api/checklists/b1/items/0"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('b1','B','Work','simple','2026-12-15T10:00:00.000+00:00','2026-12-15T10:00:00.000+00:00',1)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, text, position, server_path, server_item_id, dirty) VALUES ('it1','b1','New Text',0,'0','OLD-ID',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "checklist_item", "it1", &serde_json::json!({"checklist_id":"b1","item_local_id":"it1","text":"New Text"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.conflicts, 1, "an unresolvable rename target must conflict, never PATCH the wrong card");
    }

    #[tokio::test]
    async fn note_create_retry_defers_when_the_catalog_is_unreachable() {
        // closure-4 (rule-5): .ok() used to treat "cannot see" as "not there"
        // and re-POSTed the landed duplicate. The retry must DEFER instead.
        let s = MockServer::start().await; // no GET /api/notes
        Mock::given(method("POST")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true,"data":{"id":"dup","title":"T","content":"c","category":"Home","createdAt":"2026-01-02T00:00:00.000Z","updatedAt":"2026-01-02T00:00:00.000Z","owner":"u"}})))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('tmp-n','T','c','Home','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "create", "note", "tmp-n", &serde_json::json!({"temp_id":"tmp-n","title":"T","content":"c","category":"Home"})).unwrap();
        outbox::record_attempt(&conn, 1, "lost response (seeded retry)").unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 0, "a deferred retry is not consumed");
        let (state, attempts): (String, i64) = conn
            .query_row("SELECT state, attempts FROM outbox WHERE seq=1", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .unwrap();
        assert_eq!(state, "pending", "the deferred op stays queued");
        assert_eq!(attempts, 1, "a defer must NOT tick the attempts ceiling");
    }

    #[tokio::test]
    async fn item_create_retry_defers_when_the_catalog_is_unreachable() {
        // closure-4 (rule-5): the retried item create's dedupe needs the
        // snapshot; unreachable catalog → defer (the error used to tick the
        // attempts ceiling toward the conflict point — a lost POST then could
        // re-POST a duplicate before the ceiling tripped).
        let s = MockServer::start().await; // no GET /api/checklists
        Mock::given(method("POST")).and(path("/api/checklists/b1/items"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('b1','B','Work','simple','2026-12-15T10:00:00.000+00:00','2026-12-15T10:00:00.000+00:00',1)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, text, position, dirty) VALUES ('it1','b1','Buy milk',0,1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "create", "checklist_item", "it1", &serde_json::json!({"checklist_id":"b1","item_local_id":"it1","text":"Buy milk"})).unwrap();
        outbox::record_attempt(&conn, 1, "lost response (seeded retry)").unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 0);
        let attempts: i64 = conn.query_row("SELECT attempts FROM outbox WHERE seq=1", [], |r| r.get(0)).unwrap();
        assert_eq!(attempts, 1, "a defer must NOT tick the attempts ceiling");
    }

    #[tokio::test]
    async fn checklist_update_chain_final_op_yields_with_its_own_captured_clock() {
        // closure-4 (rule-3 fix fence): a chained pair of envelope edits whose
        // inter-op window contains a server write. Without first-sight capture,
        // the FINAL op reads the stamp the first op's ADOPT left behind and
        // REPLAYS its stale rename — the exact clobber the guard exists to stop.
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"L1","title":"Server Title","category":"Work","type":"simple","items":[],"createdAt":"2026-12-15T09:00:00.000Z","updatedAt":"2026-12-15T10:30:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/L1"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('L1','edit-B','Work','simple','2026-12-15T09:00:00.000+00:00','2026-12-15T10:05:00.000+00:00',1)",
            [],
        ).unwrap();
        // first edit 10:00 (an interim rename), queued BEFORE edit-B 10:05
        outbox::enqueue(&conn, "update", "checklist", "L1", &serde_json::json!({"title":"edit-A","category":"Work"})).unwrap();
        outbox::enqueue(&conn, "update", "checklist", "L1", &serde_json::json!({"title":"edit-B","category":"Work"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        // op-1 consumed as an intermediate (rule 1), op-2 YIELDED and adopted
        assert_eq!(stats.pushed, 2, "both ops consume without a server write");
        assert_eq!(stats.conflicts, 0);
        let row = crate::db::checklists::get_checklist(&conn, "L1").unwrap().unwrap();
        assert_eq!(row.title, "Server Title", "the stale rename never reaches the server");
        assert!(!row.dirty);
    }

    #[tokio::test]
    async fn checklist_create_remaps_and_update_pushes() {
        let s = MockServer::start().await;
        // the update op (title L2, remapped to srv-l) now passes the envelope
        // guard: catalog srv-l at the SAME stamp the create adopted (no server
        // movement) but a different title → full-field mismatch → replay PATCH.
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"srv-l","title":"L","category":"Home","type":"simple","items":[],"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("POST")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"srv-l","title":"L","category":"Home","type":"simple","items":[],"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/srv-l"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .mount(&s).await;
        let mut conn = db();
        let local = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        outbox::enqueue(&conn, "create", "checklist", &local.id, &serde_json::json!({"temp_id": local.id, "title":"L","category":"Home"})).unwrap();
        outbox::enqueue(&conn, "update", "checklist", &local.id, &serde_json::json!({"id": local.id, "title":"L2","category":"Home"})).unwrap();
        // (pre-review ruling 2026-09-17): an offline item on the temp list id + its op queued
        // behind — the create remap must move the item FK and rewrite pending item-op payloads.
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: local.id.clone(), parent_local_id: None, text: "i".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        outbox::enqueue(&conn, "check", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": local.id, "checked": true})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 2);
        assert!(checklists::get_checklist(&conn, "srv-l").unwrap().is_some());
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        // item FK moved with the list id; the unknown item op conflicts AFTER the remap rewrote its payload
        assert_eq!(stats.conflicts, 1);
        let item = crate::db::items::get(&conn, &it.local_id).unwrap().unwrap();
        assert_eq!(item.checklist_id, "srv-l");
        let op_payload: String = conn.query_row(
            "SELECT payload FROM outbox WHERE entity='checklist_item' AND state='conflict'", [], |r| r.get(0)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&op_payload).unwrap();
        assert_eq!(v["checklist_id"], "srv-l");
        // (review ruling 2026-09-17): the create remap deletes the stale temp-id lists_fts row
        // (written by insert_local -> items::fts_refresh under the TEMP id; permanent orphan otherwise)
        let stale_fts: i64 = conn.query_row("SELECT count(*) FROM lists_fts WHERE id=?1", [&local.id], |r| r.get(0)).unwrap();
        assert_eq!(stale_fts, 0);
    }

    /* ---- stale-op guard fences (2026-12-11 clobber report, message
       1580980199108120789): the android client updated a note on the server;
       the desktop replayed a queued stale update OVER it (and kept the row).
       The guard: a pending note/op chain converges to its LAST op; the op's
       base stamp comes from the row (server-clock domain — skew-free); the
       final op yields + adopts when the server moved past that base. ---- */

    #[tokio::test]
    async fn note_update_stale_op_yields_to_a_newer_server_copy() {
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "notes": [{"id":"n1","uuid":"n1","title":"phone-edit","content":"phone edit\n\nnew para","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T11:05:00.000Z","owner":"u"}]
            })))
            .mount(&s).await;
        let put = Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        // seed the row under the mock's server id directly (no temp uuid): the
        // guard resolves ops against the CATALOG by id
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('n1','T','desktop edit','Home','2026-12-15T10:00:00.000Z','2026-12-15T11:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"desktop edit", "category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await; // the expect(0) fence: no PUT ever fired
        let _ = &put;
        // pushed counts a CONSUMED op; the no-write fact is the expect(0) fence
        assert_eq!(stats.pushed, 1);
        let after = notes::get(&conn, "n1").unwrap().unwrap();
        // the server's verbatim copy adopted (spacing + real stamp), row clean
        assert_eq!(after.content, "phone edit\n\nnew para");
        assert_eq!(after.updated_at.as_deref(), Some("2026-12-15T11:05:00.000Z"));
        assert!(!after.dirty);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn preflight_yield_keeps_local_fields_the_server_did_not_touch() {
        // (closure round, fix B1): the yield previously adopted the server row
        // WHOLE, silently erasing a local title edit that coexisted with a
        // server content move. The 3-way yield must keep the edited field
        // (re-armed as dirty for the next push) and adopt only the moved field.
        let s = MockServer::start().await;
        // The catalog is STATEFUL: the PUT (survivor op) updates the server's
        // title, so the L3 verify readback sees the server's POST-write state —
        // a static catalog mock would make the verify "adopt" a pre-PUT stale
        // copy and look like a regression that is actually fixture noise.
        let server_title: Arc<std::sync::Mutex<String>> = Arc::new(std::sync::Mutex::new("Old Title".into()));
        let get_title = server_title.clone();
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(move |_: &_| {
                let t = get_title.lock().unwrap().clone();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    // server moved content to 12:00; title stays the shadow's title until the survivor PUT lands
                    "notes": [{"id":"n1","title":t,"content":"server content","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-12-15T12:00:00.000Z","owner":"u"}]
                }))
            })
            .mount(&s).await;
        let put_title = server_title.clone();
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(move |_: &_| {
                *put_title.lock().unwrap() = "New Title".into();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "success": true,
                    "data": {"id":"n1","title":"New Title","content":"server content","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-12-15T12:05:00.000Z","owner":"u"}
                }))
            })
            .expect(1)
            .mount(&s).await;
        let mut conn = db();
        // shadow says base = old title + old content (acked at 10:00)
        // row = title "New Title" (the local edit, un-acked) + old content
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty, deleted_at, dirty_epoch, server_shadow) VALUES ('n1','New Title','old content','Home','2026-01-01T00:00:00.000Z','2026-12-15T11:00:00.000+00:00',1,NULL,1,'{\"title\":\"Old Title\",\"content\":\"old content\",\"category\":\"Home\",\"updated_at\":\"2026-12-15T10:00:00.000Z\",\"ack_epoch\":1}')",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id":"n1","title":"New Title","content":"old content","category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 2, "stale op CONSUMES via the 3-way yield; the re-armed survivor PUTs the surviving field");
        let row = crate::db::notes::get(&conn, "n1").unwrap().unwrap();
        assert_eq!(row.title, "New Title", "the local title edit SURVIVES the server content move");
        assert_eq!(row.content, "server content", "the server content move adopts");
        assert!(!row.dirty, "the survivor op relayed the edit — clean after its ack");
        let pending: i64 = conn.query_row("SELECT COUNT(*) FROM outbox WHERE state='pending'", [], |r| r.get(0)).unwrap();
        assert_eq!(pending, 0, "the cycle settles: no yield-of-the-survivor loop");
        let conflicts: i64 = conn.query_row("SELECT COUNT(*) FROM outbox WHERE state='conflict'", [], |r| r.get(0)).unwrap();
        assert_eq!(conflicts, 0);
    }

    #[tokio::test]
    async fn note_update_replays_when_server_is_not_newer() {
        // server 10:55Z predates the row's 11:00 base -> normal replay wins.
        // L3 verify readback must return the post-PUT server copy; otherwise the
        // flush would adopt the stale 10:55 copy and overwrite the new stamp.
        let s = MockServer::start().await;
        let get_hits = Arc::new(AtomicUsize::new(0));
        let get_hits_clone = get_hits.clone();
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(move |_: &_| {
                let n = get_hits_clone.fetch_add(1, Ordering::SeqCst);
                let body = if n == 0 {
                    // preflight guard: server not newer, so we replay
                    serde_json::json!({
                        "notes": [{"id":"n1","uuid":"n1","title":"phone","content":"old server copy","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T10:55:00.000Z","owner":"u"}]
                    })
                } else {
                    // verify-after-write readback: the PUT's result
                    serde_json::json!({
                        "notes": [{"id":"n1","uuid":"n1","title":"T","content":"desktop edit","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T11:06:00.000Z","owner":"u"}]
                    })
                };
                ResponseTemplate::new(200).set_body_json(body)
            })
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({"content": "desktop edit"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"n1","title":"T","content":"desktop edit","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T11:06:00.000Z","owner":"u"}
            })))
            .expect(1)
            .mount(&s).await;
        let mut conn = db();
        // seeded under the mock's server id: the guard resolves ops against the catalog
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('n1','T','desktop edit','Home','2026-12-15T10:00:00.000Z','2026-12-15T11:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"desktop edit", "category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1);
        let after = notes::get(&conn, "n1").unwrap().unwrap();
        assert_eq!(after.updated_at.as_deref(), Some("2026-12-15T11:06:00.000Z")); // mark_synced stamps the PUT's server stamp
        assert!(!after.dirty);
    }

    #[tokio::test]
    async fn note_update_idempotent_when_server_already_carries_the_edit() {
        // trailing-trim-equal content = the server already has this edit:
        // consume + adopt without a PUT (and no churn on re-runs)
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "notes": [{"id":"n1","uuid":"n1","title":"T","content":"desktop edit\n","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T10:30:00.000Z","owner":"u"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        // seeded under the mock's server id: the guard resolves ops against the catalog
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('n1','T','desktop edit','Home','2026-12-15T10:00:00.000Z','2026-12-15T11:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"desktop edit", "category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1); // consumed, not sent
        let after = notes::get(&conn, "n1").unwrap().unwrap();
        assert_eq!(after.content, "desktop edit\n"); // verbatim server bytes
        assert!(!after.dirty);
    }

    #[tokio::test]
    async fn note_update_intermediate_ops_are_consumed_not_sent() {
        // a queued op chain converges to its LAST op: intermediates never hit
        // the server (their transient content can only widen the clobber
        // window) — the final op rides the normal guard.
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "notes": [{"id":"n1","uuid":"n1","title":"T","content":"v2","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T10:00:00.000Z","owner":"u"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        // seeded under the mock's server id; the base stamp = the server's own
        // 10:00Z: any server write after it yields
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('n1','T','v2','Home','2026-12-15T10:00:00.000Z','2026-12-15T10:00:00.000Z',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"v1", "category":"Home"})).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"v2", "category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 2); // both consumed, none sent
        let after = notes::get(&conn, "n1").unwrap().unwrap();
        assert_eq!(after.content, "v2"); // the final state survived
        assert!(!after.dirty);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn note_update_replays_on_a_non_rfc3339_server_stamp() {
        // fallback fence: an unparseable server stamp falls to the string
        // compare (the OLD LWW semantics): "1999…" string-sorts below the
        // local stamp -> server not newer -> replay, never a silent drop
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "notes": [{"id":"n1","uuid":"n1","title":"T","content":"old","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"1999-not-a-date","owner":"u"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"n1","title":"T","content":"new","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T11:06:00.000Z","owner":"u"}
            })))
            .expect(1)
            .mount(&s).await;
        let mut conn = db();
        // seeded under the mock's server id: the guard resolves ops against the catalog
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('n1','T','new','Home','2026-12-15T10:00:00.000Z','2026-12-15T11:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"new", "category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1);
    }

    #[tokio::test]
    async fn catalog_failure_defers_the_note_write_without_blind_replay() {
        // stage-2 L1 (leaf-Q MEDIUM, catalog law CHANGED): the old "plain replay
        // on a broken catalog" rule itself risked the clobber — the guard cannot
        // see a raced writer when its fetch fails. The write now DEFERS: kept
        // pending, NO attempt tick, zero server writes.
        let s = MockServer::start().await; // no GET /api/notes mock -> 404
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"n1","title":"T","content":"c","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T11:06:00.000Z","owner":"u"}
            })))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        // seeded under the mock's server id: the guard resolves ops against the catalog
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('n1','T','c','Home','2026-12-15T10:00:00.000Z','2026-12-15T11:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"c", "category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 0, "a deferred op is not consumed");
        let batch = outbox::next_batch(&conn, 10).unwrap();
        assert_eq!(batch.len(), 1, "the deferred op stays pending");
        assert_eq!(batch[0].attempts, 0, "a defer must NOT tick the attempts ceiling");
    }

    #[tokio::test]
    async fn note_update_title_only_edit_replays_even_when_content_matches_the_server() {
        // kimi round (HIGH adjudication): the original rule-4 gate compared
        // CONTENT ONLY — a title-only (or category-only) edit on an unchanged
        // body was "idempotent", adopted the server's STALE title and the edit
        // was lost even though the server never moved. The gate must match
        // everything the PUT would send.
        let s = MockServer::start().await;
        let get_hits = Arc::new(AtomicUsize::new(0));
        let get_hits_clone = get_hits.clone();
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(move |_: &_| {
                let n = get_hits_clone.fetch_add(1, Ordering::SeqCst);
                let body = if n == 0 {
                    // preflight: stale title proves this is a real replay
                    serde_json::json!({
                        "notes": [{"id":"n1","uuid":"n1","title":"Old","content":"Body","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T10:00:00.000Z","owner":"u"}]
                    })
                } else {
                    // verify readback: the PUT landed
                    serde_json::json!({
                        "notes": [{"id":"n1","uuid":"n1","title":"New","content":"Body","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T12:00:00.000Z","owner":"u"}]
                    })
                };
                ResponseTemplate::new(200).set_body_json(body)
            })
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"n1","title":"New","content":"Body","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T12:00:00.000Z","owner":"u"}
            })))
            .expect(1)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('n1','New','Body','Home','2026-12-15T10:00:00.000Z','2026-12-15T10:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"New", "content":"Body", "category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1); // the title edit REPLAYS (server never moved)
        let after = notes::get(&conn, "n1").unwrap().unwrap();
        assert_eq!(after.title, "New");
        assert!(!after.dirty);
    }

    #[tokio::test]
    async fn note_update_adopt_with_omitted_server_content_keeps_local_body() {
        // kimi round (MEDIUM): adopt_server must metadata-only merge when the
        // catalog omits content — the old unwrap_or_default blanked the body
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "notes": [{"id":"n1","uuid":"n1","title":"renamed","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T12:00:00.000Z","owner":"u"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('n1','T','precious body','Home','2026-12-15T10:00:00.000Z','2026-12-15T10:00:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"precious body", "category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1); // consumed without a server write
        let after = notes::get(&conn, "n1").unwrap().unwrap();
        assert_eq!(after.content, "precious body"); // body preserved
        assert_eq!(after.title, "renamed"); // metadata adopted
        assert!(!after.dirty);
    }

    #[tokio::test]
    async fn note_create_retry_fingerprint_adopts_the_existing_server_note() {
        // kimi design round (HIGH): a create whose first attempt REACHED the
        // server but lost its response must not POST twice — the retry
        // fingerprint-matches (title+category+content) and remaps to the
        // existing server note instead of creating a duplicate
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "notes": [{"id":"srv-1","uuid":"srv-1","title":"Foo","content":"body","category":"Work","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T10:05:00.000Z","owner":"u"}]
            })))
            .mount(&s).await;
        Mock::given(method("POST")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('temp-1','Foo','body','Work','2026-12-15T10:00:00.000Z','2026-12-15T10:00:00.000Z',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "create", "note", "temp-1", &serde_json::json!({"temp_id": "temp-1", "title":"Foo", "content":"body", "category":"Work"})).unwrap();
        // simulate a replayed-attempt state: attempts >= 1 (attempt 1 lost its response)
        conn.execute("UPDATE outbox SET attempts=1 WHERE entity_id='temp-1'", []).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 1); // consumed via adoption
        // remapped to the EXISTING server note — no duplicate
        let after = notes::get(&conn, "srv-1").unwrap().unwrap();
        assert!(!after.dirty);
        assert_eq!(after.title, "Foo");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn checklist_envelope_truth_wins_on_metadata_divergence() {
        // kimi design round (MEDIUM): a clean local list whose title/category
        // diverged from the server under the SAME stamp must adopt the
        // server's envelope (stamp-only gates pinned stale metadata)
        let conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','Stale Envelope','Home','simple','2026-01-01T00:00:00.000Z','2026-01-02T00:00:00.000Z',0)",
            [],
        ).unwrap();
        let note = ServerChecklist {
            id: "l1".into(),
            title: "Fresh Envelope".into(),
            category: "Work".into(),
            list_type: Some("simple".into()),
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: "2026-01-02T00:00:00.000Z".into(), // SAME stamp
            items: vec![],
            statuses: None,
        };
        assert!(checklists::upsert_list_from_server(&conn, &note).unwrap());
        let after = checklists::get_checklist(&conn, "l1").unwrap().unwrap();
        assert_eq!(after.title, "Fresh Envelope");
        assert_eq!(after.category, "Work");
    }

    #[tokio::test]
    async fn note_update_final_op_uses_its_own_edit_clock_despite_an_earlier_adoption() {
        // kimi closure-2 HIGH: an intermediate op's adopt_server RESTAMPS the
        // row to the server's then-current stamp; the final op's compare must
        // use ITS OWN edit clock captured BEFORE any adoption of this cycle.
        // Scenario: edits A@10:55 then B@11:01 (row stamp = 11:01); the server
        // writes 11:00:30 (S0 -> S1 across the two GETs, another device racing
        // between ops). Expected: A consumed (intermediate), B REPLAYS (its
        // 11:01 edit clock beats 11:00:30) — without the first-sight capture,
        // B would read the adopted 11:00 stamp and wrongly yield.
        let s = MockServer::start().await;
        let seq = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seq2 = std::sync::Arc::clone(&seq);
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(move |_req: &_| {
                let n = seq2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // A is intermediate: preflight consumes it WITHOUT a catalog fetch.
                // B's guard sees the "later" server copy (S1), then L3 verify
                // reads back the PUT result with edit-B.
                let (updated, content) = match n {
                    0 => ("2026-12-15T11:00:30.000Z", "phone edit"),
                    _ => ("2026-12-15T11:02:00.000Z", "edit-B"),
                };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "notes": [{"id":"n1","uuid":"n1","title":"T","content":content,"category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":updated,"owner":"u"}]
                }))
            })
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"n1","title":"T","content":"edit-B","category":"Home","createdAt":"2026-12-15T10:00:00.000Z","updatedAt":"2026-12-15T11:02:00.000Z","owner":"u"}
            })))
            .expect(1)
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO notes (id, title, content, category, created_at, updated_at, dirty) VALUES ('n1','T','edit-B','Home','2026-12-15T10:00:00.000Z','2026-12-15T11:01:00.000+00:00',1)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"edit-A", "category":"Home"})).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1", &serde_json::json!({"id": "n1", "title":"T", "content":"edit-B", "category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.pushed, 2); // A consumed (adopt), B REPLAYED and PUT
        let after = notes::get(&conn, "n1").unwrap().unwrap();
        assert_eq!(after.content, "edit-B"); // the FINAL edit survived the race
        assert!(!after.dirty);
    }

    #[tokio::test]
    async fn note_delete_404_consumes_as_an_idempotent_end_state_and_queue_continues() {
        // stage-2 L1: a delete whose target is ALREADY gone server-side (a
        // crash-lost ack, or another device got there first) is a NO-OP, not a
        // conflict — the desired end state exists; the queue keeps draining.
        let s = MockServer::start().await;
        Mock::given(method("DELETE")).and(path("/api/notes/gone-1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("nope"))
            .mount(&s).await;
        // (pre-dispatch scan ruling): wiremock answers UNMATCHED requests with 404, which
        // the impl maps to mark_conflict — gone-2 needs its own 500 mock so the run's stop
        // is the transient-error branch (record_attempt), not a second conflict.
        Mock::given(method("DELETE")).and(path("/api/notes/gone-2"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&s).await;
        let mut conn = db();
        outbox::enqueue(&conn, "delete", "note", "gone-1", &serde_json::json!({})).unwrap();
        outbox::enqueue(&conn, "delete", "note", "gone-2", &serde_json::json!({})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        // gone-1 consumed as done (the 404 end state); gone-2 → 500 → the FIFO stops
        assert_eq!(stats.pushed, 1);
        assert_eq!(stats.conflicts, 0);
        let batch = crate::db::outbox::next_batch(&conn, 10).unwrap();
        assert!(batch.iter().any(|o| o.entity_id == "gone-2"));
        let done_state: String = conn.query_row("SELECT state FROM outbox WHERE entity_id='gone-1'", [], |r| r.get(0)).unwrap();
        assert_eq!(done_state, "done");
    }

    #[tokio::test]
    async fn note_update_404_becomes_conflict_and_queue_continues() {
        let s = MockServer::start().await;
        // vanished target: note deleted server-side while locally dirty — brief line 20's
        // first-class case; the update arm must route it to mark_conflict (not an Err escape)
        Mock::given(method("PUT")).and(path("/api/notes/gone-1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("nope"))
            .mount(&s).await;
        // a delete op queued behind must still replay after the conflict (FIFO continues)
        Mock::given(method("DELETE")).and(path("/api/notes/gone-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .mount(&s).await;
        let mut conn = db();
        outbox::enqueue(&conn, "update", "note", "gone-1", &serde_json::json!({"id":"gone-1","title":"T","content":"c","category":"Home"})).unwrap();
        outbox::enqueue(&conn, "delete", "note", "gone-2", &serde_json::json!({})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1);
        assert_eq!(stats.pushed, 1);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn note_update_arm_passes_original_category() {
        // originalCategory passthrough: the update-arm payload may stamp the PRE-patch
        // category (update_note_inner) — the PUT body must carry it verbatim.
        let s = MockServer::start().await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"n1","title":"T","content":"c","category":"WORK","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-02T00:00:00.000Z","owner":"u"}
            })))
            .mount(&s).await;
        let mut conn = db();
        notes::insert_local(&conn, &notes::NewNote { title: "T".into(), content: "c".into(), category: "HOME".into() }).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1",
            &serde_json::json!({"title":"T","content":"c","category":"WORK","originalCategory":"HOME"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        // wiremock pitfall: an unmatched PUT would 404 → conflict; conflicts==0 pins the match.
        assert_eq!(stats.pushed, 1);
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        let reqs = s.received_requests().await.unwrap();
        let put_req = reqs.iter().find(|r| r.url.path() == "/api/notes/n1").expect("PUT request must exist");
        let body: serde_json::Value = serde_json::from_slice(put_req.body.as_slice()).unwrap();
        assert_eq!(body["originalCategory"], "HOME", "update arm must pass originalCategory through, body: {body}");
        assert_eq!(body.as_object().unwrap().len(), 4, "body: {body}");
    }

    #[tokio::test]
    async fn note_update_arm_without_original_category_omits_key() {
        // payload without originalCategory (pre-existing 3-key ops, e.g. queued before
        // this upgrade) → PUT body stays exactly the 3 base keys.
        let s = MockServer::start().await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"n1","title":"T","content":"c","category":"WORK","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-02T00:00:00.000Z","owner":"u"}
            })))
            .mount(&s).await;
        let mut conn = db();
        notes::insert_local(&conn, &notes::NewNote { title: "T".into(), content: "c".into(), category: "WORK".into() }).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1",
            &serde_json::json!({"title":"T","content":"c","category":"WORK"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1);
        assert_eq!(stats.conflicts, 0);
        let reqs = s.received_requests().await.unwrap();
        let put_req = reqs.iter().find(|r| r.url.path() == "/api/notes/n1").expect("PUT request must exist");
        let body: serde_json::Value = serde_json::from_slice(put_req.body.as_slice()).unwrap();
        assert_eq!(body, serde_json::json!({"title":"T","content":"c","category":"WORK"}), "body: {body}");
        assert_eq!(body.as_object().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn permission_denied_400_becomes_conflict_and_queue_continues() {
        // regression: 400 "Permission denied" (shared-item edit the api user can't
        // edit, revoked grant, ...) fell into the transient bucket — the op stayed
        // pending FOREVER and the FIFO stop blocked every op queued behind it.
        let s = MockServer::start().await;
        Mock::given(method("PUT")).and(path("/api/checklists/cl-1"))
            .respond_with(ResponseTemplate::new(400).set_body_string("{\"error\":\"Permission denied\"}"))
            .mount(&s).await;
        // the op queued behind the blocked head must still replay in the same run
        Mock::given(method("PUT")).and(path("/api/checklists/cl-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .mount(&s).await;
        let mut conn = db();
        outbox::enqueue(&conn, "update", "checklist", "cl-1", &serde_json::json!({"title":"T","category":"Home"})).unwrap();
        outbox::enqueue(&conn, "update", "checklist", "cl-2", &serde_json::json!({"title":"T2","category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1, "400 must be a conflict, not a transient retry");
        assert_eq!(stats.pushed, 1, "the op behind the refused head must still replay");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn conflict_error_records_the_real_response_not_a_placeholder() {
        // Audit 2026-12-07 M3: the gone-arm synthesized Api{status:0, body:"gone"}
        // as the stored conflict error, discarding the server's real status/body
        // — the conflict UI showed 'Api { status: 0, body: "gone" }' with no
        // actionable reason. The stored last_error must carry the REAL response.
        let s = MockServer::start().await;
        Mock::given(method("PUT")).and(path("/api/checklists/cl-1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{\"error\":\"Item not found\"}"))
            .mount(&s).await;
        let mut conn = db();
        outbox::enqueue(&conn, "update", "checklist", "cl-1",
            &serde_json::json!({"title":"T","category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1, "404 must be a conflict");
        let last_error: Option<String> = conn.query_row(
            "SELECT last_error FROM outbox WHERE entity_id='cl-1' AND state='conflict'", [], |r| r.get(0),
        ).unwrap();
        let err = last_error.expect("a conflicted op must carry its error");
        assert!(err.contains("404"), "the real server status must survive in last_error, got: {err}");
        assert!(err.contains("Item not found"), "the real server body must survive in last_error, got: {err}");
        assert!(!err.contains("status: 0"), "the placeholder Api{{status:0, gone}} form must be gone, got: {err}");
    }

    #[tokio::test]
    async fn network_error_keeps_op_pending_with_error() {
        // port 1 is guaranteed unroutable
        let client = JottyClient::new("http://127.0.0.1:1", "ck").unwrap();
        let mut conn = db();
        outbox::enqueue(&conn, "delete", "note", "x", &serde_json::json!({})).unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 0);
        let op = &outbox::next_batch(&conn, 10).unwrap()[0];
        assert_eq!(op.attempts, 1);
        assert!(op.last_error.is_some());
    }

    #[tokio::test]
    async fn item_ops_replay_against_fresh_indices() {
        let s = MockServer::start().await;
        // server list state at replay time: ONE item "a" at path "0" (drift: local thought 2 items)
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-a","index":0,"text":"a","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/l1/items/0/check"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .mount(&s).await;
        let mut conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "L".into(), category: "Home".into() }).unwrap();
        // force list id to server id and mark synced
        conn.execute("UPDATE checklists SET id='l1', dirty=0 WHERE id=?1", [&list.id]).unwrap();
        // local item "a" with stale server_path "0.5"
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0.5', dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        // queued check op for an item the server moved to path "0"
        outbox::enqueue(&conn, "check", "checklist_item", "l1",
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "checked": true})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "check op must resolve via text fallback and succeed");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn unresolvable_item_op_becomes_conflict() {
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-x","index":0,"text":"unrelated","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        outbox::enqueue(&conn, "check", "checklist_item", "l1",
            &serde_json::json!({"item_local_id": "missing-item", "checklist_id": "l1", "checked": true})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1);
    }

    #[tokio::test]
    async fn reorder_unresolvable_rows_fall_back_to_rebuild() {
        // #11 (2026-12-11): the happy path now replays via PUT items/reorder;
        // the destructive rebuild lives on ONLY as the fallback when a desired
        // row cannot resolve to a stable upstream id (locked design default):
        // row b carries no server_item_id and its text drifted from the
        // server's "renamed-b" — text match fails -> whole op falls back.
        let s = MockServer::start().await;
        // GET /api/checklists is CALL-COUNTED: call 1 = the arm's snapshot
        // (pre-fallback server state); calls 2+ = the post-rebuild re-fetch,
        // which must see the rebuilt order. Exactly 2 GET calls for one op.
        let get_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |_req: &_| {
                let n = get_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let items = if n == 0 {
                    serde_json::json!([
                        {"id":"srv-b","index":0,"text":"renamed-b","completed":true},
                        {"id":"srv-a","index":1,"text":"a","completed":false}
                    ])
                } else {
                    serde_json::json!([
                        {"id":"srv-new-b","index":0,"text":"b","completed":true},
                        {"id":"srv-new-a","index":1,"text":"a","completed":false}
                    ])
                };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "checklists": [{"id":"l1","title":"L","category":"Home","items": items,
                        "createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
                }))
            })
            .mount(&s).await;
        // rebuild cascade: delete 1 (b) then 0 (a); recreate b, a; re-check the
        // recreated completed item (b recreated first -> path "0")
        for p in ["1", "0"] {
            Mock::given(method("DELETE")).and(path(format!("/api/checklists/l1/items/{p}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
                .expect(1) // each path cascaded exactly once (review fence)
                .mount(&s).await;
        }
        Mock::given(method("POST")).and(path("/api/checklists/l1/items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(2) // the rebuild re-creates b, a — the cascade MUST run
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/l1/items/0/check"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(1)
            .mount(&s).await;
        // NO reorder PUT may fire on the fallback path
        Mock::given(method("PUT")).and(path("/api/checklists/l1/items/reorder"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        // two local rows: NO server_item_id stamps, server_paths only
        let a = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None }).unwrap();
        let b = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "b".into(), status: None, priority: None, target_date: None }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='1', dirty=0, completed=1 WHERE local_id=?1", [&b.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=0 WHERE local_id=?1", [&a.local_id]).unwrap();
        // reorder: b first
        outbox::enqueue(&conn, "reorder", "checklist_item", "l1",
            &serde_json::json!({"checklist_id": "l1", "ordered_top_level_ids": [b.local_id, a.local_id]})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        s.verify().await; // the expect(0) reorder mock + fallback cascade shape
        // post-rebuild reconcile re-imports server items in the new order
        let items = crate::db::items::list_for_checklist(&conn, "l1").unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "b");
        assert_eq!(items[1].text, "a");
    }

    // ===== #11: the endpoint replay arm (non-destructive PUT items/reorder) =====

    /// Call-order-dependent GET responder for the /api/checklists index:
    /// the arm's snapshot sees `pre`, every subsequent (group-end) fetch sees `post`.
    fn reorder_index_responder(pre: serde_json::Value, post: serde_json::Value)
        -> impl Fn(&wiremock::Request) -> serde_json::Value + Send + Sync + 'static {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        move |_req: &_| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let items = if n == 0 { pre.clone() } else { post.clone() };
            serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items": items,
                    "createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })
        }
    }

    #[tokio::test]
    async fn reorder_replays_via_endpoint_minimal_moves() {
        // server [alpha, beta, gamma] -> desired [gamma, beta, alpha]:
        // two endpoint moves (gamma before alpha; beta after gamma), ZERO deletes.
        let s = MockServer::start().await;
        let pre = serde_json::json!([
            {"id":"srv-a","index":0,"text":"alpha","completed":false},
            {"id":"srv-b","index":1,"text":"beta","completed":false},
            {"id":"srv-g","index":2,"text":"gamma","completed":false}
        ]);
        let post = serde_json::json!([
            {"id":"srv-g","index":0,"text":"gamma","completed":false},
            {"id":"srv-b","index":1,"text":"beta","completed":false},
            {"id":"srv-a","index":2,"text":"alpha","completed":false}
        ]);
        let responder = reorder_index_responder(pre, post);
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |req: &_| ResponseTemplate::new(200).set_body_json(responder(req)))
            .mount(&s).await;
        let step1 = Mock::given(method("PUT")).and(path("/api/checklists/l1/items/reorder"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "activeItemId": "srv-g", "overItemId": "srv-a", "position": "before", "isDropInto": false })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(1)
            .mount(&s).await;
        let step2 = Mock::given(method("PUT")).and(path("/api/checklists/l1/items/reorder"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "activeItemId": "srv-b", "overItemId": "srv-g", "position": "after", "isDropInto": false })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(1)
            .mount(&s).await;
        let no_delete = Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        // rows already locally re-ordered (drag ran command-time): gamma, beta, alpha
        let a = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "alpha".into(), status: None, priority: None, target_date: None }).unwrap();
        let b = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "beta".into(), status: None, priority: None, target_date: None }).unwrap();
        let g = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "gamma".into(), status: None, priority: None, target_date: None }).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-g', server_path='2', position=0, dirty=0 WHERE local_id=?1", [&g.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-b', server_path='1', position=1, dirty=0 WHERE local_id=?1", [&b.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-a', server_path='0', position=2, dirty=0 WHERE local_id=?1", [&a.local_id]).unwrap();
        outbox::enqueue(&conn, "reorder", "checklist_item", "l1",
            &serde_json::json!({"checklist_id": "l1", "ordered_top_level_ids": [g.local_id, b.local_id, a.local_id]})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1);
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        s.verify().await;
        // rows keep their stable ids + carried metadata (no re-create touched them)
        let items = crate::db::items::list_for_checklist(&conn, "l1").unwrap();
        assert_eq!(items[0].server_item_id.as_deref(), Some("srv-g"));
        assert_eq!(items[2].server_item_id.as_deref(), Some("srv-a"));
        let _ = (step1, step2, no_delete);
    }

    #[tokio::test]
    async fn reorder_endpoint_noop_when_order_matches() {
        // server already equals the desired order -> ZERO reorder PUTs
        let s = MockServer::start().await;
        let same = serde_json::json!([
            {"id":"srv-a","index":0,"text":"alpha","completed":false},
            {"id":"srv-b","index":1,"text":"beta","completed":false}
        ]);
        let responder = reorder_index_responder(same.clone(), same);
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |req: &_| ResponseTemplate::new(200).set_body_json(responder(req)))
            .mount(&s).await;
        let no_reorder = Mock::given(method("PUT")).and(path("/api/checklists/l1/items/reorder"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let a = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "alpha".into(), status: None, priority: None, target_date: None }).unwrap();
        let b = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "beta".into(), status: None, priority: None, target_date: None }).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-a', server_path='0', position=0, dirty=0 WHERE local_id=?1", [&a.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-b', server_path='1', position=1, dirty=0 WHERE local_id=?1", [&b.local_id]).unwrap();
        outbox::enqueue(&conn, "reorder", "checklist_item", "l1",
            &serde_json::json!({"checklist_id": "l1", "ordered_top_level_ids": [a.local_id, b.local_id]})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        s.verify().await;
        let _ = no_reorder;
    }

    #[tokio::test]
    async fn reorder_endpoint_extra_server_row_survives_trailing() {
        // server [alpha, ghost, beta, gamma]; desired [gamma, beta, alpha] fixes
        // only the prefix — the server-only row trails, is NEVER deleted
        // (non-destructive upgrade over the wipe). Derivation: gamma BEFORE
        // alpha, then beta AFTER alpha — bodies are body-asserted (review fence).
        let s = MockServer::start().await;
        let pre = serde_json::json!([
            {"id":"srv-a","index":0,"text":"alpha","completed":false},
            {"id":"srv-x","index":1,"text":"ghost","completed":false},
            {"id":"srv-b","index":2,"text":"beta","completed":false},
            {"id":"srv-g","index":3,"text":"gamma","completed":false}
        ]);
        let post = serde_json::json!([
            {"id":"srv-g","index":0,"text":"gamma","completed":false},
            {"id":"srv-a","index":1,"text":"alpha","completed":false},
            {"id":"srv-b","index":2,"text":"beta","completed":false},
            {"id":"srv-x","index":3,"text":"ghost","completed":false}
        ]);
        let responder = reorder_index_responder(pre, post);
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |req: &_| ResponseTemplate::new(200).set_body_json(responder(req)))
            .mount(&s).await;
        let step1 = Mock::given(method("PUT")).and(path("/api/checklists/l1/items/reorder"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "activeItemId": "srv-g", "overItemId": "srv-a", "position": "before", "isDropInto": false })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(1)
            .mount(&s).await;
        let step2 = Mock::given(method("PUT")).and(path("/api/checklists/l1/items/reorder"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "activeItemId": "srv-b", "overItemId": "srv-g", "position": "after", "isDropInto": false })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(1)
            .mount(&s).await;
        let no_delete = Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let a = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "alpha".into(), status: None, priority: None, target_date: None }).unwrap();
        let b = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "beta".into(), status: None, priority: None, target_date: None }).unwrap();
        let g = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "gamma".into(), status: None, priority: None, target_date: None }).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-g', server_path='3', position=0, dirty=0 WHERE local_id=?1", [&g.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-b', server_path='2', position=1, dirty=0 WHERE local_id=?1", [&b.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-a', server_path='0', position=2, dirty=0 WHERE local_id=?1", [&a.local_id]).unwrap();
        outbox::enqueue(&conn, "reorder", "checklist_item", "l1",
            &serde_json::json!({"checklist_id": "l1", "ordered_top_level_ids": [g.local_id, b.local_id, a.local_id]})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        s.verify().await; // the expect(0) DELETE proves the ghost survives
        let _ = (step1, step2, no_delete);
    }

    #[tokio::test]
    async fn reorder_crossed_stamp_heals_via_text_and_never_misfires() {
        // review finding (drift cross-check): row 'alpha' carries a CROSSED
        // server_item_id ('srv-b' — the snapshot item holding that id has text
        // 'beta'). The id arm must REJECT it, the text arm must heal it to
        // srv-a, and server order already matches the desired order — so ZERO
        // reorder calls and a corrected stamp. Old code: bare-id mapping
        // collided into a sentinel conflict.
        let s = MockServer::start().await;
        let same = serde_json::json!([
            {"id":"srv-b","index":0,"text":"beta","completed":false},
            {"id":"srv-a","index":1,"text":"alpha","completed":false}
        ]);
        let responder = reorder_index_responder(same.clone(), same);
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |req: &_| ResponseTemplate::new(200).set_body_json(responder(req)))
            .mount(&s).await;
        let no_reorder = Mock::given(method("PUT")).and(path("/api/checklists/l1/items/reorder"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(0)
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let a = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "alpha".into(), status: None, priority: None, target_date: None }).unwrap();
        let b = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "beta".into(), status: None, priority: None, target_date: None }).unwrap();
        // crossed stamp on a, unstamped b; desired order [b, a] matches server
        conn.execute("UPDATE checklist_items SET server_item_id='srv-b', server_path='1', position=0, dirty=0 WHERE local_id=?1", [&a.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', position=1, dirty=0 WHERE local_id=?1", [&b.local_id]).unwrap();
        outbox::enqueue(&conn, "reorder", "checklist_item", "l1",
            &serde_json::json!({"checklist_id": "l1", "ordered_top_level_ids": [b.local_id, a.local_id]})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1);
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        s.verify().await;
        let items = crate::db::items::list_for_checklist(&conn, "l1").unwrap();
        // the crossed stamp is healed to the text-resolved id
        assert_eq!(items[0].server_item_id.as_deref(), Some("srv-b"));
        assert_eq!(items[1].server_item_id.as_deref(), Some("srv-a"));
        let _ = no_reorder;
    }

    #[tokio::test]
    async fn reorder_text_fallback_stamps_server_ids() {
        // rows WITHOUT server_item_id resolve by exact text; after the replay
        // the stable ids are adopted onto the rows (future resolves get fast).
        let s = MockServer::start().await;
        let pre = serde_json::json!([
            {"id":"srv-a","index":0,"text":"alpha","completed":false},
            {"id":"srv-b","index":1,"text":"beta","completed":false}
        ]);
        let post = serde_json::json!([
            {"id":"srv-b","index":0,"text":"beta","completed":false},
            {"id":"srv-a","index":1,"text":"alpha","completed":false}
        ]);
        let responder = reorder_index_responder(pre, post);
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |req: &_| ResponseTemplate::new(200).set_body_json(responder(req)))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/l1/items/reorder"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "activeItemId": "srv-b", "overItemId": "srv-a", "position": "before", "isDropInto": false })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .expect(1) // the derivation MUST emit the real move body (review fence)
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let a = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "alpha".into(), status: None, priority: None, target_date: None }).unwrap();
        let b = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "beta".into(), status: None, priority: None, target_date: None }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='1', position=0, dirty=0 WHERE local_id=?1", [&b.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', position=1, dirty=0 WHERE local_id=?1", [&a.local_id]).unwrap();
        outbox::enqueue(&conn, "reorder", "checklist_item", "l1",
            &serde_json::json!({"checklist_id": "l1", "ordered_top_level_ids": [b.local_id, a.local_id]})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1);
        s.verify().await;
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        let items = crate::db::items::list_for_checklist(&conn, "l1").unwrap();
        assert_eq!(items[0].server_item_id.as_deref(), Some("srv-b"));
        assert_eq!(items[1].server_item_id.as_deref(), Some("srv-a"));
    }

    #[tokio::test]
    async fn reorder_endpoint_404_marks_conflict() {
        let s = MockServer::start().await;
        let pre = serde_json::json!([
            {"id":"srv-a","index":0,"text":"alpha","completed":false},
            {"id":"srv-b","index":1,"text":"beta","completed":false}
        ]);
        let post = serde_json::json!([
            {"id":"srv-b","index":0,"text":"beta","completed":false},
            {"id":"srv-a","index":1,"text":"alpha","completed":false}
        ]);
        let responder = reorder_index_responder(pre, post);
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |req: &_| ResponseTemplate::new(200).set_body_json(responder(req)))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/l1/items/reorder"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({"error":"Item not found"})))
            .expect(1)
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let a = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "alpha".into(), status: None, priority: None, target_date: None }).unwrap();
        let b = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "beta".into(), status: None, priority: None, target_date: None }).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-b', server_path='1', position=0, dirty=0 WHERE local_id=?1", [&b.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_item_id='srv-a', server_path='0', position=1, dirty=0 WHERE local_id=?1", [&a.local_id]).unwrap();
        outbox::enqueue(&conn, "reorder", "checklist_item", "l1",
            &serde_json::json!({"checklist_id": "l1", "ordered_top_level_ids": [b.local_id, a.local_id]})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        s.verify().await;
        assert_eq!(stats.conflicts, 1);
        let state: String = conn.query_row(
            "SELECT state FROM outbox WHERE entity='checklist_item' AND op_type='reorder'", [], |r| r.get(0)).unwrap();
        assert_eq!(state, "conflict");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn item_update_renames_via_stored_path_without_text_conflict() {
        let s = MockServer::start().await;
        // server still holds the OLD text at path 0 — the row text is the NEW text
        // (update_local mutated it command-time); the update arm must patch the
        // stored path WITHOUT text equality (review ruling: path-existence)
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-a","index":0,"text":"old","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "old".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        // synced earlier at path "0", then renamed OFFLINE: row text = new, server text = old
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=1, text='new' WHERE local_id=?1", [&it.local_id]).unwrap();
        outbox::enqueue(&conn, "update", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "text": "new"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "rename must patch the stored path even though server text differs");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn item_set_date_ops_replay_as_target_date_patches() {
        // one SET + one CLEAR op on the same card in one run: each op resolves
        // fresh and PATCHes the stored path with the exact wire body upstream's
        // PATCH route accepts (targetDate string; null clears). Per-endpoint hit
        // counters (T12 N1 class) pin the body shape AND the target path.
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-a","index":0,"text":"a","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        let set_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let clear_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sh = set_hits.clone();
        Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
            .and(wiremock::matchers::body_json(serde_json::json!({"targetDate":"2026-10-05"})))
            .respond_with(move |_: &_| {
                sh.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
            })
            .mount(&s).await;
        let ch = clear_hits.clone();
        Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
            .and(wiremock::matchers::body_json(serde_json::json!({"targetDate": null})))
            .respond_with(move |_: &_| {
                ch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
            })
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        outbox::enqueue(&conn, "set_date", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "targetDate": "2026-10-05"})).unwrap();
        outbox::enqueue(&conn, "set_date", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "targetDate": null})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 2, "set + clear ops must both replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        assert_eq!(set_hits.load(std::sync::atomic::Ordering::SeqCst), 1, "set op must PATCH targetDate string at the card's path");
        assert_eq!(clear_hits.load(std::sync::atomic::Ordering::SeqCst), 1, "clear op must PATCH targetDate null");
    }

    #[tokio::test]
    async fn item_create_with_date_replays_create_then_set_date_at_prepend_path() {
        // create-with-date flow: create op (POST text+status, NO date — upstream
        // POST takes none) then the adjacent set_date op. The row is never-synced
        // (server_path None); upstream createItem PREPENDS (crud.ts: items:
        // [newItem, ...shiftedItems]) so the fresh snapshot holds the NEW card at
        // path "0" FIRST — an older identical-text card sits at "1" and must be
        // untouched (text-scan first-match = the prepended card).
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-new","index":0,"text":"dentist","completed":false,"status":"todo"},
                    {"id":"srv-old","index":1,"text":"dentist","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        let post_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ph = post_hits.clone();
        Mock::given(method("POST")).and(path("/api/checklists/l1/items"))
            .and(wiremock::matchers::body_json(serde_json::json!({"text":"dentist","status":"todo"})))
            .respond_with(move |_: &_| {
                ph.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
            })
            .mount(&s).await;
        let patch_new = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let patch_old = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pn = patch_new.clone();
        Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
            .and(wiremock::matchers::body_json(serde_json::json!({"targetDate":"2026-10-05"})))
            .respond_with(move |_: &_| {
                pn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
            })
            .mount(&s).await;
        let po = patch_old.clone();
        Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/1"))
            .respond_with(move |_: &_| {
                po.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
            })
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','task','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "dentist".into(), status: Some("todo".into()), priority: None, target_date: None,
        }).unwrap();
        // create op (byte-identical payload: no targetDate key) + adjacent set_date op
        outbox::enqueue(&conn, "create", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "text": "dentist", "parent_local_id": null, "status": "todo"})).unwrap();
        outbox::enqueue(&conn, "set_date", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "targetDate": "2026-10-05"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 2, "create then set_date both replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        assert_eq!(post_hits.load(std::sync::atomic::Ordering::SeqCst), 1, "create POSTs text+status only");
        assert_eq!(patch_new.load(std::sync::atomic::Ordering::SeqCst), 1, "date PATCHes the prepended card (path 0)");
        assert_eq!(patch_old.load(std::sync::atomic::Ordering::SeqCst), 0, "the older same-text card is never touched");
    }

    #[tokio::test]
    async fn item_multi_op_same_run() {
        let s = MockServer::start().await;
        // check then uncheck the SAME item in one run: the own-claim memo must
        // let the second op resolve to the same path (no spurious conflict)
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-a","index":0,"text":"a","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/l1/items/0/check"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/l1/items/0/uncheck"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .mount(&s).await;
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        outbox::enqueue(&conn, "check", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "checked": true})).unwrap();
        outbox::enqueue(&conn, "check", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "checked": false})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 2, "check then uncheck on the SAME item must both replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn item_check_resolves_via_text_after_delete_shift() {
        let s = MockServer::start().await;
        // Delete-shift regression pin (re-review N1, fix round 2): a@0, c@1, y@2
        // all synced; ops: check a, delete a, check c. After a's delete the
        // server reindexes to [c@0, y@1] — c's stale stored path "1" now holds
        // y. The stored-path identity hit is UPDATE-ARM-ONLY, so the check op
        // must fall through to the TEXT fallback and check c at its NEW path
        // "0" — never the drifted stored path "1".
        let check_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stale_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |_req: &_| {
                let n = gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let items = if n < 2 {
                    serde_json::json!([
                        {"id":"srv-a","index":0,"text":"a","completed":false},
                        {"id":"srv-c","index":1,"text":"c","completed":false},
                        {"id":"srv-y","index":2,"text":"y","completed":false}
                    ])
                } else {
                    serde_json::json!([
                        {"id":"srv-c","index":0,"text":"c","completed":false},
                        {"id":"srv-y","index":1,"text":"y","completed":false}
                    ])
                };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "checklists": [{"id":"l1","title":"L","category":"Home","items": items,
                        "createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
                }))
            })
            .mount(&s).await;
        Mock::given(method("DELETE")).and(path("/api/checklists/l1/items/0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true})))
            .mount(&s).await;
        {
            let check_hits = check_hits.clone();
            Mock::given(method("PUT")).and(path("/api/checklists/l1/items/0/check"))
                .respond_with(move |_req: &_| {
                    check_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let stale_hits = stale_hits.clone();
            Mock::given(method("PUT")).and(path("/api/checklists/l1/items/1/check"))
                .respond_with(move |_req: &_| {
                    stale_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let a = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None }).unwrap();
        let c = crate::db::items::insert_local(&conn, &crate::db::items::NewItem { checklist_id: "l1".into(), parent_local_id: None, text: "c".into(), status: None, priority: None, target_date: None }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=0 WHERE local_id=?1", [&a.local_id]).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='1', dirty=0 WHERE local_id=?1", [&c.local_id]).unwrap();
        // FIFO: check a (resolves "0"), delete a (resolves "0"; server reindexes),
        // check c (stale stored path "1" — must TEXT-resolve to "0")
        outbox::enqueue(&conn, "check", "checklist_item", &a.local_id,
            &serde_json::json!({"item_local_id": a.local_id, "checklist_id": "l1", "checked": true})).unwrap();
        outbox::enqueue(&conn, "delete", "checklist_item", &a.local_id,
            &serde_json::json!({"item_local_id": a.local_id, "checklist_id": "l1"})).unwrap();
        outbox::enqueue(&conn, "check", "checklist_item", &c.local_id,
            &serde_json::json!({"item_local_id": c.local_id, "checklist_id": "l1", "checked": true})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 3, "all three ops must replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        // the post-delete check of c must land at its NEW path "0" (text-resolved),
        // never at the drifted stored path "1" (which holds y after the reindex)
        assert_eq!(check_hits.load(std::sync::atomic::Ordering::SeqCst), 2,
            "path 0 checked once for a (pre-delete) and once for c (post-delete)");
        assert_eq!(stale_hits.load(std::sync::atomic::Ordering::SeqCst), 0,
            "the drifted stored path \"1\" must never be checked (identity hit is update-arm-only)");
    }

    #[tokio::test]
    async fn status_move_replays_to_resolved_path() {
        // Board with a drifted layout: item stored at path "0" locally but now at
        // "1" server-side (new item inserted above). Text-verified resolution must
        // find it by TEXT and hit /items/1/status, never /items/0/status.
        // (N1 class: aggregate stats can mask mis-targets — per-endpoint counters.)
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hit0 = Arc::new(AtomicUsize::new(0));
        let hit1 = Arc::new(AtomicUsize::new(0));
        let s = MockServer::start().await;
        // catalog snapshot: [other, card]  -> "card" lives at path "1"
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [ { "id": "l1", "title": "B", "category": "Home", "type": "kanban",
                    "items": [ { "index": 0, "text": "other", "completed": false, "status": "todo" },
                               { "index": 1, "text": "card", "completed": false, "status": "todo" } ],
                    "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z" } ]
            })))
            .mount(&s).await;
        let h0 = hit0.clone();
        Mock::given(method("PUT")).and(path("/api/tasks/l1/items/0/status"))
            .respond_with(move |_: &wiremock::Request| {
                h0.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success": true}))
            })
            .mount(&s).await;
        let h1 = hit1.clone();
        Mock::given(method("PUT")).and(path("/api/tasks/l1/items/1/status"))
            .respond_with(move |_: &wiremock::Request| {
                h1.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success": true}))
            })
            .mount(&s).await;
        let mut conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        // setup amendment (task-4-report): remap the fresh local list to the mocked
        // server id + clear dirty — the brief's sketch omitted the remap, so
        // fetch_list_snapshot's catalog find(c.id == payload.checklist_id) would 404
        // -> conflict regardless of the new arm (item_ops_replay_against_fresh_indices shape).
        conn.execute("UPDATE checklists SET id='l1', dirty=0 WHERE id=?1", [&list.id]).unwrap();
        // simulate the drifted state: the row was synced when "card" sat at path "0"
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date)
             VALUES ('it-1', 'l1', NULL, 'card', 0, 0, '0', 0, 'todo', NULL, NULL)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "status", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "status": "in_progress"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1);
        assert_eq!(stats.conflicts, 0);
        assert_eq!(hit1.load(Ordering::SeqCst), 1, "text-verified resolve must hit the drifted path 1");
        assert_eq!(hit0.load(Ordering::SeqCst), 0, "stale stored path must never be touched");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn status_move_text_mismatch_is_sentinel_conflict() {
        // item renamed server-side: text fallback fails -> unresolved -> conflict
        // (same classification as check ops), NOT a wrong-item write.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hit = Arc::new(AtomicUsize::new(0));
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [ { "id": "l1", "title": "B", "category": "Home", "type": "kanban",
                    "items": [ { "index": 0, "text": "renamed-away", "completed": false, "status": "todo" } ],
                    "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z" } ]
            })))
            .mount(&s).await;
        let h = hit.clone();
        Mock::given(method("PUT")).and(path("/api/tasks/l1/items/0/status"))
            .respond_with(move |_: &wiremock::Request| {
                h.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success": true}))
            })
            .mount(&s).await;
        let mut conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        // setup amendment (task-4-report): same remap as status_move_replays_to_resolved_path
        conn.execute("UPDATE checklists SET id='l1', dirty=0 WHERE id=?1", [&list.id]).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date)
             VALUES ('it-1', 'l1', NULL, 'card', 0, 0, '0', 0, 'todo', NULL, NULL)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "status", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "status": "in_progress"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1);
        assert_eq!(hit.load(Ordering::SeqCst), 0, "unresolved target must never write");
    }

    #[tokio::test]
    async fn status_move_400_marks_conflict_and_keeps_fifo() {
        // server returns 400 -> mark_conflict; an op queued BEHIND it still replays
        // (the FIFO must not stall on a permanent refusal) — mirrors the
        // permission-denied classification test class.
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [ { "id": "l1", "title": "B", "category": "Home", "type": "kanban",
                    "items": [ { "index": 0, "text": "card", "completed": false, "status": "todo" } ],
                    "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z" } ]
            })))
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/tasks/l1/items/0/status"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": "Permission denied"})))
            .mount(&s).await;
        // the op behind it: a note create (unrelated entity, must still push)
        Mock::given(method("POST")).and(path("/api/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"srv-n","title":"T","content":"c","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z","owner":"u"}
            })))
            .mount(&s).await;
        let mut conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        // setup amendment (task-4-report): same remap as status_move_replays_to_resolved_path
        conn.execute("UPDATE checklists SET id='l1', dirty=0 WHERE id=?1", [&list.id]).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date)
             VALUES ('it-1', 'l1', NULL, 'card', 0, 0, '0', 0, 'todo', NULL, NULL)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "status", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "status": "in_progress"})).unwrap();
        outbox::enqueue(&conn, "create", "note", "n-1", &serde_json::json!({"temp_id": "n-1", "title":"T","content":"c","category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1);   // the 400 status move
        assert_eq!(stats.pushed, 1);      // the note create behind it still replayed
    }

    #[tokio::test]
    async fn item_create_replay_carries_status_in_body() {
        // controller addition (T2 ruling): Task 3's add_item_inner enqueues "status" in
        // kanban-card create payloads — the replay must carry it or offline-created
        // cards land in the first column server-side. Plain-list creates (payload with
        // NO status key) must keep a status-free POST body (Ruling D byte-identical).
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [ { "id": "l1", "title": "B", "category": "Home", "type": "kanban",
                    "items": [],
                    "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z" } ]
            })))
            .mount(&s).await;
        Mock::given(method("POST")).and(path("/api/checklists/l1/items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success": true})))
            .mount(&s).await;
        let mut conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        // setup amendment (task-4-report): same remap as status_move_replays_to_resolved_path
        conn.execute("UPDATE checklists SET id='l1', dirty=0 WHERE id=?1", [&list.id]).unwrap();
        // kanban-card create payload (add_item_inner Ruling D shape incl. status)
        outbox::enqueue(&conn, "create", "checklist_item", "it-1",
            &serde_json::json!({"checklist_id": "l1", "item_local_id": "it-1", "text": "card", "parent_local_id": null, "status": "in_progress"})).unwrap();
        // plain-list create payload: NO status key — body must stay status-free
        outbox::enqueue(&conn, "create", "checklist_item", "it-2",
            &serde_json::json!({"checklist_id": "l1", "item_local_id": "it-2", "text": "plain", "parent_local_id": null})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 2);
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        let reqs = s.received_requests().await.unwrap();
        let posts: Vec<&wiremock::Request> = reqs.iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/api/checklists/l1/items")
            .collect();
        assert_eq!(posts.len(), 2, "both creates must replay as POSTs to the items endpoint");
        let with_status = String::from_utf8_lossy(&posts[0].body).to_string();
        let plain = String::from_utf8_lossy(&posts[1].body).to_string();
        assert!(with_status.contains("\"status\":\"in_progress\""), "kanban create body must carry the create-time status: {with_status}");
        assert!(with_status.contains("\"text\":\"card\""), "body: {with_status}");
        assert!(!plain.contains("\"status\""), "plain-list create body must stay status-free (Ruling D): {plain}");
    }

    // ------------------------------------------------------------------
    // T3: set_date startDate extension + set_reminder op (fences). Every
    // op-test mounts its OWN mocks (standing wiremock pitfall: unmatched
    // requests get a default 404 → silently mapped conflicts).

    #[tokio::test]
    async fn set_date_with_start_date_patches_both_fields() {
        // startDate-bearing payload: BOTH fields patch on the ONE resolved path,
        // targetDate FIRST (existing single-op semantics preserved), then
        // startDate — one snapshot fetch, one resolve, two PATCHes.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let target_hits = Arc::new(AtomicUsize::new(0));
        let start_hits = Arc::new(AtomicUsize::new(0));
        let order: Arc<std::sync::Mutex<Vec<&'static str>>> = Default::default();
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-a","index":0,"text":"a","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        {
            let th = target_hits.clone();
            let order = order.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"targetDate":"2026-10-05"})))
                .respond_with(move |_: &_| {
                    th.fetch_add(1, Ordering::SeqCst);
                    order.lock().unwrap().push("targetDate");
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let sh = start_hits.clone();
            let order = order.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"startDate":"2026-10-01"})))
                .respond_with(move |_: &_| {
                    sh.fetch_add(1, Ordering::SeqCst);
                    order.lock().unwrap().push("startDate");
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','task','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        outbox::enqueue(&conn, "set_date", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "targetDate": "2026-10-05", "startDate": "2026-10-01"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "the startDate-bearing op must replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        assert_eq!(target_hits.load(Ordering::SeqCst), 1, "targetDate must PATCH");
        assert_eq!(start_hits.load(Ordering::SeqCst), 1, "startDate must PATCH");
        assert_eq!(order.lock().unwrap().as_slice(), &["targetDate", "startDate"],
            "targetDate must ride FIRST (preserves the single-op semantics it extends)");
    }

    #[tokio::test]
    async fn set_date_with_present_null_start_date_clears_via_second_patch() {
        // P8 review F1 defensive pin: a payload with startDate PRESENT-null is
        // what set_item_target_date_inner now authors for the UI's touched-CLEAR
        // save (the tauri boundary flattens literal null, so "" maps to null).
        // The set_date arm must replay it as two PATCHes: targetDate, then
        // {"startDate": null}.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let target_hits = Arc::new(AtomicUsize::new(0));
        let start_hits = Arc::new(AtomicUsize::new(0));
        let order: Arc<std::sync::Mutex<Vec<&'static str>>> = Default::default();
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-a","index":0,"text":"a","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        {
            let th = target_hits.clone();
            let order = order.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"targetDate":"2026-10-05"})))
                .respond_with(move |_: &_| {
                    th.fetch_add(1, Ordering::SeqCst);
                    order.lock().unwrap().push("targetDate");
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let sh = start_hits.clone();
            let order = order.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"startDate":null})))
                .respond_with(move |_: &_| {
                    sh.fetch_add(1, Ordering::SeqCst);
                    order.lock().unwrap().push("startDate");
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','task','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        outbox::enqueue(&conn, "set_date", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "targetDate": "2026-10-05", "startDate": serde_json::Value::Null})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "the present-null startDate op must replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        assert_eq!(target_hits.load(Ordering::SeqCst), 1, "targetDate must PATCH");
        assert_eq!(start_hits.load(Ordering::SeqCst), 1, "startDate null must PATCH");
        assert_eq!(order.lock().unwrap().as_slice(), &["targetDate", "startDate"],
            "targetDate must ride FIRST, then startDate null clear");
    }

    #[tokio::test]
    async fn set_reminder_op_uses_row_server_item_id() {
        // Stable-id preference: the row's server_item_id wins even when the
        // snapshot item at the resolved path carries a DIFFERENT id — the PUT
        // must hit /api/kanban/l1/items/srv-1/reminder with {"datetime": iso}
        // (dedicated sub-route — API-key-viable again upstream since 1.28.0,
        // fccview/jotty#617).
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let put_hits = Arc::new(AtomicUsize::new(0));
        let wrong_hits = Arc::new(AtomicUsize::new(0));
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"B","category":"Home","type":"kanban","items":[
                    {"id":"snap-different","index":0,"text":"Dentist","completed":false,"status":"todo"}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        {
            let ph = put_hits.clone();
            Mock::given(method("PUT")).and(path("/api/kanban/l1/items/srv-1/reminder"))
                .and(wiremock::matchers::body_json(serde_json::json!(
                    {"datetime":"2026-10-01T09:00:00Z"}
                )))
                .respond_with(move |_: &_| {
                    ph.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let wh = wrong_hits.clone();
            Mock::given(method("PUT")).and(path("/api/kanban/l1/items/snap-different/reminder"))
                .respond_with(move |_: &_| {
                    wh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','B','Home','kanban','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date, server_item_id)
             VALUES ('it-1','l1',NULL,'Dentist',0,0,'0',0,'todo',NULL,NULL,'srv-1')", []).unwrap();
        outbox::enqueue(&conn, "set_reminder", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "datetime": "2026-10-01T09:00:00Z"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "set_reminder must replay against the stable id");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(put_hits.load(Ordering::SeqCst), 1, "the row's server_item_id must route the PUT");
        assert_eq!(wrong_hits.load(Ordering::SeqCst), 0, "the snapshot path id must not win over the row's stable id");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn set_reminder_op_falls_back_to_snapshot_item_id() {
        // Row without a stable id -> the snapshot item AT the resolved path
        // carries the id ("snap-9") and the PUT must target it.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let put_hits = Arc::new(AtomicUsize::new(0));
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"B","category":"Home","type":"kanban","items":[
                    {"id":"snap-9","index":0,"text":"Dentist","completed":false,"status":"todo"}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        {
            let ph = put_hits.clone();
            Mock::given(method("PUT")).and(path("/api/kanban/l1/items/snap-9/reminder"))
                .respond_with(move |_: &_| {
                    ph.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','B','Home','kanban','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date)
             VALUES ('it-1','l1',NULL,'Dentist',0,0,'0',0,'todo',NULL,NULL)", []).unwrap();
        outbox::enqueue(&conn, "set_reminder", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "datetime": "2026-10-01T09:00:00Z"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "the snapshot item's id must route the PUT");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(put_hits.load(Ordering::SeqCst), 1, "PUT must hit .../items/snap-9/reminder");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn set_reminder_without_any_stable_id_conflicts() {
        // No stable id on the row NOR on the snapshot item -> sentinel conflict
        // (existing "unresolved item op" classification), zero reminder writes.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let put_hits = Arc::new(AtomicUsize::new(0));
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"B","category":"Home","type":"kanban","items":[
                    {"index":0,"text":"Dentist","completed":false,"status":"todo"}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        {
            let ph = put_hits.clone();
            Mock::given(method("PUT")).and(path("/api/kanban/l1/items/0/reminder"))
                .respond_with(move |_: &_| {
                    ph.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','B','Home','kanban','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date)
             VALUES ('it-1','l1',NULL,'Dentist',0,0,'0',0,'todo',NULL,NULL)", []).unwrap();
        outbox::enqueue(&conn, "set_reminder", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "datetime": "2026-10-01T09:00:00Z"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1, "no stable id anywhere must conflict, not retry");
        assert_eq!(stats.pushed, 0);
        let state: String = conn.query_row(
            "SELECT state FROM outbox WHERE entity='checklist_item' AND op_type='set_reminder'", [], |r| r.get(0)).unwrap();
        assert_eq!(state, "conflict", "the op must be marked conflict");
        let err: Option<String> = conn.query_row(
            "SELECT last_error FROM outbox WHERE entity='checklist_item' AND op_type='set_reminder'", [], |r| r.get(0)).unwrap();
        assert!(err.as_deref().unwrap_or("").starts_with("unresolved item op"),
            "the no-stable-id case must ride the unresolved-op classification, got: {err:?}");
        assert_eq!(put_hits.load(Ordering::SeqCst), 0, "no reminder write without a stable id");
    }

    #[tokio::test]
    async fn set_reminder_cross_drift_resolves_by_text() {
        // T3-I1 (R1): reconcile's TEXT-AGNOSTIC path-match stamps server_item_id
        // without rewriting text, so a crossed server-side reorder can leave the row
        // carrying the OTHER item's id while keeping its text (the crossed binding).
        // The arm must NOT trust the row's server_item_id until the item now at the
        // row's stamped server_path still has the row's text: here "b" (srv-b) sits
        // at the stamped path "0" but the row says "a" — so the exact text scan must
        // resolve "a" to its own item (srv-a at path "1") and the PUT must hit srv-a
        // ONCE and srv-b ZERO (per-endpoint hit counters: the mis-target pin).
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let a_hits = Arc::new(AtomicUsize::new(0));
        let b_hits = Arc::new(AtomicUsize::new(0));
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"B","category":"Home","type":"kanban","items":[
                    {"id":"srv-b","index":0,"text":"b","completed":false,"status":"todo"},
                    {"id":"srv-a","index":1,"text":"a","completed":false,"status":"todo"}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        {
            let ah = a_hits.clone();
            Mock::given(method("PUT")).and(path("/api/kanban/l1/items/srv-a/reminder"))
                .and(wiremock::matchers::body_json(serde_json::json!(
                    {"datetime":"2026-10-01T09:00:00Z"}
                )))
                .respond_with(move |_: &_| {
                    ah.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let bh = b_hits.clone();
            Mock::given(method("PUT")).and(path("/api/kanban/l1/items/srv-b/reminder"))
                .respond_with(move |_: &_| {
                    bh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','B','Home','kanban','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        // Poisoned row: the crossed binding — reconcile stamped srv-b (the item at
        // the row's stored path "0") while the row kept its text "a".
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date, server_item_id)
             VALUES ('it-1','l1',NULL,'a',0,0,'0',0,'todo',NULL,NULL,'srv-b')", []).unwrap();
        outbox::enqueue(&conn, "set_reminder", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "datetime": "2026-10-01T09:00:00Z"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "the cross-drift reminder must replay on the text-resolved id");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(a_hits.load(Ordering::SeqCst), 1, "the PUT must hit the text-resolved item srv-a exactly once");
        assert_eq!(b_hits.load(Ordering::SeqCst), 0, "the poisoned crossed id srv-b must NEVER receive the reminder (silent mis-target)");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        let state: String = conn.query_row(
            "SELECT state FROM outbox WHERE entity='checklist_item' AND op_type='set_reminder'", [], |r| r.get(0)).unwrap();
        assert_eq!(state, "done", "the cross-drift op must complete, not conflict");
    }

    #[tokio::test]
    async fn set_reminder_text_mismatch_unresolvable_conflicts() {
        // T3-I1 (R1, the disclosed cost, fenced): a set_reminder replaying behind the
        // row's own text edit — the edit op replays FIRST (FIFO), its PATCH is refused
        // (409) so the row text "a-edited" is on NO snapshot item, and the edit is
        // still unpushed when the reminder replays. The own-claim memo still resolves
        // the stored path, and the row carries its (locally-correct) id: the pre-impl
        // arm would silently PUT it (200). The row-text cross-check must refuse and
        // the exact text scan (zero matches) must sentinel-conflict — NEVER a silent
        // write while the row text is unverified. NOTE: the ahead-of-it refused edit
        // op is REQUIRED for RED (a single-op run already conflicts pre-impl via the
        // text fallback before the stable-id block — indistinguishable), so the run
        // carries 2 conflicts (edit + reminder).
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let put_hits = Arc::new(AtomicUsize::new(0));
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"B","category":"Home","type":"kanban","items":[
                    {"id":"srv-a","index":0,"text":"a","completed":false,"status":"todo"}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        // the row's text edit is refused — "a-edited" never reaches the server
        Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
            .respond_with(ResponseTemplate::new(409).set_body_string("conflict"))
            .mount(&s).await;
        {
            let ph = put_hits.clone();
            Mock::given(method("PUT")).and(path("/api/kanban/l1/items/srv-a/reminder"))
                .and(wiremock::matchers::body_json(serde_json::json!(
                    {"datetime":"2026-10-01T09:00:00Z"}
                )))
                .respond_with(move |_: &_| {
                    ph.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','B','Home','kanban','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date, server_item_id)
             VALUES ('it-1','l1',NULL,'a-edited',0,0,'0',0,'todo',NULL,NULL,'srv-a')", []).unwrap();
        outbox::enqueue(&conn, "update", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "text": "a-edited"})).unwrap();
        outbox::enqueue(&conn, "set_reminder", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "datetime": "2026-10-01T09:00:00Z"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 0, "nothing may push: the edit is refused and the reminder must conflict");
        assert_eq!(stats.conflicts, 2, "the refused edit AND the reminder both land conflict (FIFO continues past the 409)");
        assert_eq!(put_hits.load(Ordering::SeqCst), 0, "NEVER a silent reminder write while the row text is unresolvable");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        let (state, err): (String, Option<String>) = conn.query_row(
            "SELECT state, last_error FROM outbox WHERE entity='checklist_item' AND op_type='set_reminder'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(state, "conflict", "the reminder op must land conflict");
        assert!(err.as_deref().unwrap_or("").starts_with("unresolved item op"),
            "the reminder must conflict via the unresolved-op sentinel, got: {err:?}");
        let ustate: String = conn.query_row(
            "SELECT state FROM outbox WHERE entity='checklist_item' AND op_type='update'", [], |r| r.get(0)).unwrap();
        assert_eq!(ustate, "conflict", "the refused text edit must be a mapped conflict (FIFO continues)");
    }

    #[tokio::test]
    async fn set_reminder_clear_replays_as_delete() {
        // payload datetime null -> client None -> DELETE on the reminder route.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let del_hits = Arc::new(AtomicUsize::new(0));
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"B","category":"Home","type":"kanban","items":[
                    {"id":"srv-1","index":0,"text":"Dentist","completed":false,"status":"todo"}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        {
            let dh = del_hits.clone();
            Mock::given(method("DELETE")).and(path("/api/kanban/l1/items/srv-1/reminder"))
                .respond_with(move |_: &_| {
                    dh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','B','Home','kanban','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date, server_item_id)
             VALUES ('it-1','l1',NULL,'Dentist',0,0,'0',0,'todo',NULL,NULL,'srv-1')", []).unwrap();
        outbox::enqueue(&conn, "set_reminder", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "datetime": null})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "the clear op must replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(del_hits.load(Ordering::SeqCst), 1, "datetime null must replay as DELETE (binding ruling)");
    }

    #[tokio::test]
    async fn set_reminder_on_non_kanban_conflicts_without_http() {
        // Replay-time defense: a non-kanban owning list conflicts BEFORE any
        // fetch — every mock counter stays at 0.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let get_hits = Arc::new(AtomicUsize::new(0));
        let put_hits = Arc::new(AtomicUsize::new(0));
        let s = MockServer::start().await;
        {
            let gh = get_hits.clone();
            Mock::given(method("GET")).and(path("/api/checklists"))
                .respond_with(move |_: &_| {
                    gh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "checklists": [{"id":"l1","title":"R","category":"Home","items":[
                            {"id":"srv-1","index":0,"text":"plain","completed":false}
                        ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
                    }))
                })
                .mount(&s).await;
        }
        {
            let ph = put_hits.clone();
            Mock::given(method("PUT")).and(path("/api/kanban/l1/items/srv-1/reminder"))
                .respond_with(move |_: &_| {
                    ph.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','R','Home','regular','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date, server_item_id)
             VALUES ('it-1','l1',NULL,'plain',0,0,'0',0,NULL,NULL,NULL,'srv-1')", []).unwrap();
        outbox::enqueue(&conn, "set_reminder", "checklist_item", "it-1",
            &serde_json::json!({"item_local_id": "it-1", "checklist_id": "l1", "datetime": "2026-10-01T09:00:00Z"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1, "a non-kanban set_reminder must conflict (unresolved-op classification)");
        assert_eq!(stats.pushed, 0);
        assert_eq!(get_hits.load(Ordering::SeqCst), 0, "the gate must fire BEFORE the snapshot fetch");
        assert_eq!(put_hits.load(Ordering::SeqCst), 0, "no reminder write off-family");
        let state: String = conn.query_row(
            "SELECT state FROM outbox WHERE entity='checklist_item' AND op_type='set_reminder'", [], |r| r.get(0)).unwrap();
        assert_eq!(state, "conflict");
        let err: Option<String> = conn.query_row(
            "SELECT last_error FROM outbox WHERE entity='checklist_item' AND op_type='set_reminder'", [], |r| r.get(0)).unwrap();
        let err = err.as_deref().unwrap_or("");
        assert!(err.starts_with("unresolved item op") && err.contains("reminders only work on kanban boards"),
            "the gate must conflict via the unresolved-op sentinel with the gate message, got: {err:?}");
    }

    // ---- 2026-09-29: delete replay without the local row (v0.21.3) ----
    // delete_item_inner removes the row at enqueue time, but the delete arm's
    // resolve read that row — every rowless delete replay was a guaranteed
    // "unresolved item op <uid>" conflict with an EMPTY label in the dialog
    // (user report: deleting an appointment produced exactly that). The op now
    // carries a resolve snapshot (server_path + text) captured before the row
    // goes, and conflicts speak human ("card ... no longer exists ...").
    // Row-gone deletes resolved by keep-mine mark DONE (the end state the user
    // asked for already exists) instead of requeueing into the same conflict.

    #[tokio::test]
    async fn item_delete_replays_via_payload_snapshot_after_row_deleted() {
        let s = MockServer::start().await;
        // snapshot fetch: same card the deletion targets, at path "0"
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [ { "id": "l1", "title": "Appointments", "category": "Home", "type": "kanban",
                    "items": [ { "id": "srv-1", "index": 0, "text": "Dentist checkup", "completed": false, "status": "todo" } ],
                    "createdAt": "2024-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z" } ]
            })))
            .mount(&s).await;
        let delete_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dh = delete_hits.clone();
        Mock::given(method("DELETE")).and(path("/api/checklists/l1/items/0"))
            .respond_with(move |_: &wiremock::Request| {
                dh.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success": true}))
            })
            .mount(&s).await;
        let mut conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "Appointments".into(), category: "Home".into() }).unwrap();
        conn.execute("UPDATE checklists SET id='l1', list_type='kanban', dirty=0 WHERE id=?1", [&list.id]).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date)
             VALUES ('it-1', 'l1', NULL, 'Dentist checkup', 0, 0, '0', 0, 'todo', NULL, NULL)",
            [],
        ).unwrap();
        // the REAL delete flow: local row removed at enqueue time, op carries the snapshot
        delete_item_inner(&mut conn, "l1", "it-1").unwrap();
        let payload: String = conn.query_row(
            "SELECT payload FROM outbox WHERE op_type='delete' AND entity='checklist_item'",
            [], |r| r.get(0)).unwrap();
        assert!(payload.contains(r#""snapshot""#), "delete op must carry a resolve snapshot");
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 0, "snapshot-guided delete must replay, not conflict");
        assert_eq!(stats.pushed, 1);
        assert_eq!(delete_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn item_delete_conflict_names_card_when_target_vanished() {
        let s = MockServer::start().await;
        // the card vanished from the server snapshot (archived or deleted elsewhere):
        // only "other" remains, so neither the stored path nor the text can resolve.
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [ { "id": "l1", "title": "Appointments", "category": "Home", "type": "kanban",
                    "items": [ { "index": 0, "text": "other", "completed": false, "status": "todo" } ],
                    "createdAt": "2024-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z" } ]
            })))
            .mount(&s).await;
        let mut conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "Appointments".into(), category: "Home".into() }).unwrap();
        conn.execute("UPDATE checklists SET id='l1', list_type='kanban', dirty=0 WHERE id=?1", [&list.id]).unwrap();
        delete_item_inner(&mut conn, "l1", "it-1").unwrap();
        // delete_item_inner is a no-op (no row -> nothing to delete, no op) — seed the
        // vanished-target case manually the way a real stale row + real delete produces it:
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, dirty, status, priority, target_date)
             VALUES ('it-1', 'l1', NULL, 'Dentist checkup', 0, 0, '0', 0, 'todo', NULL, NULL)",
            [],
        ).unwrap();
        delete_item_inner(&mut conn, "l1", "it-1").unwrap(); // row now gone, snapshot-bearing op queued
        // make the target vanish from the SERVER snapshot too: override the catalog
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [ { "id": "l1", "title": "Appointments", "category": "Home", "type": "kanban",
                    "items": [ { "index": 0, "text": "other", "completed": false, "status": "todo" } ],
                    "createdAt": "2024-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z" } ]
            })))
            .mount(&s).await;
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1);
        let conflicts = list_conflicts_inner(&conn).unwrap();
        assert_eq!(conflicts.len(), 1);
        // human message: names the card, no bare internal id
        let err = conflicts[0].last_error.clone().unwrap_or_default();
        // the stored path now holds another card: the conflict must state the drift
        // (never auto-resolve a delete onto a different card) and name what sits there
        assert!(err.contains("drifted"), "conflict must state the drift: {err}");
        assert!(err.contains(r#""other""#), "conflict must name the occupant: {err}");
        // label falls back to the snapshot text (row was deleted at enqueue time)
        assert_eq!(conflicts[0].label.as_deref(), Some("Dentist checkup"));
    }

    
    #[tokio::test]
    async fn item_delete_conflict_stays_human_when_both_path_and_text_gone() {
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [ { "id": "l1", "title": "Appointments", "category": "Home", "type": "kanban",
                    "items": [ { "index": 0, "text": "other", "completed": false, "status": "todo" } ],
                    "createdAt": "2024-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z" } ]
            })))
            .mount(&s).await;
        let mut conn = db();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "Appointments".into(), category: "Home".into() }).unwrap();
        conn.execute("UPDATE checklists SET id='l1', list_type='kanban', dirty=0 WHERE id=?1", [&list.id]).unwrap();
        // op was queued against a stored path that ALSO no longer exists (server reindexed past it):
        outbox::enqueue(&conn, "delete", "checklist_item", "gone-1",
            &serde_json::json!({"checklist_id": "l1", "item_local_id": "gone-1",
                "snapshot": {"server_path": "7", "text": "Dentist checkup"}})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.conflicts, 1);
        let conflicts = list_conflicts_inner(&conn).unwrap();
        let err = conflicts[0].last_error.clone().unwrap_or_default();
        assert!(err.contains("deleted or archived elsewhere"), "reason must be stated: {err}");
        assert!(err.contains("Dentist checkup"), "conflict must name the card: {err}");
        assert_eq!(conflicts[0].label.as_deref(), Some("Dentist checkup"));
    }

    #[tokio::test]
    async fn keep_mine_on_rowless_delete_marks_done() {
        // keep-mine on a delete whose row is gone must NOT requeue into the same
        // conflict loop: the deletion's end state already exists, so it resolves as done.
        let conn = db();
        outbox::enqueue(&conn, "delete", "checklist_item", "gone-1",
            &serde_json::json!({"checklist_id": "l1", "item_local_id": "gone-1",
                "snapshot": {"server_path": "0", "text": "Dentist checkup"}})).unwrap();
        conn.execute("UPDATE outbox SET state='conflict', last_error='unresolved item op: card \"Dentist checkup\" no longer exists on the server (deleted or archived elsewhere)' WHERE op_type='delete'", []).unwrap();
        conn.execute("UPDATE outbox SET seq=9", []).unwrap();
        keep_mine_rowless_delete(&conn, 9).unwrap();
        let (state, attempts): (String, i64) = conn.query_row(
            "SELECT state, attempts FROM outbox WHERE seq=9", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(state, "done");
        assert_eq!(attempts, 0);
    }

    // ------------------------------------------------------------------
    // T3: recurrence sweep seat in close_item_group (R-rec-5). The seat sits
    // BETWEEN items::reconcile and mark_list_synced and is non-fatal
    // (log::warn on error; the push run NEVER aborts on a sweep failure).
    // Harness = byte-mirror of status_move_replays_to_resolved_path (catalog
    // body field names, list insert + remap, row shape) with the set_date
    // PATCH mock of item_set_date_ops_replay_as_target_date_patches; the
    // brief's `(i64,)` tuple query shape adapted to the scalar i64 shape
    // (Task 2 D2 precedent).

    #[tokio::test]
    async fn group_close_sweeps_due_recurring_after_reconcile() {
        // Seed a recurring completed due row + one queued set_date op for it. The
        // seed carries server_path='0' + server_item_id='sid-1' (+ text matching
        // the mocked snapshot item) so the group-close reconcile CLAIMS the row
        // (arm A + drift signature: same text at the stamped path) instead of
        // deleting/reinserting it unclaimed. The catalog shows the card
        // COMPLETED — the server-checked claim completes the local row, then the
        // sweep seat rolls it. push_pending replays the op, group-close
        // reconciles, then the sweep rolls it: row completed=0 AND new pending
        // ops appeared beyond the replayed one.
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [ { "id": "l1", "title": "B", "category": "Home", "type": "kanban",
                    "items": [ { "id": "sid-1", "index": 0, "text": "card", "completed": true, "status": "todo" } ],
                    "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z" } ]
            })))
            .mount(&s).await;
        // the replayed set_date op (check-op class, fresh snapshot) PATCHes the card's date
        Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success": true})))
            .mount(&s).await;
        let mut conn = crate::db::test_conn();
        let list = checklists::insert_local_list(&conn, &checklists::NewChecklist { title: "B".into(), category: "Home".into() }).unwrap();
        // same remap as status_move_replays_to_resolved_path: bind the mocked server id + clear dirty
        conn.execute("UPDATE checklists SET id='l1', dirty=0 WHERE id=?1", [&list.id]).unwrap();
        conn.execute(
            "INSERT INTO checklist_items (local_id, checklist_id, parent_id, text, completed, position, server_path, server_item_id, dirty, status, priority, target_date, recurrence)
             VALUES ('i-1', 'l1', NULL, 'card', 1, 0, '0', 'sid-1', 0, 'todo', NULL, NULL, ?1)",
            [r#"{"rrule":"FREQ=DAILY;INTERVAL=1","dtstart":"2026-10-01T00:00:00+00:00","nextDue":"2026-10-01T00:00:00+00:00"}"#],
        ).unwrap();
        outbox::enqueue(&conn, "set_date", "checklist_item", "i-1",
            &serde_json::json!({"item_local_id": "i-1", "checklist_id": "l1", "targetDate": "2026-10-01"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "the queued set_date op must replay");
        assert_eq!(stats.conflicts, 0);
        let row = crate::db::items::get(&conn, "i-1").unwrap().unwrap();
        // jotty-rec (1.30.0 disclosed reshape): the mocked catalog item carries
        // NO recurrence field, so the group-close reconcile now CLEARS the
        // local column (server owns recurrence on clean rows) and the sweep
        // seat correctly finds nothing to roll. The seat's POSITION stays
        // fenced by the reconcile-then-sweep ordering claims already carried by
        // the pull-seat twin (pull_sweep_runs_after_reconcile...) and by
        // sweep_skips_server_stamped_rows... — this fence now pins the
        // no-roll-without-local-rule contract: zero NEW pending ops + the
        // replayed op done.
        assert!(row.completed, "the server-flagged completion claims the clean row");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM outbox WHERE state='pending'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "no sweep ops may appear after the column-clearing reconcile");
    }

    // ------------------------------------------------------------------
    // P8 Task 1: card-detail replay arms ("set_note_desc" / "set_est_time" /
    // "set_prio", entity checklist_item). Payload keys are EXACTLY what the
    // arms read: checklist_id, item_local_id, description / estimatedTime /
    // priority (null = clear). Every op resolves via fetch_list_snapshot +
    // resolve_item_target (update_arm=false — TEXT-VERIFIED writes, check-op
    // class: a mis-targeted detail write stamps the WRONG card), then ONE
    // PATCH via the new single-field client methods. Per-endpoint hit
    // counters (T12 N1 class) pin the wire body AND the target path.

    #[tokio::test]
    async fn item_set_note_desc_ops_replay_as_description_patches() {
        // one SET + one CLEAR op on the same card in one run: both PATCH the
        // resolved path; description string = set, null = clear (key ALWAYS
        // present — probe-verified 1.28.0). The drifted path "1" must never
        // be hit.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-a","index":0,"text":"a","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        let set_hits = Arc::new(AtomicUsize::new(0));
        let clear_hits = Arc::new(AtomicUsize::new(0));
        let wrong_hits = Arc::new(AtomicUsize::new(0));
        {
            let sh = set_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"description":"step 1: sand"})))
                .respond_with(move |_: &_| {
                    sh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let ch = clear_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"description": null})))
                .respond_with(move |_: &_| {
                    ch.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            // mis-target pin: NO matcher for any body at a drifted path "1"
            let wh = wrong_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/1"))
                .respond_with(move |_: &_| {
                    wh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        outbox::enqueue(&conn, "set_note_desc", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "description": "step 1: sand"})).unwrap();
        outbox::enqueue(&conn, "set_note_desc", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "description": null})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 2, "set + clear ops must both replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        assert_eq!(set_hits.load(Ordering::SeqCst), 1, "set op must PATCH description string at the card's path");
        assert_eq!(clear_hits.load(Ordering::SeqCst), 1, "clear op must PATCH description null (key always present)");
        assert_eq!(wrong_hits.load(Ordering::SeqCst), 0, "no other path may receive a description PATCH");
    }

    #[tokio::test]
    async fn item_set_note_desc_drift_resolves_by_text_never_the_stale_path() {
        // drifted-snapshot case (mis-target class discipline): the row synced
        // when "a" sat at path "1"; a peer insert moved it to "0" and "y" now
        // occupies the stale path. resolve_item_target(update_arm=false) is
        // TEXT-VERIFIED, so the PATCH must land on "a" at its NEW path — a
        // description written to the stale path would stamp the WRONG card.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{
                    "id":"l1","title":"L","category":"Home","type":"simple",
                    "items": [
                        {"id":"srv-a","index":0,"text":"a","completed":false},
                        {"id":"srv-y","index":1,"text":"y","completed":false}
                    ],
                    "createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"
                }]
            })))
            .mount(&s).await;
        let patch_hits = Arc::new(AtomicUsize::new(0));
        let stale_hits = Arc::new(AtomicUsize::new(0));
        {
            let ph = patch_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"description":"x"})))
                .respond_with(move |_: &_| {
                    ph.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let sh = stale_hits.clone();
            // NO body matcher: counts the drifted path even if hit with a wrong body
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/1"))
                .respond_with(move |_: &_| {
                    sh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        // the row synced when "a" sat at path "1"
        conn.execute("UPDATE checklist_items SET server_path='1', dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        outbox::enqueue(&conn, "set_note_desc", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "description": "x"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1, "the drifted op must resolve by text and replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(patch_hits.load(Ordering::SeqCst), 1, "text-verified resolve must PATCH the card at its NEW path 0");
        assert_eq!(stale_hits.load(Ordering::SeqCst), 0, "the drifted stored path \"1\" (now holds y) must never be patched");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }

    #[tokio::test]
    async fn item_set_est_time_ops_replay_as_estimated_time_patches() {
        // estimatedTime travels as a JSON INTEGER (i64); null clears. Both ops
        // replay on one run; hit counters per endpoint pin the exact body AND
        // the path (integer-only wire shape: a float body would never match
        // the {"estimatedTime":3} mock — upstream truncates fractions itself).
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-a","index":0,"text":"a","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        let set_hits = Arc::new(AtomicUsize::new(0));
        let clear_hits = Arc::new(AtomicUsize::new(0));
        let wrong_hits = Arc::new(AtomicUsize::new(0));
        {
            let sh = set_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"estimatedTime":3})))
                .respond_with(move |_: &_| {
                    sh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let ch = clear_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"estimatedTime": null})))
                .respond_with(move |_: &_| {
                    ch.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let wh = wrong_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/1"))
                .respond_with(move |_: &_| {
                    wh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        outbox::enqueue(&conn, "set_est_time", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "estimatedTime": 3})).unwrap();
        outbox::enqueue(&conn, "set_est_time", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "estimatedTime": null})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 2, "set + clear ops must both replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        assert_eq!(set_hits.load(Ordering::SeqCst), 1, "set op must PATCH estimatedTime as an INTEGER (3, not 3.0)");
        assert_eq!(clear_hits.load(Ordering::SeqCst), 1, "clear op must PATCH estimatedTime null");
        assert_eq!(wrong_hits.load(Ordering::SeqCst), 0, "no other path may receive an estimatedTime PATCH");
    }

    #[tokio::test]
    async fn item_set_prio_ops_replay_as_priority_patches() {
        // priority string ("high") = set, null = clear; both ops replay on one
        // run with per-endpoint hit counters + the mis-target pin.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let s = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "checklists": [{"id":"l1","title":"L","category":"Home","items":[
                    {"id":"srv-a","index":0,"text":"a","completed":false}
                ],"createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]
            })))
            .mount(&s).await;
        let set_hits = Arc::new(AtomicUsize::new(0));
        let clear_hits = Arc::new(AtomicUsize::new(0));
        let wrong_hits = Arc::new(AtomicUsize::new(0));
        {
            let sh = set_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"priority":"high"})))
                .respond_with(move |_: &_| {
                    sh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let ch = clear_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/0"))
                .and(wiremock::matchers::body_json(serde_json::json!({"priority": null})))
                .respond_with(move |_: &_| {
                    ch.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        {
            let wh = wrong_hits.clone();
            Mock::given(method("PATCH")).and(path("/api/checklists/l1/items/1"))
                .respond_with(move |_: &_| {
                    wh.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true}))
                })
                .mount(&s).await;
        }
        let mut conn = db();
        conn.execute("INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2024-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)", []).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        conn.execute("UPDATE checklist_items SET server_path='0', dirty=0 WHERE local_id=?1", [&it.local_id]).unwrap();
        outbox::enqueue(&conn, "set_prio", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "priority": "high"})).unwrap();
        outbox::enqueue(&conn, "set_prio", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "priority": null})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 2, "set + clear ops must both replay");
        assert_eq!(stats.conflicts, 0);
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        assert_eq!(set_hits.load(Ordering::SeqCst), 1, "set op must PATCH priority string at the card's path");
        assert_eq!(clear_hits.load(Ordering::SeqCst), 1, "clear op must PATCH priority null");
        assert_eq!(wrong_hits.load(Ordering::SeqCst), 0, "no other path may receive a priority PATCH");
    }

    // === L3 verify-after-write fences (push.rs) ===

    #[tokio::test]
    // RED mutation: remove the verify flush after note update; row keeps the
    // un-normalized bytes and stats.verified stays empty.
    // Force a REPLAY preflight: the first catalog fetch is missing the note,
    // so the guard cannot idempotency-consume or yield. The PUT goes through,
    // then the verify readback returns the server-normalized note.
    async fn l3_note_update_verify_adopts_normalized_bytes_and_reports_matched() {
        let s = MockServer::start().await;
        let get_hits = Arc::new(AtomicUsize::new(0));
        let put_hits = Arc::new(AtomicUsize::new(0));
        let get_hits_clone = get_hits.clone();
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(move |_: &wiremock::Request| {
                let n = get_hits_clone.fetch_add(1, Ordering::SeqCst);
                let body = if n == 0 {
                    // preflight guard: note absent -> Replay path
                    serde_json::json!({"notes": []})
                } else {
                    // verify readback: server-normalized bytes
                    serde_json::json!({
                        "notes": [{"id":"n1","title":"T","content":"hello","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-03T00:00:00.000Z","owner":"u"}]
                    })
                };
                ResponseTemplate::new(200).set_body_json(body)
            })
            .mount(&s).await;
        let put_hits_clone = put_hits.clone();
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(move |_: &wiremock::Request| {
                put_hits_clone.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "success": true,
                    "data": {"id":"n1","title":"T","content":"hello  ","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-03T00:00:00.000Z","owner":"u"}
                }))
            })
            .mount(&s).await;
        let mut conn = db();
        let local = notes::insert_local(&conn,
            &notes::NewNote { title: "T".into(), content: "hello  ".into(), category: "Home".into() }
        ).unwrap();
        conn.execute("UPDATE notes SET id='n1' WHERE id=?1", [&local.id]).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1",
            &serde_json::json!({"id":"n1","title":"T","content":"hello  ","category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(get_hits.load(Ordering::SeqCst), 2, "preflight guard + verify-after-write = two GET /api/notes");
        assert_eq!(put_hits.load(Ordering::SeqCst), 1, "the preflight must allow the PUT to fire");
        let row = notes::get(&conn, "n1").unwrap().unwrap();
        assert_eq!(row.content, "hello", "row must adopt the server-normalized bytes");
        assert!(!row.dirty);
        let v = stats.verified.iter().find(|o| o.entity == "note" && o.id == "n1").expect("verify outcome present");
        assert!(v.matched, "trailing-whitespace-only difference reports matched=true");
    }

    #[tokio::test]
    // RED mutation: keep the just-PUT content when the readback moved; row
    // must adopt the server's newer copy and report matched=false.
    // Force REPLAY by returning an absent note on the guard fetch.
    async fn l3_note_update_verify_adopts_server_copy_when_server_moved() {
        let s = MockServer::start().await;
        let get_hits = Arc::new(AtomicUsize::new(0));
        let get_hits_clone = get_hits.clone();
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(move |_: &wiremock::Request| {
                let n = get_hits_clone.fetch_add(1, Ordering::SeqCst);
                let body = if n == 0 {
                    serde_json::json!({"notes": []})
                } else {
                    serde_json::json!({
                        "notes": [{"id":"n1","title":"Newer Title","content":"newer body","category":"Work","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-05T00:00:00.000Z","owner":"u"}]
                    })
                };
                ResponseTemplate::new(200).set_body_json(body)
            })
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"n1","title":"T","content":"hello","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-03T00:00:00.000Z","owner":"u"}
            })))
            .mount(&s).await;
        let mut conn = db();
        let local = notes::insert_local(
            &conn,
            &notes::NewNote { title: "T".into(), content: "hello".into(), category: "Home".into() }
        ).unwrap();
        conn.execute("UPDATE notes SET id='n1' WHERE id=?1", [&local.id]).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1",
            &serde_json::json!({"id":"n1","title":"T","content":"hello","category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(get_hits.load(Ordering::SeqCst), 2, "preflight guard + verify readback = two GET /api/notes");
        let row = notes::get(&conn, "n1").unwrap().unwrap();
        assert_eq!(row.title, "Newer Title");
        assert_eq!(row.content, "newer body");
        assert_eq!(row.category, "Work");
        let v = stats.verified.iter().find(|o| o.entity == "note" && o.id == "n1").expect("verify outcome present");
        assert!(!v.matched, "server move between write and read reports matched=false");
    }

    #[tokio::test]
    // RED mutation: verify fetch failure aborts the cycle or re-queues the op.
    // Preflight fetch succeeds (note absent -> Replay); verify fetch fails.
    async fn l3_note_update_verify_fetch_failure_is_fail_soft() {
        let s = MockServer::start().await;
        let get_hits = Arc::new(AtomicUsize::new(0));
        let get_hits_clone = get_hits.clone();
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(move |_: &wiremock::Request| {
                let n = get_hits_clone.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"notes": []}))
                } else {
                    ResponseTemplate::new(500)
                }
            })
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"id":"n1","title":"T","content":"hello","category":"Home","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-03T00:00:00.000Z","owner":"u"}
            })))
            .mount(&s).await;
        let mut conn = db();
        let local = notes::insert_local(
            &conn,
            &notes::NewNote { title: "T".into(), content: "hello".into(), category: "Home".into() }
        ).unwrap();
        conn.execute("UPDATE notes SET id='n1' WHERE id=?1", [&local.id]).unwrap();
        outbox::enqueue(&conn, "update", "note", "n1",
            &serde_json::json!({"id":"n1","title":"T","content":"hello","category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(get_hits.load(Ordering::SeqCst), 2, "preflight guard + failed verify readback = two GET /api/notes");
        assert_eq!(stats.pushed, 1, "op stays done despite verify failure");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0, "completed op must not re-queue");
        let v = stats.verified.iter().find(|o| o.entity == "note" && o.id == "n1").expect("verify outcome present");
        assert!(!v.matched, "failed verify fetch reports matched=false");
    }

    #[tokio::test]
    // RED mutation: delete verify absence resurrects the local row or crashes.
    async fn l3_note_delete_verify_absence_is_matched_end_state() {
        let s = MockServer::start().await;
        let get_hits = Arc::new(AtomicUsize::new(0));
        let get_hits_clone = get_hits.clone();
        Mock::given(method("GET")).and(path("/api/notes"))
            .respond_with(move |_: &wiremock::Request| {
                get_hits_clone.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"notes": []}))
            })
            .mount(&s).await;
        Mock::given(method("DELETE")).and(path("/api/notes/n1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success": true})))
            .mount(&s).await;
        let mut conn = db();
        let local = notes::insert_local(
            &conn,
            &notes::NewNote { title: "T".into(), content: "hello".into(), category: "Home".into() }
        ).unwrap();
        conn.execute("UPDATE notes SET id='n1' WHERE id=?1", [&local.id]).unwrap();
        notes::soft_delete_local(&conn, "n1").unwrap();
        outbox::enqueue(&conn, "delete", "note", "n1", &serde_json::json!({"id":"n1"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(get_hits.load(Ordering::SeqCst), 1, "delete has one verify-after-write GET");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
        let row = notes::get(&conn, "n1").unwrap();
        assert!(row.is_none() || row.as_ref().unwrap().deleted_at.is_some(), "local tombstone must stay after delete verify");
        let v = stats.verified.iter().find(|o| o.entity == "note" && o.id == "n1").expect("verify outcome present");
        assert!(v.matched, "absent readback after delete is the matched end state");
    }

    #[tokio::test]
    // RED mutation: checklist verify batch is skipped or mismatched envelope is
    // not adopted; the existing group-close reconcile for items is NOT duplicated.
    // Force a REPLAY preflight by returning an empty catalog on the guard fetch.
    async fn l3_checklist_update_verify_adopts_server_envelope() {
        let s = MockServer::start().await;
        let get_hits = Arc::new(AtomicUsize::new(0));
        let get_hits_clone = get_hits.clone();
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |_: &wiremock::Request| {
                let n = get_hits_clone.fetch_add(1, Ordering::SeqCst);
                let body = if n == 0 {
                    serde_json::json!({"checklists": []})
                } else {
                    serde_json::json!({
                        "checklists": [{"id":"l1","title":"Server Title","category":"Work","type":"simple","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-05T00:00:00.000Z","items":[]}]
                    })
                };
                ResponseTemplate::new(200).set_body_json(body)
            })
            .mount(&s).await;
        Mock::given(method("PUT")).and(path("/api/checklists/l1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success": true})))
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','Local Title','Home','simple','2026-01-01T00:00:00.000Z','2026-01-02T00:00:00.000Z',0)",
            [],
        ).unwrap();
        outbox::enqueue(&conn, "update", "checklist", "l1",
            &serde_json::json!({"id":"l1","title":"Local Title","category":"Home"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(get_hits.load(Ordering::SeqCst), 2, "preflight guard + verify readback = two GET /api/checklists");
        let row = checklists::get_checklist(&conn, "l1").unwrap().unwrap();
        assert_eq!(row.title, "Server Title");
        assert_eq!(row.category, "Work");
        let v = stats.verified.iter().find(|o| o.entity == "checklist" && o.id == "l1").expect("verify outcome present");
        assert!(!v.matched, "divergent envelope reports matched=false");
    }

    #[tokio::test]
    // RED mutation: item group close fires more than once per list or the
    // existing single-close behavior breaks.
    async fn l3_item_group_close_still_reconciles_exactly_once() {
        let s = MockServer::start().await;
        let catalog_hits = Arc::new(AtomicUsize::new(0));
        let catalog_hits_clone = catalog_hits.clone();
        Mock::given(method("GET")).and(path("/api/checklists"))
            .respond_with(move |_: &wiremock::Request| {
                catalog_hits_clone.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "checklists": [{"id":"l1","title":"L","category":"Home","type":"simple","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z","items":[
                        {"id":"i1","index":0,"text":"a","completed":false}
                    ]}]
                }))
            })
            .mount(&s).await;
        Mock::given(method("POST")).and(path("/api/checklists/l1/items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"success":true,"data":{"id":"i1"}})))
            .mount(&s).await;
        let mut conn = db();
        conn.execute(
            "INSERT INTO checklists (id, title, category, list_type, created_at, updated_at, dirty) VALUES ('l1','L','Home','simple','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0)",
            [],
        ).unwrap();
        let it = crate::db::items::insert_local(&conn, &crate::db::items::NewItem {
            checklist_id: "l1".into(), parent_local_id: None, text: "a".into(), status: None, priority: None, target_date: None,
        }).unwrap();
        outbox::enqueue(&conn, "create", "checklist_item", &it.local_id,
            &serde_json::json!({"item_local_id": it.local_id, "checklist_id": "l1", "text": "a"})).unwrap();
        let client = JottyClient::new(&s.uri(), "ck").unwrap();
        let stats = push_pending(&mut conn, &client).await.unwrap();
        assert_eq!(stats.pushed, 1);
        assert_eq!(catalog_hits.load(Ordering::SeqCst), 2, "item replay snapshot + group-close reconcile = two GET /api/checklists");
        assert_eq!(outbox::pending_count(&conn).unwrap(), 0);
    }
}

