# Reminder notifications — client-side fire + marked-notified (CAPTUREPIP #24)

Date: 2026-12-06. Design approved via clarify 2026-12-06 (5 picks, all locked by the user):
1. **Due-time OS notification** (not badge-only, no daily summary).
2. **Desktop + Android** both covered.
3. **Android fires even when the app is fully closed** — exact alarms (user's explicit pick over inexact WorkManager windows).
4. **Kanban + simple lists** both covered (client-side data; NOT upstream parity).
5. (follow-up collision) **AlarmManager exact alarms** — precise-to-the-minute accepted with its permission cost.

## Problem

The client stores reminders (`checklist_items.reminder_datetime/reminder_notified`), round-trips them
(kanban enrichment +, since 1.30.0, GET /api/checklists/{id} top-level `reminder`), and renders the 🔔
badge (grey `notified`). But NOTHING ever fires: the upstream scanner delivers reminders only to the
web UI (in-app store + websocket); the client has no notification plugin, no reminder fire engine, and
no scheduling. A set reminder never buzzes anywhere outside an open web browser.

## Approved behavior (locked)

- When a reminder's due time arrives, the CLIENT fires an OS notification ("OS" = Tauri notification
  permission on desktop, Android system notification w/ channel) and then marks the local row
  `reminder_notified=1` — the SAME state change the upstream scanner performs server-side — so the 🔔
  badge greys and the notified state REACHES THE SERVER (visible on other devices' web UIs).
- Both surfaces: kanban-family AND simple lists. The reminder DATA is already on both; only the
  kanban reminder WRITE is kanban-gated upstream (unchanged) — this feature only READS + marks
  notified, never writes a reminder to a simple list.
- **Desktop firing:** same cadence as the upstream scanner and our recurrence sweep — a sweep timer
  (RecurrenceSweepTimer pattern: immediate + 60s interval, cleared on unmount) invoking a new Rust
  engine that scans due rows (datetime <= now, notified=0, not tombstoned, checklist not deleted),
  fires the OS notification per row (Tauri notification plugin on Linux/Windows/macOS), marks
  notified=1 locally, and enqueues a NOTIFIED-mark push. App-open-only (desktop apps are effectively
  always running in the tray-less default; no background daemon work this task).
- **Android firing when closed:** every reminder write/set schedules an AlarmManager EXACT alarm
  (`setExactAndAllowWhileIdle`) at the reminder's datetime + a `SCHEDULE_EXACT_ALARM` /
  `USE_EXACT_ALARM` manifest permission; a boot receiver re-schedules unserved reminders
  (`notified=0`, datetime in the future) after device restart; firing posts an Android system
  notification (channel `jotty-reminders`) from the receiver, marks notified=1 IN THE LOCAL SQLITE
  (receiver runs the same Rust engine through a tauri mobile entry point), and the marked state rides
  the next app-open sync. When the app IS open, the sweep timer ALSO runs (belt and braces — an alarm
  that the OS dropped still gets served within 60s; a re-fire attempt on an already-notified row is
  naturally idempotent).
- **Notify-mark sync path:** marking `notified=1` locally must reach the server. Rule mirrors #22's
  echo approach: the mark is NOT an outbox op — the sweep/alarm path performs the local mark and then
  pushes the notified state DIRECTLY via the existing per-item reminder write route
  (`PUT /api/kanban/{id}/items/{itemId}/reminder` with the SAME datetime, no outbox op) ONLY on
  kanban-family rows carrying a server_item_id; simple-list rows (no server-side reminder route) and
  unsynced rows mark locally only (disclosed: the notified flag on those converges only via a later
  reminder write, or never — the web UI shows them pending until manually re-set). The mark NEVER
  dirties the row (set_reminder_from_server shape).
- Notification CONTENT: title = "jotty reminder", body = `"{item.text}" ({list.title})`. Click
  opens/focuses the app (desktop plugin default behavior; Android default contentIntent to the main
  activity — no deep-link routing this task).
- Idempotence: the fire predicate is `datetime <= now AND (notified IS NULL OR notified=0)` inside one
  per-row tx that sets notified=1 — a row can never double-fire across a sweep/alarm race
  (alarm + sweep both check-then-mark under the SAME db mutex the command layer uses).

## Architecture

### Rust (engine — shared by desktop sweep AND Android receiver)
- New module `src-tauri/src/db/reminders.rs`: `fire_due_reminders(conn, now) -> AppResult<Vec< FiredReminder >>`
  scans + marks + returns the fired rows (text, list title, datetime, checklist family,
  server_item_id, id). Single SQL pass (JOIN checklists, deleted_at IS NULL, reminder_datetime NOT
  NULL, notified 0/NULL, datetime <= now-at-fire-time) inside per-row txs.
- New command `fire_reminders` (desktop): runs the scan-fire, then for each kanban-family +
  server_item_id row pushes the notified-mark via the reminder route, returns the fired count.
  Mirrors sweep_recurrence's command shape (non-fatal error to the caller).
- Rust-side test fences: scan predicate (due/not-due/notified/tombstoned/deleted-checklist), the
  single-tx mark (double-call = second returns nothing), the kanban-only push arm (simple rows marked
  but NOT pushed), null-datetime rows skipped.

### Desktop (frontend)
- `tauri-plugin-notification` (v2) wired into lib.rs + capabilities/default.json grant
  (isPermissionGranted/requestPermission at first fire).
- `ReminderSweepTimer.tsx` — sibling of RecurrenceSweepTimer: immediate + 60s, invokes
  `fire_reminders`, and for each FiredReminder posts the OS notification via the plugin's JS API
  (the RECEIVED list is the fire source of truth; the Rust side only marks/pushes — so the plugin is
  invoked EXACTLY once per row per fire, front-end-owned). Mount already exists near
  RecurrenceSweepTimer (same render seat in App).

### Android
- Manifest additions (gen/android is MACHINE-LOCAL — reapplies after regen): `POST_NOTIFICATIONS`,
  `SCHEDULE_EXACT_ALARM` (with the A13+ user-grant flow via `ACTION_REQUEST_SCHEDULE_EXACT_ALARM`
  from settings when not granted), `RECEIVE_BOOT_COMPLETED`, `USE_EXACT_ALARM` (Play-policy
  alternative NOT used — sideload distribution, so SCHEDULE_EXACT_ALARM with runtime grant).
- Kotlin (gen/android, MainActivity-adjacent): `ReminderAlarmReceiver` (BroadcastReceiver) — reads the
  reminder list at fire time via the SAME Rust engine (invoke a mobile-entry command through the
  tauri mobile runtime), builds the system notification (channel `jotty-reminders`, default importance,
  permission-checked at post time), reschedules the NEXT upcoming reminder (chained alarm pattern:
  fire → mark → schedule next). `ReminderBootReceiver` — on BOOT_COMPLETED re-runs the scheduling
  sweep for all unserved future rows.
- Alarm scheduling lives in APP-SIDE Kotlin called from a Rust command bridge: every
  `set_item_reminder` / reminder-sync landing a future datetime schedules/cancels the single
  "next reminder" alarm (one alarm, earliest unserved — simpler + battery-friendly vs per-row alarms);
  the boot receiver rebuilds it from the DB.
- On-device smoke (real alarm fire from a fully-closed app + boot persistence) is a RELEASE GATE for
  the android arm (deferred gate, same precedent as P10 keystore).

### Simple-list reminder WRITE (out-list)
- Simple lists STILL cannot AUTHOR reminders from the client (upstream kanban write gate stays).
  This feature fires + marks whatever reminders exist (authored on the web) on BOTH surfaces.
  Authoring UI for simple-list reminders = a future ask, not this task.

## Out-list
- No daily-digest notification; no notification settings page (channel is OS-managed); no per-reminder
  sound customization; no deep-link routing on click; no email/push-via-server (companion later); no
  simple-list reminder authoring; no change to the recurrence sweep; no upstream server changes
  (pure client feature — stock API + stock server 1.30).

## Disclosed limitations
- Desktop reminders fire only while the desktop app process is running (it is the normal case; a
  not-running desktop app misses the fire until next launch — the sweep serves it LATE with the
  original datetime shown).
- Simple-list / unsynced-row notified-marks do not reach the server directly (no REST route);
  converges only when the row's reminder is next written.
- Android exact alarms need ONE settings grant on Android 14+ (the settings page opens automatically
  the first time a reminder is set); devices without the grant fall back to a 15-min-window
  inexact alarm (graceful degrade, disclosed in UI text).
- Alarm battery/budget behavior is OS-managed; OEM battery optimizers (Xiaomi etc.) can delay alarms —
  standard Android caveat.

## Gates
- Rust: full lib tests + census Δ0 (new module adds tests, NO new warnings).
- TS: ReminderSweepTimer tests (mount/interval/invocation/error-swallow) mirroring
  RecurrenceSweepTimer.test.tsx + tsc clean.
- Android arm: manifest/gates + .so symbol law unchanged; on-device smoke = deferred release gate.

## Ship
- Standard procedure; minor bump (0.35.0); staged A→B→C with ALL FIVE platforms; Android on-device
  reminder smoke rides the release verification; ntfy per stage.
