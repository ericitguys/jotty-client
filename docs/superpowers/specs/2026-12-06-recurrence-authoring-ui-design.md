# Recurrence authoring UI — server-authoritative (CAPTUREPIP #23)

Date: 2026-12-06. Design approved via clarify 2026-12-06 (5 picks, all recommended; the 5th was a targeted collision follow-up: simple lists = online-only authoring).

## Problem

Recurrences round-trip (shipped v0.33.0, #22) but the client still authors them DEVICE-LOCAL: the Kanban "Repeat" submenu calls `set_item_recurrence` (LOCAL-ONLY column write, never an outbox op) — other devices never see the rule, and the roll stays per-device. Server 1.30.0 carries recurrence over REST (writes + roll-on-check/GET). The authoring path should now write to the SERVER.

## Approved picks (locked)

1. **Server-authoritative authoring:** the Repeat picker's PRIMARY path is `setItemRecurrenceRemote` (the #22 command; PATCH checklist index-path or PUT kanban stable-id, then the re-fetch/reconcile echo stamps `serverNextDue`). Server-owned rolling for both surfaces; both devices see the rule.
2. **Kanban offline fallback:** no connection ⇒ author to the LOCAL engine (`set_item_recurrence`) exactly as v0.31.x did (device-local rule + local sweep roll; converges via the existing clean-row passthrough on the next pull... disclosed: a locally-authored rule keeps local rolling until the server learns of a rule — no server write of a local rule happens offline; the next pull does NOT convert it. Acceptable: same LWW-convergence disclosure class as v0.26.0).
3. **Simple lists = ONLINE ONLY:** no local-engine fallback for simple lists (the local engine models status-move/reset-in-place on kanban boards; extending it to simple lists is OUT). Offline pick on a simple list ⇒ inline "Connection needed for repeat on list tasks" error, menu entry stays disabled-when-offline semantics per the P9 picker idiom (visual affordance shows the constraint rather than a silent no-op).
4. **Presets only:** Daily / Weekly / Bi-weekly / Monthly / Yearly + None (clear). No custom RRULE field (upstream web has none for authoring either).
5. **Clear = server clear when online:** None calls the remote too (null clear is live-verified on 1.30.0); offline clear = the local null write (existing path).

## Behavior

### Frontend (KanbanBoard.tsx + ChecklistView.tsx)

- The Repeat submenu's preset buttons now call a shared surface `pickRecurrence(localId, preset | null)`:
  - online attempt: `api.setItemRecurrenceRemote(checklistId, localId, presetToRule(preset))` — preset key → RRULE string via the byte-verbatim upstream map (`FREQ=DAILY;INTERVAL=1`, etc. — same table the chip already carries). Rules cross as RRULE strings; dtstart anchors server-side per the #22 command (row target date else now).
  - on connection-layer failure (AppError::Http wrapper, `http error:` string class — a CONNECTION failure, not a status): kanban-family list ⇒ fall back to `api.setItemRecurrence` (local); simple list ⇒ inline error text in the submenu ("Repeat needs a connection on this list"), submenu stays open, NO state change.
  - server 4xx/5xx (RECURRENCE_REFUSED, 400 NESTED_RECURRENCE): inline error text, no fallback (a real server refusal is not an offline condition).
- Sub-item guard: upstream refuses nested recurrence (400 NESTED_RECURRENCE) — the picker is top-level-cards only (it already lives in the card menu; simple-list sub-items' menus do not offer Repeat).
- Chip: unchanged (labels + nextDue; the `serverNextDue` stamp key rides the stored JSON harmlessly — the mapper already parses it as noise).
- Simple-list Repeat entry point: the existing checklist-item menu gains "Repeat" (same preset submenu component extracted — one shared component so both surfaces keep byte-identical preset labels).
- The preset → rrule mapping MUST be a single shared table: `src/lib/recurrenceRules.ts` exports `PRESET_RULES: {key, label, rrule}` used by the picker AND the chip label lookup (dedupe the two hard-coded maps that exist today in KanbanBoard.tsx only).

### Rust

- `set_item_recurrence_remote` gains a simple-list arm: today it refuses non-kanban (`list_type` gate). NEW: simple lists route through `update_item_recurrence` PATCH (the checklist index-path arm) — resolution via resolve.rs identity (the code path the #22 command already carries for checklist-family items) — and the kanban-family gate collapses to "kanban | task | simple all allowed". The command already handles resolution + echo + reconcile for both families; the gate is the only change.
- `set_item_recurrence` (local) keeps its kanban-only gate (offline fallback is kanban-only per pick 3).
- No outbox op for the remote arm (unchanged #22 ruling); payloads never carry recurrence.

### Sync / engine

- Server-authored rules arrive stamped (`serverNextDue`) via the #22 reconcile passthrough — the sweep defers them; server rolls. Nothing new.
- Locally-authored (offline) kanban rules keep rolling device-side AND the server does NOT know the rule: disclosed double-authority class (v0.26.0 per-device disclosure, unchanged).
- Online authoring while the row is DIRTY/pending: the remote command's echo reconcile is clean-row-conditional... the echo write lands on a claimed row only when clean; a dirty row keeps its local value until the pending op replays (then the next pull stamps it). Disclosed: set Repeat immediately after a rename on the same offline queue can show the stale echo — cosmetic, converges on next pull.

## Out-list (this task does NOT)

- Custom RRULE authoring.
- Editing `until` / series ends.
- Checklist CREATE-time recurrence (upstream POST body accepts it — adds later if asked).
- Local-engine extension to simple lists.
- Changing the #22 round-trip reconcile semantics.
- Recurrence chips anywhere new (notes/Brain/agenda stay as-is).

## Gates

- vitest: new tests for the shared rule map + the picker fallback class matrix (online → remote invoke; http-error + kanban → local command; http-error + simple → inline error + no local call; server 4xx → inline error; None → remote null; sub-item menu has no Repeat on simple lists) — RTL seam assertions on the mount.
- cargo: `set_item_recurrence_remote` simple-list arm fence (command dispatch + the gate collapse: simple list with a checklist-family row routes PATCH, not the kanban PUT; refused still offline-gated by the frontend only).
- census Δ0, tsc clean.

## Ship

- Standard ship procedure; minor bump (0.34.0); staged A→B→C; ALL FIVE platforms per the standing v0.33.0 lesson (APK catches the phone up every release now).
