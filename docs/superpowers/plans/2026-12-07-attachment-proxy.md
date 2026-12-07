# Attachment Proxy (#21) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Notes embedding `/api/attachment/...` images display the real bytes inline in both editor surfaces, with disk-cached offline viewing, without ever touching the stored markdown.

**Architecture:** A Tauri custom protocol `jottyatt` (Rust `src-tauri/src/jotty/assets.rs`) proxies decorated img srcs to `<base>/api/attachment/` (x-api-key), caching per immutable `(uuid,name)` under the app cache dir with stale-while-error. Both editor surfaces decorate DISPLAY-src only via `convertFileSrc(src, 'jottyatt')`; the doc model + save path stay byte-pure (node views are display-only).

**Tech Stack:** tauri 2.12 custom URI scheme, reqwest (existing), rusqlite-untouched, TipTap ReactNodeView (`@tiptap/react`, precedent `src/editor/extensions/diagramsNodeViews.tsx`), wiremock + vitest/jsdom, WebKitGTK headless UX harness.

**Spec:** `docs/superpowers/specs/2026-10-25-client-attachment-proxy-design.md` (v1.0, approved 2026-10-25)

## Global Constraints

- Byte-purity: rendering NEVER modifies stored markdown — save round-trip byte-exact (0.31.3 law); zero new turndown rules.
- Pure stock-API client — no server fork, no cookie emulation; proxy maps ONLY `/api/attachment/` (legacy `/api/image|file|video/` stays undecorated).
- Cache is forever per `(uuid,name)` (server names immutable); 25 MB single-file cap; startup prune to <250 MB total, oldest-mtime first.
- Every protocol-handler failure ⇒ 404-style response + placeholder chip; never a panic, never a content re-save.
- Out of scope (spec-locked): upload/insert/delete, video/file inline playback, avatars, legacy-route proxying, thumbnail strip, custom RRULE.
- Version carry: this feature + the 2026-12-07 audit fixes (cc0dca5) ship as ONE minor → **0.36.0**; staged A→B→C at the explicit release ask; Android phone gate for the custom protocol rides the release (device verify before APK stage).

## Review Focus

1. **jottyatt:// leaking into stored md** — a save must persist the ORIGINAL relative src. Expect: `editor.getJSON().src` + saved note byte-compare unchanged. → pinned by T4 model-purity test + T6 byte-fence.
2. **Hostile path components** (`..`, backslash, overlong names, percent-encoded dots) must never produce a traversal path. Expect: parse rejects before ANY fs touch. → pinned by T1 table tests.
3. **Not-connected state** (client = None after startup/offline reset) — expect 404-style + chip, no panic. → pinned by T2 test.
4. **Resize handles swallowed by the node view** — existing size/resize flow must keep working. Expect: `useImageResize` tests unchanged + node view renders sizing attrs through style. → pinned by T4 resize-compat test.
5. **Windows/Android protocol URL forms** (`jottyatt://…` vs `http://jottyatt.localhost/…`) — construction is ALWAYS `convertFileSrc`; handler accepts both host forms. → pinned by T1/T2 dual-form tests; phone gate at release.

---

### Task 0: dev fixture 1.28.0 → 1.29.1 (harness, no product code)

**Files:**
- Modify: `dev/docker-compose.yml` (image tag), `dev/data/` (container-side)
- Test: full existing suites (pre-existing-green proof)

**Interfaces:**
- Produces: fixture serving `/api/attachment/<uuid>/<name>` (200 + bytes; 404 masked), admin user + API key from the existing users.json recipe.
- Produces: `dev/README-attachment-fixture.md` — where to drop a test attachment file + the exact note text (P3 uses it).

- [ ] **Step 1:** Resolve the real bind with `docker inspect jotty-desktop-test-128 --format '{{json .Mounts}}'` (bind-drift law) BEFORE touching fixture files.
- [ ] **Step 2:** Edit the compose image to `ghcr.io/fccview/jotty:1.29.1`, recreate the container, verify `/api/checklists` still serves the seeded user + key (the 1.30 write of `originalCategory` etc. is NOT exercised by these suites — the serde(default) tolerance stays).
- [ ] **Step 3:** Seed one attachment: write a small png into `data/attachments/<uuid>/name.png` + a note md embedding `/api/attachment/<uuid>/name.png`. Record exact paths in `dev/README-attachment-fixture.md`.
- [ ] **Step 4:** Run FULL gates and save to `gates/p0.log`: `npx vitest run`, `cargo test --manifest-path src-tauri/Cargo.toml --lib` (DISPLAY=:99), tsc. Expected: same counts as the 2026-12-07 run (776/776, 440/0/1i, census 18 Δ0) — pre-existing-green proof against 1.29.1.
- [ ] **Step 5:** Commit harness change: `git add dev/ && git commit -m "chore(dev): fixture to jotty 1.29.1 for attachment serving (CAPTUREPIP #21)"`.

