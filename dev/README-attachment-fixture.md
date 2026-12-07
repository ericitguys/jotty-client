# Attachment fixture (CAPTUREPIP #21 P0, 2026-12-07)

Dev fixture for the attachment-proxy work: `ghcr.io/fccview/jotty:1.29.1` PINNED in
`docker-compose.yml` (was `latest`; a floating tag drifts the harness silently).
Serve is needed for the P3 UX probe + the `integration_real.rs` attachment case.

## Live facts (source-verified 1.29.1)

- Health: `http://127.0.0.1:1122/api/health` → `{"status": "healthy", "version": "1.29.1"}`.
- Data binds: `./data|./config|./cache → /app/data|config|.next/cache` (resolve with
  `docker inspect` before touching files on disk — the bind has drifted before).
- Auth: `X-API-Key` header; key lives in `dev/data/users/users.json` (top-level LIST,
  `apiKey` field — extract, never print).
- Attachment serving (`GET /api/attachment/{itemUuid}/{name}`) REQUIRES the URL uuid
  to locate a real NOTE (or checklist): `locateItem(uuid)` greps the item tree, then
  `mayView` (owner-read via the API key works). The file is read from
  `data/attachments/<uuid-LOWERCASE>/<name>` (`folderOf` lowercases; `fileOf` needs
  `isCleanName`: no leading dot, no `\\ / \0 %` chars, ≤180 bytes).
  A random uuid with no matching item 404s (_turnAway) EVEN with the file present.

## Seeded fixture (P3 surface)

- Note: title `Attachment Fixture` (category INBOX), content embeds
  `/api/attachment/9c2391e0-7db7-4f34-9391-28173791279a/fixture-red.png`
- File: `dev/data/attachments/9c2391e0-7db7-4f34-9391-28173791279a/fixture-red.png`
  (69-byte 1x1 red PNG; a GET returns it byte-exact for the keyed viewer).
- Re-seed / recreate after wiping `dev/data`: `python3 dev/seed-attachment-fixture.py`
  (also writes a fresh note; tolerates prior runs by renaming the folder to the
  created note's uuid).

## Gates on the swapped harness (pre-existing-green proof, 2026-12-07)

vitest 776/776 · tsc clean · cargo 440/0/1i · census 18 Δ0
(logs: `gates/p0-*.log`)
