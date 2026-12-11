# Spec: CAPTUREPIP #11 — checklist item reorder via the upstream endpoint (non-destructive replay)

**Date:** 2026-12-11 · **Tracker:** CAPTUREPIP #11 (`In Progress`) · **Status:** build (strict-TDD, single-seam in push.rs); release rides 0.38.0 with the blank-spacer fix (94d1ac8).

## Problem

The simple-list drag UI (ChecklistView, shipped 0.9.x) already writes a desired TOP-LEVEL order
(`ordered_top_level_ids`) through `reorder_items`. The outbox op replays via `rebuild_replay`
(sync/push.rs:628): fetch snapshot → reverse-delete EVERY server item → re-create in DFS order →
re-check completed → blanket `dirty=0` → empty-reconcile. That replay:

- issues ~2N+N deletes/creates/checks per move,
- re-creates items with `text + completed` only → **server-side loss of targetDate / reminder /
  recurrence metadata for every moved list** (dates live on the item on the wire),
- is the only reason the `no reorder endpoint` ruling (made at upstream 1.22.0) still stands.

## Wire facts (live-probed on the 1.28.0 dev container, scratch lists, 2026-12-11)

`PUT /api/checklists/{id}/items/reorder` body `{ activeItemId, overItemId, position, isDropInto }`:

- `200 {"success": true}`; stable item ids are PRESERVED through the move (no re-creation);
- `position: "after"|"before"` relative to `overItemId`; `isDropInto: true` makes the dragged item
  a CHILD of `overItemId` at child index 0;
- a moved PARENT travels WITH its children (subtree move);
- anchoring over a CHILD row with `isDropInto:false` nests the dragged item INTO that subtree —
  the derivation therefore anchors TOP-LEVEL rows only;
- a moved item carries its `completed` + `targetDate` through the move (probed);
- unknown ids → `404 {"error":"Item not found"}` (conflict-marking arms already cover 4xx).
- upstream `GET /api/checklists/{id}` returns `items` in position order, each with stable `id`.

## Design (locked 2026-12-11 — clarify timed out empty; recommended defaults recorded)

1. **Scope: simple lists, top-level rows, UI unchanged.** The drag surface already posts the
   desired order; children are not draggable; kanban within-column drag is NOT in scope (~#new item).
2. **Keep the outbox op + payload shape** (`("reorder","checklist_item")`,
   `{checklist_id, ordered_top_level_ids}`) — queued ops from older builds replay unchanged.
3. **New replay arm (`reorder_endpoint_replay`)** replacing the `rebuild_replay` call:
   1. Keep the M1 pre-commit guard: every top-level local row must appear in `ordered_*` else
      sentinel conflict (`unresolved item op …`).
   2. Fresh snapshot → top-level ordered (stable id, text) pairs.
   3. Map each desired row → stable id: `server_item_id` first, else exact stored text, else
      **FALL BACK to today's `rebuild_replay`** (locked default — unresolvable rename-drift).
      A fallback must happen BEFORE any endpoint call (no partial reordering).
   4. Derive the minimal move sequence (simulation, insertion-to-prefix): walking the desired
      order, each divergence moves `want[i]` — anchor `overItemId = want[i-1]` + `position:"after"`,
      or at i=0 anchor the simulated current first item + `position:"before"`. ≤N−1 calls, prefix
      monotone; server rows absent from the desired set survive trailing (NON-destructive upgrade
      over the wipe; shared/solo server-side rows are not deleted by a client reorder).
   5. Adopt stable ids: rows mapped by TEXT get `server_item_id` stamped from
      the snapshot at that point (accelerates future resolves; `server_path`
      stays reconcile-owned — no blanket `dirty=0`, no empty reconcile — the
      group-end pull runs normally and reconcile-by-id needs no wipe).
4. **Out-list:** child-row drag, kanban card drag, UI changes, payload-shape migration — all out.

## Test matrix (wiremock, mirroring push.rs test style)

- happy: desired [gamma,alpha,beta] vs server [alpha,beta,gamma] → TWO reorder PUTs, assert
  path + body literals per probe (activeItemId/overItemId/position/isDropInto), pushed=1, ops drained.
- no-op equal order → ZERO reorder calls.
- server extra row trails → only prefix moves; extra survives.
- server_item_id hit first; text fallback stamps server ids afterwards.
- unresolvable row → falls back to delete/create/check cascade (rebuild) + no reorder PUT.
- endpoint 404 → op marked conflict (existing arms).
- completed/targetDate fields are untouched by the arm (no metadata-bearing re-create).

## Probe scripts (scratch-entity evidence, /tmp, recreate if pruned)

`/tmp/p11-probe.py`, `/tmp/p11-probe2.py`, `/tmp/p11-probe3.py` (round-1 orphan cleaned by probe2).
