# Reminder Notifications Implementation Plan (CAPTUREPIP #24)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Reminders set on cards/items now fire an actual OS notification at their due time on desktop AND Android (app-closed), then mark `notified=1` locally and push the mark to the server on kanban rows — the same state the web UI's scanner produces.

**Architecture:** One Rust engine (`db/reminders.rs` — scan-due, fire-list, mark-notified in per-row txs, kanban-only push arm). Desktop consumes it through a `fire_reminders` command + a 60s `ReminderSweepTimer` (RecurrenceSweepTimer twin) + `tauri-plugin-notification`. Android consumes it through an AlarmManager exact-alarm receiver chain (single "earliest unserved" alarm, boot persistence, channel `jotty-reminders`) that re-enters the SAME Rust engine. No outbox op for the notify-mark (direct reminder-route push on kanban rows with server ids — #22 echo precedent).

**Tech Stack:** Rust (rusqlite, chrono) + tauri-plugin-notification v2 + JS timer; Kotlin (gen/android, machine-local) BroadcastReceiver + AlarmManager; wiremock/fenced cargo tests + vitest/RTL.

**Spec:** `docs/superpowers/specs/2026-12-06-reminder-notifications-design.md` (binding authority)

## Global Constraints

- Fire predicate: `reminder_datetime IS NOT NULL AND (reminder_notified IS NULL OR reminder_notified=0) AND datetime <= now AND checklist.deleted_at IS NULL` — mark + fire decision in ONE per-row tx; a second sweep must return zero for the same row (idempotence fence).
- Notify-mark is NEVER an outbox op and NEVER dirties the row (`set_reminder_from_server` column-write shape). Push arm = kanban/task family AND server_item_id present ONLY, via client.set_item_reminder(board_id, item_id, Some(same datetime)) — same datetime, not the mark.
- Simple-list/unsynced rows: mark locally, NO push, disclosed.
- TS: NO vitest message args. Rust asserts DO carry messages. Every cargo call carries `--manifest-path src-tauri/Cargo.toml`. Census 18 Δ0. NO cargo fmt.
- gen/android edits are MACHINE-LOCAL (gitignored) — manifest/receivers/Kotlin ride the build this release only; document each edit for regen re-application (Android inset law precedent).
- Notification copy: title "jotty reminder", body `"{item.text}" ({list.title})`. Channel id `jotty-reminders` (Android).
- Commands register in lib.rs invoke_handler (alphabetical-ish placement near sweep_recurrence); ACL grants land in capabilities/default.json in the SAME change (`notification:default`).
- Staged ship A→B→C, all 5 platforms, minor bump 0.35.0 (release is a SEPARATE controller step at the end, not per-task).

## Review Focus

1. **Double-fire race (alarm + sweep)**: the mark must be claim-typed `UPDATE ... SET reminder_notified=1 WHERE ... AND (reminder_notified IS NULL OR reminder_notified=0)` with `changes()==1` gating the fire decision — a boolean pre-check + separate mark is racy. Test pins: `fire_due_reminders` twice in a row → second returns empty.
2. **Push arm must not fire for simple lists**: a simple-list row with a spurious server_item_id is marked but NOT pushed (mirror the T4-recurrence dispatch guard). Test pins it.
3. **The push carries the SAME datetime, not null**: nulling would clear the user's reminder server-side. Test pins the recorded request body.
4. **Reminder set in the past or already past at set-time**: must fire on the NEXT sweep (not never, not immediately-by-construction at set time). Test pins "datetime in past, notified=0 → fires on first sweep".
5. **The Android receiver path re-enters the same engine** — no separate SQLite access or duplicated predicate in Kotlin (drive everything through the Rust engine; Kotlin only wires alarms + notification rendering).

---

### Task 1: Rust reminder fire engine (`db/reminders.rs`) + `fire_reminders` command

**Files:**
- Create: `src-tauri/src/db/reminders.rs`
- Modify: `src-tauri/src/db/mod.rs` (pub mod reminders)
- Modify: `src-tauri/src/commands/mod.rs` (new command `fire_reminders` + invocation of the push arm)
- Modify: `src-tauri/src/lib.rs` (invoke_handler registration near `sweep_recurrence`)
- Test: inside `src-tauri/src/db/reminders.rs` tests mod

**Interfaces:**
- Produces: `pub struct FiredReminder { pub item_local_id: String, pub checklist_id: String, pub text: String, pub list_title: String, pub datetime: String, pub kanban_family: bool, pub server_item_id: Option<String> }`
- Produces: `pub fn fire_due_reminders(conn: &mut Connection, now: DateTime<Utc>) -> AppResult<Vec<FiredReminder>>` — the scan (`SELECT` candidate rows first via the predicate WITHOUT the mark, then per-row claiming UPDATE with `WHERE reminder_notified IS NULL OR reminder_notified=0`, `changes()==1` gates the fire), collects FiredReminders for the WINNERS only.
- Produces: `pub(crate) fn push_notified_marks(conn state db, client: &JottyClient, fired: &[FiredReminder]) -> AppResult<usize>` — for kanban_family && server_item_id rows: client.set_item_reminder(checklist_id, server_item_id, Some(datetime)); non-fatal per-row (log + continue); returns pushed count.
- Produces: `#[tauri::command] pub async fn fire_reminders(state) -> Result<usize, String>` — one db lock, fire_due_reminders, then the push arm, returns FIRED count (not pushed count). Error → String, mirrors sweep_recurrence.
- Consumes: `client.set_item_reminder(board_id, item_id, datetime: Option<&str>)` (client.rs:413 — exists, PUT sub-route).

- [ ] **Step 1: RED — write the failing tests** in `reminders.rs`'s tests mod (mirror sibling db-test patterns: `db()` helper, raw INSERTs):
  1. `fires_due_row_and_marks_notified` — kanban row, reminder in the past, notified NULL → returns 1 FiredReminder carrying text+list_title+datetime; row re-read shows reminder_notified=1.
  2. `second_fire_returns_empty` — call fire_due_reminders twice → second call empty (idempotence fence, Review Focus 1).
  3. `skips_future_and_notified_and_missing` — future-datetime row, notified=1 row, NULL-reminder row, tombstoned row (deleted_at set item? tombstone lives on checklist_items?? — grep: tombstoning lives on CHECKLISTS deleted_at + items table has no tombstone column; the spec's "not tombstoned" = checklist.deleted_at + row absence; test a checklist deleted_at IS NULL filter) → all three skipped, 0 fired.
  4. `simple_list_marked_but_not_pushed` — simple-list row + server_item_id present → FiredReminder returned (kanban_family=false), and push_notified_marks over the result performs ZERO client calls (wiremock no PUT mounted → any call would 404-fail the count; assert pushed==0 AND the wiremock hit counter for PUT == 0).
  5. `push_arm_uses_same_datetime` — kanban row + server_item_id → wiremock PUT /api/kanban/{id}/items/{sid}/reminder records the body; assert body == {"datetime": <the row's datetime>} exactly (Review Focus 3).
  6. `fire_predicates_cover_deleted_checklist` — checklist row deleted_at set → not fired.
  (All tests assert with messages.)
- [ ] **Step 2: RED run** — `DISPLAY=:99 cargo test --lib --manifest-path src-tauri/Cargo.toml` → new tests FAIL (module missing / fn missing).
- [ ] **Step 3: Implement** the module + command + lib.rs registration. The command shape mirrors sweep_recurrence exactly (one db lock, inner fn, map_err). The push arm lives in commands/mod.rs (needs state.client — the db module cannot see it) — signature `async fn push_notified_marks(client, fired: &[FiredReminder]) -> AppResult<usize>`.
- [ ] **Step 4: GREEN + census** — full lib tests + `cargo check --all-targets … | grep -c '^warning'` = 18.
- [ ] **Step 5: Commit** — `feat(reminders): fire engine + fire_reminders command (CAPTUREPIP #24)`

---

### Task 2: Desktop — notification plugin + ReminderSweepTimer

**Files:**
- Modify: `src-tauri/Cargo.toml` (+ `tauri-plugin-notification = "2"`)
- Modify: `src-tauri/src/lib.rs` (`.plugin(tauri_plugin_notification::init())` beside opener)
- Modify: `src-tauri/capabilities/default.json` (+ `"notification:default"`)
- Create: `src/components/ReminderSweepTimer.tsx`
- Test: `src/components/ReminderSweepTimer.test.tsx`

**Interfaces:**
- Consumes: Task 1's `fire_reminders` command (returns fired count).
- Produces: `api.fireReminders()` (client.ts — `invoke<number>('fire_reminders')`, camelCase arg-free) + the OS notification JS calls. The TIMER invokes fire_reminders for the SIDEEFFECT (mark+push); the OS notification posts from the timer too — via the plugin's `sendNotification({ title: 'jotty reminder', body: ... })`. BUT the FiredReminder payload lives Rust-side: v1 keeps it simple — the COMMAND is authoritative for mark+push, and the FRONTEND fetches the freshly-fired rows for display via the SAME command's return? — NO: spec says the frontend posts the OS notification from received data. RESOLUTION (controller ruling, carries into the brief): the command returns `Vec<FiredReminder>` (serialized FiredReminderDto) and the frontend posts one notification per entry; the count is derivable (len). Adjust Task 1's interface: `fire_reminders -> Result<Vec<FiredReminderDto>, String>` (dto in commands/dto.rs or inline serde struct — camelCase). Timer posts notifications for each entry (`isPermissionGranted`/`requestPermission` guard first).

- [ ] **Step 1: RED** — ReminderSweepTimer.test.tsx (mirror RecurrenceSweepTimer.test.tsx exactly; grep it first): mounts → fire_reminders invoked immediately + every 60s (fake timers + act(advanceTimersByTime) per the test-authoring laws — NO waitFor under fake timers); a mocked fire_reminders returning 1 entry → sendNotification called once with title 'jotty reminder' and body carrying the text + list title; permission paths (granted false → requestPermission awaited first, then posts); a rejected invoke is swallowed (catch(), no unhandled rejection).
- [ ] **Step 2: RED run** (vitest the file; expect missing module).
- [ ] **Step 3: Implement** — client.ts glue (FiredReminderDto type in types.ts: {itemLocalId, checklistId, text, listTitle, datetime, kanbanFamily, serverItemId} ALL camelCase optional-safe), ReminderSweepTimer.tsx, mount BOTH timers (or a combined timer? — NO: same render seat in App.tsx, sibling line 362 area), Rust dto + registration change + plugin wiring + ACL grant.
- [ ] **Step 4:** Rust gates re-run (Cargo.toml changed): full lib + census 18. TS: full suite + tsc clean (768+new baseline may drift; gate = zero FAILED + class identity only).
- [ ] **Step 5: Commit** — `feat(reminders): desktop notification sweep timer + plugin (CAPTUREPIP #24)`

---

### Task 3: Android — exact-alarm receiver chain (gen/android, machine-local)

**Files:**
- Modify: `src-tauri/gen/android/app/src/main/AndroidManifest.xml` (permissions + receiver declarations)
- Create: `src-tauri/gen/android/app/src/main/java/page/jotty/desktop/ReminderAlarmReceiver.kt`
- Create: `src-tauri/gen/android/app/src/main/java/page/jotty/desktop/ReminderBootReceiver.kt`
- Create: `src-tauri/gen/android/app/src/main/java/page/jotty/desktop/ReminderScheduler.kt`
- Modify: `src-tauri/gen/android/app/src/main/java/page/jotty/desktop/MainActivity.kt` (schedule on app start + permission ask)
- Modify: `src-tauri/src/lib.rs` (android-only command the scheduling bridge calls? NO — Kotlin reads the DB via the SAME engine: the receiver invokes the tauri runtime the same way MainActivity does — SIMPLEST VIABLE: the alarm fires a notification from data the SCHEDULER embedded in the alarm's intent extras (text, list title, datetime captured at schedule time); the MARK rides the normal app-open sweep (app not running → next app start serves it late, disclosed) — WAIT this violates Review Focus 5? Re-rule: the alarm receiver does NOT touch the DB at all (no engine re-entry from a bare BroadcastReceiver is reliable under a killed process). FINAL SHAPE (controller ruling, carried): ALARM = notification-only from intent extras; MARK+PUSH = the app-open sweep (Task 1 engine) on next app start, which serves any row whose datetime passed while closed. The spec's battery-friendly single-alarm + "marked state rides the next app-open sync" line is HONORED by this: fires while closed ✓ precise ✓; the notified mark lands when the app next runs (already-disclosed late-mark class, extended to include alarm-fired rows). Task 1's Review Focus 5 then means: no KOTLIN-DB code exists at all ✓.)

**Interfaces:**
- ReminderScheduler.scheduleNext(context): reads nothing (no DB in Kotlin) — MainActivity's Rust bridge supplies the next reminder via a new app-side call: `list_next_unserved_reminder` → `#[tauri::command]` returning Option<{datetime, text, listTitle}> (RUST-side read from the SAME db/reminders.rs module — new fn `next_unserved_reminder(conn, now)`). MainActivity onCreate + every fire_reminders call re-schedules. The alarm intent carries text/title/datetime EXTRAS (rendered by the receiver).
- ReminderAlarmReceiver: POST_NOTIFICATIONS-checked →NotificationChannel 'jotty-reminders' (create once)→ NotificationCompat with the extras → notify(id=epochSecs). Then `ReminderScheduler.scheduleNext(context)` — BUT it cannot read the DB... RESOLUTION: the receiver sends a WAKE intent to the app (`MainActivity` intent FLAG_ACTIVITY_NEW_TASK) IF the app is alive? NO — simplest: receiver posts the notification ONLY; the next alarm's SCHEDULING rides the app (open or backgrounded service start). If the app never opens again, later reminders don't fire — DISCLOSED. To mitigate: the receiver calls `MainActivity`-class static `ReminderScheduler.refresh(context)` which posts an explicit intent to `TauriRuntime`… Tauri 2 mobile: the runtime service can be started headless — OUT of scope complexity. FINAL: receiver posts notification + re-arms ONE follow-up from the SAME intent extras pattern (the app embeds the NEXT reminder's data as a SECOND alarm at schedule time — ReminderScheduler schedules BOTH the earliest (alarm A) and the SECOND-earliest (alarm B, backup); when A fires the receiver cancels nothing, B is already armed; when the app next opens it re-schedules the true next pair. Two-alarm lookahead, no DB in Kotlin, disclosed: app-never-reopened = only the pre-armed pair fires).

- [ ] **Step 1: Manifest edits** (grep current — MACHINE-LOCAL, document): `<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />`, `SCHEDULE_EXACT_ALARM`, `RECEIVE_BOOT_COMPLETED`; `<receiver android:name=".ReminderAlarmReceiver" android:exported="false" />` + BootReceiver with `BOOT_COMPLETED` intent-filter (exported="true" required for boot receivers).
- [ ] **Step 2: Kotlin** — three files per the interfaces above (NotificationChannel guard for API<26 unnecessary — minSdk 26 ✓; exact-alarm canExactExactAlarm check → fallback inexact setWindow; POST_NOTIFICATIONS runtime check on A13+ w/ silent skip).
- [ ] **Step 3: Rust command** `list_next_unserved_reminder` (returns the next 2 unserved future reminders JSON for the scheduler) + MainActivity wiring (schedule on onCreate, on every resume).
- [ ] **Step 4: Compile gate** — `npx tauri android build --target aarch64 --apk` (background, process_manage wait) — the ONLY proof the kotlin/manifest edits compile (kotlin is gradle-side, no cargo gate covers it). apksigner verify + aapt badging unchanged version expectations (this is a DEV build — version stays 0.35.0-dev? NO: build AFTER the bump in the release stage; for THIS task a plain `--apk` build proving compilation suffices, artifact discarded).
- [ ] **Step 5: Commit** — N/A for gen/ (gitignored) — the RUST part (`list_next_unserved_reminder` + tests: none-yet future + one-past ordering, NULL datetime excluded, limit 2) commits as `feat(reminders): next-unserved-reminder read for the android scheduler (CAPTUREPIP #24)`; the kotlin/manifest edits are LEDGERED (machine-local, reapply-on-regen list in the skill).

---

### Task 4: Integration wiring + full gates + release readiness

**Files:**
- Modify: `src/App.tsx` (if not already in Task 2), `src/api/client.ts`, `src/api/types.ts` (if Task 2 didn't land them)
- Verify: full gates + both timers mount + the release-bump commit

- [ ] **Step 1: Full gates** — vitest (gate: 0 failed + class identity), tsc, cargo lib (DISPLAY=:99), census 18 Δ0.
- [ ] **Step 2:** Wire leftovers, fix any collision (both timers rendered — confirm no double-command invocations: two components, two commands, fine).
- [ ] **Step 3: Commit** + push. Release = controller's staged ship (bump 0.35.0 → gates → A APK (the compiled kotlin rides it — versionCode 35000 via the bump) → B desktop → C Windows CI + notes), per standing procedure.

## Ship (controller-owned, after Task 4)

1. Bump 0.35.0 (package.json + tauri.conf.json + Cargo.toml) + lockfile updates + commit + push.
2. Gates full pass; verify kotlin compiles by the stage-A APK build ITSELF.
3. Staged A (APK, versionCode 35000) → tag → release → ntfy; B (desktop bundles, upload) → C (windows CI bounded watch → exe sha append).
4. Download-back + re-hash ALL FIVE; needle differential vs 0.34.0 (planned from the diff: NEW index chunk names + `fire_reminders`/`list_next_unserved_reminder` Rust symbols in deb+exe).
5. On-device smoke (deferred release gate): reminder fires from a CLOSED app on Éric's phone + notified-mark lands client-side on next open — user-verified in the field, like the keyboard-fix re-test.
6. Ledger: skill status entry + memory.
