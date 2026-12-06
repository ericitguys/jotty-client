# Recurrence Authoring UI Implementation Plan (CAPTUREPIP #23)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Repeat picker authors recurrence SERVER-side (both devices see it, server rolls), with the local engine as kanban-only offline fallback and simple lists online-only.

**Architecture:** One shared rule map (`src/util/recurrenceRules.ts`) feeds picker + chip. KanbanBoard's existing Repeat submenu switches its write target to `setItemRecurrenceRemote` with an offline fallback class-matrix; simple-list rows gain a Repeat entry in a new inline row menu. Rust: `set_item_recurrence_remote`'s kanban-only gate widens to accept simple lists (PATCH path it already carries); `set_item_recurrence` (local) stays kanban-only.

**Tech Stack:** React + TS + vitest/RTL (mount-level, invoke seam); Rust commands + wiremock-free unit tests in `commands/mod.rs`'s tests mod.

**Spec:** `docs/superpowers/specs/2026-12-06-recurrence-authoring-ui-design.md`

## Global Constraints

- Preset keys: `daily|weekly|biweekly|monthly|yearly` + `None` (clear). RRULE map BYTE-VERBATIM upstream: `'FREQ=DAILY;INTERVAL=1'`, `'FREQ=WEEKLY;INTERVAL=1'`, `'FREQ=WEEKLY;INTERVAL=2'`, `'FREQ=MONTHLY;INTERVAL=1'`, `'FREQ=YEARLY;INTERVAL=1'`.
- NO vitest message args (`expect(x, 'msg')` = TS2554) — the why goes in a comment.
- Remote command args stay EXACT: `{ checklistId, itemLocalId, rule }`; local `{ checklistId, itemLocalId, preset }`.
- Error classing on the picker: `String(e).startsWith('http error')` = CONNECTION layer (offline class); `api error 4xx` (e.g. `RECURRENCE_REFUSED`, `NESTED_RECURRENCE`) = server refusal, NO fallback.
- Simple-list Repeat NEVER calls the local command (`set_item_recurrence`) — kanban fallback only.
- Sub-items (children) get NO Repeat entry (upstream NESTED_RECURRENCE 400).
- Census 18 Δ0; tsc clean; every cargo call carries `--manifest-path src-tauri/Cargo.toml`; NO `cargo fmt`; TS tests are function-local imports when the file already carries them.
- ONE final message per decision (Discord law); ntfy only when user action needed.

## Review Focus

1. **Server-refused-but-slightly-offline string collision:** `http error` (conection layer) vs `api error 4xx` — a reqwest timeout during a REACHABLE server's refusal is unclassifiable; the picker treats ONLY literal `http error` as offline. Test pins: rejection `new Error('http error: ...')` → fallback arm; `new Error('api error 400: RECURRENCE_REFUSED')` → inline error, no local invoke.
2. **Simple-list offline attempt leaves NO local residue:** the row's recurrence column must stay null after the refused offline attempt on a simple list (no silent local write). Pinned via invoke-call absence (`set_item_recurrence` never called) — Rust-side the command gate is the only server-side wall.
3. **Dirty-row echo staleness (disclosed):** set Repeat while the row is dirty → the echo reconcile keeps the local column until the pending op replays. NOT fixed — disclosed in the spec. No test; do not "fix" here.
4. **Local-engine clear (offline kanban) wipes only the row's column:** `pickRecurrence(id, null)` offline → `set_item_recurrence` with `preset=null` — the existing inner already wipes raw. No new Rust. Pinned by the fallback tests.
5. **Both menu surfaces share ONE component:** the preset submenu must be a single extracted component used by BOTH KanbanBoard and ChecklistView — label sets and classes byte-identical in both surfaces' tests.

---

### Task 1: Shared rule map + RepeatPresetMenu component

**Files:**
- Create: `src/util/recurrenceRules.ts`
- Create: `src/components/RepeatPresetMenu.tsx`
- Test: `src/util/recurrenceRules.test.ts`
- Test: `src/components/RepeatPresetMenu.test.tsx`