### Task 1: Rust pure core — parse, name gate, mime, cache paths

**Files:**
- Create: `src-tauri/src/jotty/assets.rs` (+ `mod assets;` in `src-tauri/src/jotty/mod.rs`)
- Test: `#[cfg(test)] mod tests` inside assets.rs (table-driven)

**Interfaces:**
- Produces: `pub(crate) fn parse_jottyatt_request(uri: &str) -> Option<AttachmentRef>` — accepts BOTH `jottyatt://att/<uuid>/<pct-name>` and `http://jottyatt.localhost/att/<uuid>/<pct-name>`; strips a cache-buster query; percent-decodes the name; returns None on: wrong path prefix/depth, bad uuid segment, `is_clean_name` failure. `pub struct AttachmentRef { pub item_uuid: String, pub name: String }`.
- Produces: `pub(crate) fn is_clean_name(name: &str) -> bool` — no leading dot, no `\\ / \0`, ≤180 bytes (upstream store.ts mirror).
- Produces: `pub(crate) fn mime_of(name: &str) -> &'static str` — image exts first (png, jpg/jpeg, gif, webp, avif), video (mp4, webm, mov), pdf, txt, else `application/octet-stream`.
- Produces: `pub(crate) fn cache_path(base: &std::path::Path, r: &AttachmentRef) -> Option<std::path::PathBuf>` — `base/attachments/<uuid>/<name>`; the `..`-checked, traversal-proof constructor.
- Consumes: nothing (pure).

- [ ] **Step 1:** Write the table tests FIRST: 30+ parse cases (happy path both host forms, pct-encoded name+space+unicode, `?r=123` buster, deep-path attack `att/x/../../etc`, leading-dot file, backslash, `..`-segment in name, 200-byte name, empty segments, wrong scheme/depth) + mime exact-map fixtures + is_clean_name fixtures + cache_path traversal rejections. Run: `cargo test --manifest-path src-tauri/Cargo.toml --lib jotty::assets` → FAIL (module missing = compile RED).

- [ ] **Step 2:** Implement the four fns + struct. Percent-decoding: the `percent-encoding` crate is NOT a dep today — add `percent-encoding = "2"` to `src-tauri/Cargo.toml` [dependencies] (plain table, ABOVE any `[target.'cfg(...)'dependencies]` — the swallows rule).
- [ ] **Step 3:** Run: `cargo test --manifest-path src-tauri/Cargo.toml --lib jotty::assets` → PASS; census check `cargo check --all-targets --manifest-path src-tauri/Cargo.toml 2>&1 | grep -c '^warning'` = 18 Δ0.
- [ ] **Step 4:** Commit: `git add -u && git commit -m "feat(assets): jottyatt request parser + name gate + mime map (CAPTUREPIP #21 P1)"`.

### Task 2: protocol handler + client accessor + cache/fetch

**Files:**
- Modify: `src-tauri/src/jotty/client.rs` (accessor), `src-tauri/src/lib.rs:52` Builder chain (registration), `src-tauri/src/state.rs` (nothing — read-only via existing `client` field)
- Test: wiremock tests in `assets.rs` tests mod

