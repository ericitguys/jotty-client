# Bulletproof Sync — design (2026-12-11)

Status: PROPOSED (awaiting Adama's go). Inputs: 4 parallel independent kimi leaves on frozen
`54f9e3c0` (pull/store, push/outbox, editor/live, design) + controller verification of the
load-bearing findings against HEAD. Full finding texts: `/tmp/kimi-review/findings-leaf-{p,q,e,d}.md`
(leaf-d's proposal inline below; copies pruned with /tmp — the digests live in this doc).

Ruling being implemented: **THE SERVER IS THE MASTER** — a client with an offline cache must
never overwrite newer master content; a client's own legitimately-newer work must converge
without data-loss, without duplicates, and without wedging the queue.

## 0. Where we are today (verified)

Provably strong (fences + 3 review rounds):
- note/update replay: per-cycle first-sight edit-clock guard, op-chain convergence, full-field
  idempotency, yield+adopt on newer server state, catalog-failure degrade, sequenced-catalog
  race fence.
- note/create retry fingerprint remap; pull truth-win + dirty shields; command-layer atomicity
  (row edit + outbox enqueue in ONE transaction, verified); item resolve/rebuild with claims;
  reorder endpoint replay with drift cross-check; push-before-pull ordering; single-flight sync.

Gaps found by the 4-leaf audit (7 HIGH, 12 MEDIUM, 9 LOW across leaves; all verified or
code-shape-confirmed by the controller):

### HIGHs
| # | Leaf | Finding | Verified |
|---|---|---|---|
| H1 | P | A dirty row whose op is dead or stuck NEVER repairs: pending transient ops retry forever (no attempts ceiling), conflicted rows stay dirty (pull skips), queue head of a poison op blocks the whole FIFO. No UI signal. | code+shape |
| H2 | P | The conflict UI's "keep server" is broken: `mark_done` + `do_sync` but the row's `dirty` bit is never cleared, so the pull's dirty-shield blocks the very server truth the user asked for (commands/mod.rs:1049-1064). | CONFIRMED (read :1049-1064) |
| H3 | P | Single-page catalog assumption: if upstream paginates, the tombstone pass mass-deletes live rows. Unprobed hazard. | code (no page params) |
| H4 | Q | Crash-before-ack duplicate creates: note/create fingerprints only when `attempts >= 1` (crash before mark_done leaves attempts=0 → re-POST); checklist/item creates have NO dedupe at all; item create endpoint returns no id. | code |
| H5 | Q | Checklist update/delete are blind PUTs: no catalog fetch, no stamp compare (`push.rs:354-367` mark_list_synced(now())) → offline rename clobbers a newer server rename. | CONFIRMED (read) |
| H6 | E | Retranscribe remount race: `App.noteSaved` remounts the editor (contentNonce) while the OLD editor's `useAutosave` unmount-cleanup flushes its stale content — overwriting the just-written transcription. | code shape |
| H7 | E | Deleting the open note races the unmount flush: `update_note_inner` has no `deleted_at` guard → the flush resurrects a dirty soft-deleted row and queues a post-delete update. | code+shape |

### MEDIUMs (grouped)
- Pull/law level: dirty = whole-row skip (unrelated server field updates pile up; categories
  derived-only); conflicted ITEM rows not shielded (shield checks state='pending' only →
  reconcile overwrites server's status/date while keeping text, clearing dirty); row
  resurrection never clears `deleted_at`; checklist tombstone orphans item rows (soft delete
  ≠ FK cascade); RFC3339 STRING compare in pull metadata LWW gates (format variants misorder).
- Push level: item update stored-path identity can patch the WRONG card (path-tenant text
  unchecked in the update arm); reconcile op clobbers concurrent server reorder; board-column +
  `set_item_recurrence_remote` are DIRECT online writes (offline = edit lost, no queue, no
  crash semantics); catalog-failure degrades the WHOLE cycle to blind replay for remaining
  note/update ops (law challenge: better to SKIP note-updates this cycle than replay unguarded);
  item create retry can duplicate (no id, no fingerprint).
- Editor level: armed editor DROPS remote updates and never catches up on disarm → the next
  flush treats stale surface content as a fresh edit and overwrites the server (the law's
  biggest hole: "server-master applies to IDLE surfaces" exists but the IDLE transition never
  replays the dropped update); the category input's separate useState is not updated by the
  reload gate → the next body keystroke silently REVERTS the server's category change
  (`metaRef` writes the stale category into the enqueue); `setContent` during IME composition;
  timer closure saves creation-time `v` (fragile).

LOWs: 404-on-delete → user conflict (idempotency), stale reorder payloads wedge when membership
changed, retry storms/no backoff/1-op batches, `loadedStampRef` staleness → self-reload churn,
two parallel reload gates, content-only marker vs formatting-only keystrokes, force-kill loses
armed keystrokes (no beforeunload/staging), categories-as-strings drift, delete nonce.

## 1. Bulletproof target invariants (from leaf-D, adopted)

- I1 Convergence: every client reaches the same canonical state after finite successful cycles.
- I2 No data loss: any mutation durable in SQLite survives crash/retry/replay.
- I3 No duplicates: retries never create server entities twice (deterministic fingerprints).
- I4 Bounded divergence: every difference heals on the next cycle OR is user-visible with repair.
- I5 Quiescence: converged states stop mutating traffic (no LWW ping-pong, no verification churn).
- I6 Observability: every conflict/adopt/yield/normalization is journaled and user-visible.
- I7 Offline-first latency: UI mutations never wait on the network; the queue is the durability layer.

## 2. The layers (sequenced; each stage keeps the existing green fences green)

### L0 — Freeze current invariants (no new behavior)
Encode the proven guarantees as failing-fast tests: note/update preflight fence set, note/create
remap, pull dirty-skip + truth-win, item resolve, push-before-pull order, command atomicity.

### L1 — Generalize the server-master guard to EVERY mutator (fixes H1/H2/H4/H5, most Ms)
1. Schema: outbox gains `client_op_id` (deterministic per local edit), `first_sight` stamp,
   `retry_at` (exponential backoff), attempts ceiling → `state='conflict'` (fixes the wedge,
   retry storms, gives poison ops a UI).
2. `sync/guard.rs`: the preflight, parameterized per entity — checklist envelope ops (fetch
   catalog, compare `updated_at`/title/category), item ops (text+path cross-check BEFORE any
   stored-path identity use in the update arm; wrong-card → conflict, not PATCH).
3. Create idempotency for ALL creates: on every create op sight (not only attempts>=1) probe
   the catalog for the fingerprint (note: title+content+category; checklist: title+list_type;
   item: text+status+parent) and adopt the existing entity instead of POSTing. Item create
   adopt-by-snapshot text after POST as a fallback. Delete ops: 404 on a delete = consumed (the
   desired end state already exists), not conflict.
4. Catalog-failure law CHANGED (leaf-Q finding, controller-ruled): on fetch failure, note/update
   ops are KEPT PENDING (skipped this run) instead of blind-replayed; everything else degrades
   as today. The old "plain replay" fence gets an honest fence-replacement with the new rule.
   Rationale: replaying unguarded can clobber master = making sync worse; waiting one cycle
   cannot.
5. Board-column CRUD + remote recurrence: either outbox op kinds (preferred) or explicit
   online-only gating in the UI (disabled offline with a visible reason).

### L2 — Per-row server-shadow + field-level merge (fixes whole-row-skip class)
- Every synced table gains `server_shadow` (JSON of last acknowledged server bytes) +
  `dirty_epoch` (monotonic bump per local edit).
- Pull becomes 3-way per field: server vs shadow vs local — local==shadow → adopt server;
  server==shadow → keep local (still queued); both differ → CONFLICT surfaced (not silently
  adopted). Fixes: unrelated-field pileup, yield-adopts-and-loses-other-field, tombstone/orphan
  cleanup, resurrection (present server row clears `deleted_at` via the shadow epoch compare),
  conflicted-item shielding.
- Conflict repair (fixes P-H2): keep-server ADOPTS the fetched server copy into the row (clear
  dirty) BEFORE do_sync; keep-mine re-enqueues with a FRESH payload snapshot + fresh op id.

### L3 — Verify-after-write (turns every 2xx into a proof)
After any successful mutation, GET the entity back and reconcile (adopt server's normalized
bytes; journal `server_normalized`). Fail-soft: verification failure is a journal event, not an
abort; next cycle re-proves.

### L4 — Audit sweep + pagination probe (fixes H3 + invisible drift)
Periodic/manual full-inventory compare (id-set + coarse fingerprints); heal clean divergences,
surface dirty ones. Probe catalog size: request with a large limit (or detect truncation
metadata) BEFORE tombstoning on any small page — tombstone only when the inventory is provably
complete. Wire to the scheduler at a low cadence; results feed I6.

### L5 — Journal + repair UX (I6)
`sync_journal` + `sync_divergence` tables; `list_divergences()` / `resolve_divergence(id, keep)`
commands (extending the existing conflicts endpoint); retention sweep; sync-status surface
shows open divergence count.

### ANNEX (opt-in, only his instance, NOT required) — close the last window
Client-only designs can DETECT, HEAL, BOUND races; only a server-side precondition can CLOSE
them. Two opt-in forms: (a) a tiny reverse proxy in front of jotty that mints
`ETag: "updated_at"` on GETs and enforces If-Match on PUT/DELETE (412 → yield event) — zero
server code changes; (b) an upstream patch adding `rev` columns. With the annex, the
fetch→write gap goes to PROVABLY zero; without it, L1-L5 leave a sub-second last-writer-wins
window (visible via I6, healable via L2/L4).

### Residual risks after L1-L5 (client-only, stock server — the honest answer to "bulletproof")
Concurrent fetch→write race (≤ seconds, healed + surfaced, not prevented); unknown server
normalizations beyond trailing-trim/ZWSP (adopted via L3, predicted never); catalog truncation
before first L4 probe; board-status/voice partial server citizenship; clock skew on
tie-breaks (LWW arbitrary ordering — mitigated by content fingerprints).

## 3. Sequenced delivery plan

| Stage | Content | Risk |
|---|---|---|
| 1 | L0 invariant tests + H1/H2 quick fixes (attempts ceiling, keep-server adopt, guardInFlightRef, loadedStampRef, category useState fix, timer closure, deleted_at guards in update/adopt paths, checklist tombstone orphan cleanup, RFC3339 parse in pull LWW gates) | low |
| 2 | L1 schema + checklist/item guards + create idempotency + 404-consume + catalog-failure rule change | medium |
| 3 | L2 shadow + field-level pull merge + repair semantics | medium |
| 4 | L3 verify-after-write | medium |
| 5 | L4 audit + pagination probe | low-med |
| 6 | L5 journal/UX; ANNEX docs if requested | low |

Each stage: kimi leaf review before the next (the standing law), gates green before push,
staged release per batch if wanted.

## 4. Open questions for Adama
1. Board columns + remote recurrence: queue them (L1.5) or accept online-only (UI disabled
   offline)? Current behavior: silent edit loss offline.
2. Force-kill durability: acceptable to lose ≤800ms of keystrokes (current), or stage
   keystrokes synchronously (draft table) for zero loss?
3. ANNEX: want the If-Match proxy on the homelab instance (small sidecar), or stay
   strictly client-only?