**Interfaces:**
- Produces: `PRESETS: { key: string; label: string; rrule: string }[]` (5 entries, upstream byte-verbatim rrules + Labels `Daily|Weekly|Bi-weekly|Monthly|Yearly`), `labelForR(rule: string): string | undefined` (undefined = unrecognized rrule → callers render 'Repeat'), `presetRule(key: string): string | undefined` (undefined = unknown preset key).
- Produces: `<RepeatPresetMenu onPick(key: string | 'none'): void; onBack(): void />` — renders 6 buttons (`None|Daily|Weekly|Bi-weekly|Monthly|Yearly`) then `Back`. Buttons carry exact `aria-label` = their label text; the wrapper gets `className="repeat-preset-menu"`.

- [ ] **Step 1: Write the failing rule-map test** — asserts: 5 keys present, label set exact, and `labelForR('FREQ=WEEKLY;INTERVAL=2')` = `'Bi-weekly'`, `labelForR('FREQ=HOURLY;INTERVAL=1')` = `undefined`; `presetRule('biweekly')` = `'FREQ=WEEKLY;INTERVAL=2'`, `presetRule('daily')` = `'FREQ=DAILY;INTERVAL=1'`, `presetRule('none')` = `undefined`.

- [ ] **Step 2: Write the failing menu test** — mounts with spies: clicking `None` → `onPick('none')` once; clicking `Bi-weekly` → `onPick('biweekly')`; clicking `Back` → `onBack` once + `onPick` unchanged (2 calls only so far). Renders all 6 labels + `Back`.

- [ ] **Step 3: Run both, verify RED** — `npx vitest run src/util/recurrenceRules.test.ts src/components/RepeatPresetMenu.test.tsx` → module-not-found FAILs.