**Interfaces:**
- Consumes: T1 `AttachmentRef`/`cache_path`/`mime_of`.
- Consumes: `AppState { client: tokio::sync::RwLock<Option<JottyClient>>, .. }` (state.rs:13).
- Produces: `pub(crate) async fn attachment_request_parts(&self) -> (String, String)` on `JottyClient` (base_url, api_key clone — spec-locked accessor decision).
- Produces: `pub(crate) fn register_jottyatt_protocol(b: tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry>` in assets.rs — handler body: parse (T1) → 404-style on None; read `ctx.app_handle().state::<AppState>()`; `client.read().await`… sync handler wraps the async work with `tauri::async_runtime::block_on`; cache HIT (`cache_path` exists) → read bytes + `Content-Type: mime_of` + 200; MISS → GET `{base}/api/attachment/{uuid}/{name}` header `x-api-key: <key>`, 30s timeout, stream to `<slot>.part`, 30MiB read guard; 2xx → atomic rename + serve + 200; non-2xx or transport error → delete `.part`, serve stale bytes if a slot exists (stale-while-error) else empty 404.
- Produces: `pub(crate) async fn prune_cache(base: &Path, cap: u64)` — sizes the attachments dir; over 250 MB drops oldest-mtime until under; called once in `lib.rs` setup after AppState is managed (spawned on `tauri::async_runtime`, failures logged not fatal). Cache dir = `app.path().app_cache_dir().join("attachments")` created at setup.

- [ ] **Step 1:** Write failing wiremock tests (T1 table style): (a) miss→fetch→serve: assert `x-api-key` header ON THE WIRE + bytes + cache file exists after; (b) hit: mount server with a hit counter asserted 0, bytes from disk; (c) stale-while-error; (d) 401/403/404/500 ⇒ empty 404-style, no cache write, no `.part` left; (e) not-connected ⇒ 404-style; (f) oversized body (>25 MB) refused. Run `--lib jotty::assets` → compile RED (fns missing).
- [ ] **Step 2:** Implement accessor + handler + registration + prune. Registration: swap `tauri::Builder::default()` at lib.rs:52 to `assets::register_jottyatt_protocol(tauri::Builder::default())` (the android/mobile arm in lib.rs's later re-build path gets the same swap IF the builder chain branches — grep for the second Builder call and cover it).
- [ ] **Step 3:** Run `cargo test --manifest-path src-tauri/Cargo.toml --lib jotty::assets` → PASS; census = 18 Δ0.
- [ ] **Step 4:** Commit: `git add -u && git commit -m "feat(assets): jottyatt protocol handler — cache-hit/miss fetch, stale-while-error, prune (CAPTUREPIP #21 P1)"`.

### Task 3: frontend decoration fns

**Files:**
- Create: `src/editor/attachmentProxy.ts`
- Test: `src/editor/attachmentProxy.test.ts`

**Interfaces:**
- Produces: `isProxyableAttachmentSrc(src: string): boolean` — true only for srcs starting `/api/attachment/` (absolute-path form), ≥2 path segments after the prefix, and a JS mirror of `isCleanName`. NOT matched: `https?://…`, `/api/image|file|video/…`, `./…`, `data:`.
- Produces: `decorateAttachmentSrc(src: string): string | null` — inside try/catch: `convertFileSrc(rest, 'jottyatt')` from `@tauri-apps/api/core`; jsdom/failed-convert fallback returns `jottyatt://` + rest verbatim so tests assert deterministically. Returns null for a non-proxyable src.
- Consumes: nothing (pure).

- [ ] **Step 1:** Write the failing tables (same case shapes as T1's parse table: proxyable/not-proxyable/encode/buster-in-rest; decode the DECORATED string back in assertions rather than pinning convertFileSrc's platform form — assert the `jottyatt://att/…` fallback form in jsdom). Run: `npx vitest run src/editor/attachmentProxy.test.ts` → RED.
- [ ] **Step 2:** Implement. Run: GREEN + `npx tsc -p tsconfig.json --noEmit` clean.
- [ ] **Step 3:** Commit: `git add src/editor/attachmentProxy.ts* && git commit -m "feat(editor): attachment src decoration fns (CAPTUREPIP #21 P2)"`.

### Task 4: visual-editor node view + chip + fences

**Files:**
- Create: `src/editor/AttachmentImageView.tsx`
- Modify: `src/editor/extensions/image.ts` (add `addNodeView()`)
- Test: `src/editor/AttachmentImageView.test.tsx`

**Interfaces:**
- Consumes: T3 fns; `ReactNodeViewRenderer` from `@tiptap/react` (extension pattern precedent: `src/editor/extensions/diagramsNodeViews.tsx`); existing `useImageResize` sizing (style attr carries the px).
- Produces: `JottyImage.addNodeView()` returning `ReactNodeViewRenderer(AttachmentImageView)` ONLY when `isProxyableAttachmentSrc(node.attrs.src)`; non-attachment srcs keep the DEFAULT rendering (fence: the existing image/insert tests stay green — no behavior change for url images).

- [ ] **Step 1:** Write failing tests: (a) `decorated` img renders the decorated src; (b) `onError` shows the neutral chip ("image unavailable — retry"); (c) clicking the chip re-sets the img key (cache-buster `?r=<ms>` + resets error state); (d) `onLoad` clears the chip; (e) MODEL-PURITY FENCE: headless editor with `insertImage({src: '/api/attachment/u/n.png'})` — `getJSON().content[0].attrs.src === '/api/attachment/u/n.png'` unchanged through the node view; (f) sizing attrs pass through the node view (width/height → style decls, same rule as image.ts renderHTML). Run → RED.
- [ ] **Step 2:** Implement the component + `addNodeView` gate. Run the FULL file suite for image/resize (`npx vitest run src/editor src/components -t image` is NOT a gate — full `npx vitest run src/editor/extensions.test.ts` files + the two imageResize test files) → GREEN with zero deltas in the untouched suites.
- [ ] **Step 3:** Commit: `git add src/editor/AttachmentImageView* src/editor/extensions/image.ts && git commit -m "feat(editor): attachment image node view with offline chip + retry (CAPTUREPIP #21 P2)"`.

### Task 5: markdown-preview DOM pass

**Files:**
- Modify: `src/components/MarkdownEditor.tsx` (MarkdownPreview effect at :105-113 gains an attachment walk, same idiom as `enhanceDiagramFragment`)
- Test: `src/components/MarkdownEditor.test.tsx` (new describe)

**Interfaces:**
- Consumes: T3 `isProxyableAttachmentSrc`/`decorateAttachmentSrc`.
- Produces: display-only rewrite of `img[src^="/api/attachment/"]` → decorated src + the same chip + click-to-retry. Preview HTML never feeds back into the doc.

- [ ] **Step 1:** Failing test: render MarkdownPreview with a value embedding `/api/attachment/…`; expect the img's rendered src carries the decorated form and the chip appears on simulated error. Run → RED.
- [ ] **Step 2:** Implement the walk (idempotent flag like `data-diagram-done` — rerun-safety). Run: GREEN.
- [ ] **Step 3:** Commit: `git add -u src/components/MarkdownEditor.tsx src/components/MarkdownEditor.test.tsx && git commit -m "feat(preview): decorate attachment images in markdown preview (CAPTUREPIP #21 P2)"`.

### Task 6: seam verification + full gates + version carry

**Files:**
- Modify: `src-tauri/tests/integration_real.rs` (env-gated attachment case), `package.json` + `src-tauri/tauri.conf.json` + `src-tauri/Cargo.toml` (bump), `package-lock.json`/`Cargo.lock` (refresh)
- Test: full gates + probes

- [ ] **Step 1:** integration_real.rs: env-gated test — attachment GET on the fixture (Task 0 seeds) returns 200 + byte-equal file, unknown uuid 404, header asserted. Run with JOTTY_TEST_* set (SKIPPED when unset is legal for plain gates).
- [ ] **Step 2:** Headless UX probe (WebKitGTK, built dist, spec §4.3): img renders with `naturalWidth > 0`; stills at 1280 + 412. Offline probe: stop fixture, warmed cache ⇒ still renders; 403 probe ⇒ chip + on-disk note text byte-unchanged after a Save.
- [ ] **Step 3:** FULL gates to `gates/p6.log`: vitest full (expect 776 + T3/T4/T5 deltas), tsc, cargo --lib (440 + T1/T2 deltas), census 18 Δ0. Byte-fence: the Enterprise-Fortress-shape round-trip test stays green.
- [ ] **Step 4:** Bump **0.36.0** in package.json + tauri.conf.json + Cargo.toml, `npm install --package-lock-only`, `cargo update -p jotty-client --manifest-path src-tauri/Cargo.toml`, diff the `@tauri-apps/api` minor vs the tauri crate minor (2.12 both — must stay).
- [ ] **Step 5:** Commit: `git -c user.name=zeus -c user.email=zeus@local commit` (overrides BEFORE subcommand) `feat: client attachment proxy — jottyatt protocol + image node view + preview (CAPTUREPIP #21)`.
- [ ] **Step 6:** Tracker: CAPTUREPIP #21 → In Progress while implementing, Done at release verification. Release = the standing staged procedure (A APK + `.so` gate + phone jottyatt verify, B desktop bundles, C windows CI) at the explicit release ask.