- [ ] **Step 4: Implement** `src/util/recurrenceRules.ts` (the PRESETS array + lookups; the rrule table is THE map, replacing KanbanBoard's `RECURRENCE_LABELS` consumer in Task 2) and `RepeatPresetMenu.tsx` (buttons map over PRESETS, None first then Back, exactly the kanban-recurrence-edit button order).

- [ ] **Step 5: GREEN + commit** — `feat(recurrence): shared preset rule map + RepeatPresetMenu`

---

### Task 2: Kanban Repeat submenu → remote-first with offline-class fallback

**Files:**
- Modify: `src/components/KanbanBoard.tsx` (the `pickRecurrence` fn ~:187-195 + the Repeat submenu block ~:482-493; `RECURRENCE_LABELS` + `recurrenceMeta` ~:38-54 drop the local map, consume `labelForR`)
- Test: `src/components/KanbanBoard.test.tsx` (new describe; the existing recurrence tests keep passing — the base mock in beforeEach GAINS `set_item_recurrence_remote: Promise.resolve({})`)

**Interfaces:**
- Consumes: Task 1's `PRESETS`/`labelForR`/`RepeatPresetMenu`.
- Produces: `pickRecurrence(localId: string, presetKey: string | null | 'none')` behavior contract below; the SAME handler name is reused by Task 3's simple-list surface.

- [ ] **Step 1: Write the failing tests** (new describe `Repeat → server-authoritative`):
  1. ONLINE set: base mock (remote resolves) → open card menu → `Repeat` → click `Weekly` → `set_item_recurrence_remote` called with `{ checklistId: 'b1', itemLocalId: 'i1', rule: 'FREQ=WEEKLY;INTERVAL=1' }` AND `set_item_recurrence` NOT called; menu closed.
  2. OFFLINE kanban fallback: override `set_item_recurrence_remote` → reject `new Error('http error: offline')` → click `Daily` → `set_item_recurrence` called with `{ checklistId: 'b1', itemLocalId: 'i1', preset: 'daily' }`; NO error text in the submenu (fallback is silent).
  3. SERVER refusal: override remote → reject `new Error('api error 400: RECURRENCE_REFUSED')` → click `Monthly` → the submenu shows the error text inline (`screen.getByText(/api error 400/)`) AND neither the local command nor another remote call fires.
  4. None = remote clear: click `None` → remote called with `rule: null`.
  5. SIMPLE-list-like surface safety: this test is Task 3's home — SKIP here.

- [ ] **Step 2: RED run** — `npx vitest run src/components/KanbanBoard.test.tsx` → new tests FAIL (remote not called; local called with preset instead of rule).

- [ ] **Step 3: Implement** in KanbanBoard.tsx: `pickRecurrence` becomes the class matrix — try `api.setItemRecurrenceRemote(checklistId, localId, presetKey === 'none' ? null : presetRule(presetKey))`; catch `http error` + kanban-family (always true here) → `api.setItemRecurrence(checklistId, localId, presetKey === 'none' ? null : presetKey)`; catch ANY other error → keep `repeating` open + `repeatError` state (new useState<string|null>) rendered as `<p className="kanban-reminder-hint repeat-error">`; on remote/local success → close + `reload()`. The submenu JSX swaps to `<RepeatPresetMenu onPick={...} onBack={...} />`. `recurrenceMeta` swaps its label lookup to `labelForR(rec.rrule) ?? 'Repeat'`. Drop the now-unused local RECURRENCE_LABELS map (census law: dead code removed, never `#[allow]`-style tolerated — TS: delete the const).

- [ ] **Step 4: GREEN** — full file run; FIX collisions with the existing recurrence tests only by extending base mocks (never deleting assertions).

- [ ] **Step 5: Commit** — `feat(recurrence): kanban Repeat writes server-first, offline falls back to the local engine`

---

### Task 3: Simple-list Repeat (inline row menu, online-only)

**Files:**
- Modify: `src/components/ChecklistView.tsx` (`renderRow`'s row-line gets a Repeat button; new state + handler ~:115-172 region)
- Test: `src/components/ChecklistView.test.tsx` — new describe; follow the file's existing mock pattern (grep its invoke impl first; extend, never replace assertions).

**Interfaces:**
- Consumes: Task 1 `RepeatPresetMenu`, Task 2's `pickRecurrence` CONTRACT (same class matrix — re-implement here as a local fn, NOT shared: the two surfaces differ in fallback eligibility).
- Produces: simple-list rows carry a `Repeat` button (`aria-label` `Set repeat`) → expands the preset menu inline; onPick → the same remote-first matrix with NO local fallback (simple lists): `http error` → inline error text `Repeat needs a connection on this list`, keep open; `api error` → show the error text; success → close + `reload() + refreshCatalog()`; sub-item rows and `renderRow`'s children map get NO Repeat button.

- [ ] **Step 1: Write failing tests** (new describe):
  1. Repeat button renders on a top-level row of a SIMPLE list (`listType: 'simple'` fixture; the file's existing fixture shape) and NOT on child rows.
  2. ONLINE: click Repeat → click `None` → `set_item_recurrence_remote` with `rule: null`; `set_item_recurrence` NOT called.
  3. OFFLINE attempt: remote rejects `http error: offline` → error text `Repeat needs a connection on this list` shown; NO `set_item_recurrence` call; menu stays open.
  4. SERVER refusal: `api error 400: NESTED_RECURRENCE`-class rejection → error text, menu stays open, no other calls.

- [ ] **Step 2: RED run** — the new describe FAILs (no button).

- [ ] **Step 3: Implement** ChecklistView.tsx: new `repeatFor` state + `pickSimpleRecurrence(item)` handler (the matrix minus the fallback arm); the row-line renders a Repeat `<button aria-label="Set repeat" title="Repeat">` for TOP-LEVEL rows only (`item.parentLocalId === null`), expanding `<RepeatPresetMenu>` inline; chip: reuse `labelForR` against `item.recurrence` for a small inline label (same `.repeat-chip` class kanban uses).

- [ ] **Step 4: GREEN** — full ChecklistView.test.tsx run.

- [ ] **Step 5: Commit** — `feat(recurrence): simple-list Repeat picker (online-only, server-authoritative)`

---

### Task 4: Rust — widen set_item_recurrence_remote's list gate

**Files:**
- Modify: `src-tauri/src/commands/mod.rs:1499-1502` (the `list_type` gate)
- Modify: `src-tauri/src/commands/mod.rs` tests mod (~:2647+) — new tests.

**Interfaces:**
- Consumes: existing `update_item_recurrence` PATCH client fn + resolve.rs identity resolution (both already in the command).
- Produces: `set_item_recurrence_remote` accepts `list_type ∈ {kanban, task, simple}`; kanban+task route `set_kanban_item_recurrence` when `server_item_id` present else `update_item_recurrence` (unchanged); simple routes `update_item_recurrence` (PATCH) ALWAYS (simple items never carry stable ids by the #22 design — keep the `server_item_id.is_some()` arm's kanban-gate: a simple row with a spurious id still PATCHes).

- [ ] **Step 1: Failing test** — seed a checklist row `list_type='simple'` + an item row (the mod's existing `_seed` helper if present, else a raw `INSERT` mirroring sibling tests); mock client via the command's existing test seam (grep `mod tests` for the client-stub pattern used by sibling remote-command tests — `AppState::new(conn, …)` + a wiremock-or-stub client). Assert: after the call, `update_item_recurrence`'s route was PATCH (`/api/checklists/{id}/items/{path}`) and the item row carries the echoed recurrence + stamp (the reconcile passthrough already does this — pin the DB row JSON contains `serverNextDue`).
  Name: `set_item_recurrence_remote_simple_list_routes_patch`.

- [ ] **Step 2: RED** — `cargo test --lib set_item_recurrence_remote_simple --manifest-path src-tauri/Cargo.toml` → FAILS on "recurrence only works on kanban boards".

- [ ] **Step 3: Implement** — replace the gate block with `if !matches!(list_type.as_str(), "kanban" | "task" | "simple")`... and give the `server_item_id` dispatch arm a kanban-family guard: `let kanban_family = list_type == "kanban" || list_type == "task";` → branch on `server_item_id.is_some() && kanban_family`. Simple list + spurious server_item_id → PATCH (the update arm). Local `set_item_recurrence`'s inner gate UNTOUCHED (kanban-only stays).

- [ ] **Step 4: GREEN + census** — `cargo test --lib --manifest-path src-tauri/Cargo.toml` (DISPLAY=:99) + `cargo check --all-targets --manifest-path src-tauri/Cargo.toml 2>&1 | grep -c '^warning'` = 18.

- [ ] **Step 5: Commit** — `feat(sync): set_item_recurrence_remote accepts simple lists (PATCH arm)`

---

### Task 5: Full gates + release (bump 0.34.0, staged A→B→C)

**Files:** package.json + src-tauri/tauri.conf.json + src-tauri/Cargo.toml (bump); commit; tag; assets.

- [ ] **Step 1: Full gates** — `npx vitest run` (753+new, 0 fail; rejection count may be +2 — SAME ChecklistView class origin only) + `npx tsc -p tsconfig.json --noEmit` + `DISPLAY=:99 cargo test --lib --manifest-path src-tauri/Cargo.toml` + census 18 Δ0. Route every gate to a file; grep the tail.
- [ ] **Step 2: Bump 0.34.0** (package.json + tauri.conf.json + Cargo.toml version) + `npm install --package-lock-only` + `cargo update -p jotty-client --manifest-path src-tauri/Cargo.toml` + commit `chore: bump version to 0.34.0` + push.
- [ ] **Step 3: Stage A** — `source /tmp/android-env.sh` (RECREATE it if missing: JAVA_HOME=/home/zeus/java/jdk-17.0.20.1+1, ANDROID_HOME=/home/zeus/android-sdk, NDK_HOME=…/ndk/27.0.12077973 + NDK toolchain bin on PATH) → `npx tauri android build --target aarch64 --apk` → apksigner verify + aapt badging (versionCode 34000, versionName 0.34.0, label 'Jotty Mobile') + sha256 → tag `v0.34.0` + push tag → `gh release create` with ONLY the APK (`jotty-desktop-0.34.0-android-arm64.apk`) + notes.
- [ ] **Stage B** — `npx tauri build` → deb/rpm/AppImage → sha256 → `gh release upload`.
- [ ] **Stage C** — watch windows-release CI (bounded background poll), verify the exe asset, compute + append its sha256 to the notes via `gh release edit --notes-file`.
- [ ] **Final verify** — `gh release download` all 5 + re-hash byte-identical + needle `set_item_recurrence_remote` STILL greps (differential vs nothing new — it was already there in 0.33.0; the RELEASE NEEDLE for this tag is a Task-1 symbol: `RepeatPresetMenu` chunk name or `repeat-preset-menu` class in the dist JS inside the deb/exe binaries; differential vs 0.33.0 absent). ALL assets state=uploaded.
- [ ] **Ledger + ntfy** — skill status entry + memory; ntfy per stage.
