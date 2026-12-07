use percent_encoding::{percent_decode_str, percent_encode, AsciiSet, NON_ALPHANUMERIC};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};
use tauri::Manager;
use tokio::sync::Mutex as TokioMutex;

/// Default 30 MiB ceiling for attachment fetch bodies.
pub(crate) const DEFAULT_MAX_BYTES: usize = 30 * 1024 * 1024;

const PATH_SEGMENT_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentRef {
    pub(crate) item_uuid: String,
    pub(crate) name: String,
}

/// Parses ALL accepted URI forms; strips any query (cache-buster); pct-decodes name.
/// None on: wrong scheme/host/path-prefix/depth, bad uuid, is_clean_name fail.
///
/// Accepted forms (all map to the same `(uuid, name)` slot):
///   jottyatt://att/<uuid>/<name>            (jsdom fallback, no authority)
///   jottyatt://localhost/att/<uuid>/<name>  (Tauri convertFileSrc on Linux/macOS/iOS)
///   http://jottyatt.localhost/att/<uuid>/<name>  (Tauri convertFileSrc on Windows/Android)
///
/// Any other host/authority between the scheme and `/att/` is rejected.
/// The <uuid> segment must be a hex uuid (8-4-4-4-12, case-insensitive).
pub(crate) fn parse_jottyatt_request(uri: &str) -> Option<AttachmentRef> {
    let (scheme, after_scheme) = if let Some(s) = uri.strip_prefix("jottyatt://") {
        ("jottyatt", s)
    } else if let Some(s) = uri.strip_prefix("http://") {
        ("http", s)
    } else {
        return None;
    };

    // Consume the scheme-specific authority, then require `/att/`.
    let rest = match scheme {
        "jottyatt" => {
            if let Some(s) = after_scheme.strip_prefix("localhost/att/") {
                s
            } else if let Some(s) = after_scheme.strip_prefix("att/") {
                s
            } else {
                return None;
            }
        }
        "http" => {
            if let Some(s) = after_scheme.strip_prefix("jottyatt.localhost/att/") {
                s
            } else {
                return None;
            }
        }
        _ => return None,
    };

    // Drop any query string before checking structure.
    let path = rest.split('?').next()?;
    let mut parts = path.split('/');
    let uuid_seg = parts.next()?;
    let name_seg = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let item_uuid = canonical_uuid(uuid_seg)?;
    let name = percent_decode_str(name_seg)
        .decode_utf8()
        .ok()?
        .into_owned();

    if name.contains('/') || !is_clean_name(&name) {
        return None;
    }

    Some(AttachmentRef { item_uuid, name })
}

fn canonical_uuid(s: &str) -> Option<String> {
    if s.len() != 36 {
        return None;
    }
    let b = s.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if c != b'-' {
                    return None;
                }
            }
            _ => {
                if !(c.is_ascii_hexdigit()) {
                    return None;
                }
            }
        }
    }
    Some(s.to_ascii_lowercase())
}

/// Upstream store.ts mirror: len > 0, utf8 bytes <= 180, no leading '.',
/// no [\0..\x1f \x7f / \\ %], no lone surrogates (Rust str has no lone
/// surrogates — the % check is load-bearing, the char-class is the fence).
pub(crate) fn is_clean_name(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 180 {
        return false;
    }
    if b[0] == b'.' {
        return false;
    }
    for &c in b {
        if c == b'/' || c == b'\\' || c == b'%' || c < 0x20 || c == 0x7f {
            return false;
        }
    }
    true
}

pub(crate) fn mime_of(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

/// Shared HTTP client + request credentials passed to the cache/fetch path.
/// Kept as a borrow so the caller's JottyClient owns the configured client.
#[derive(Clone, Debug)]
pub(crate) struct AttachmentClientParts<'a> {
    pub(crate) http: &'a reqwest::Client,
    pub(crate) base_url: String,
    pub(crate) api_key: String,
}

/// Production cache slot path: <cache_root>/<lowercase-uuid>/<name>.
/// Defensive component-count / final-name equality check plus upstream parity
/// guards (colon is a Windows drive-relative metachar, rejected explicitly).
pub(crate) fn slot_path(cache_root: &Path, r: &AttachmentRef) -> Option<PathBuf> {
    if r.name.is_empty() || r.name.contains(':') {
        return None;
    }
    if !is_clean_name(&r.name) {
        return None;
    }
    let uuid_lower = r.item_uuid.to_ascii_lowercase();
    let expected = cache_root.join(&uuid_lower);
    let joined = expected.join(&r.name);

    let expected_comps: Vec<Component<'_>> = expected.components().collect();
    let joined_comps: Vec<Component<'_>> = joined.components().collect();
    if joined_comps.len() != expected_comps.len() + 1 {
        return None;
    }
    if !joined_comps.starts_with(&expected_comps) {
        return None;
    }
    match joined_comps[expected_comps.len()] {
        Component::Normal(n) if n.to_str() == Some(&r.name) => {}
        _ => return None,
    }
    Some(joined)
}

/// `.part` sibling for atomic cache writes. `photo.png` -> `photo.png.part`
/// (NOT `photo.part`).
pub(crate) fn part_path(slot: &Path) -> PathBuf {
    let mut p = slot.to_path_buf();
    let mut part_name = slot
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    part_name.push_str(".part");
    p.set_file_name(part_name);
    p
}

#[derive(Debug)]
pub(crate) enum Served {
    Bytes { data: Vec<u8> },
    NotFound,
}

async fn stale_or_notfound(slot: &Path) -> Served {
    match tokio::fs::read(slot).await {
        Ok(data) => Served::Bytes { data },
        Err(_) => Served::NotFound,
    }
}

fn encode_path_segment(s: &str) -> String {
    percent_encode(s.as_bytes(), PATH_SEGMENT_SET).to_string()
}

/// Process-wide per-slot lock map. The outer mutex guards the map only long
/// enough to clone the per-slot Arc; the per-slot mutex is held across the
/// cache-hit read and the fetch+atomic rename so concurrent requests for the
/// same attachment serialize and only one hits the network.
static SLOT_LOCKS: LazyLock<TokioMutex<HashMap<PathBuf, Arc<TokioMutex<()>>>>>
    = LazyLock::new(|| TokioMutex::new(HashMap::new()));

/// Registry sweep trigger: past this many slots, entries no caller holds are
/// dropped (bounded registry — recheck 2026-12-07).
const SLOT_LOCKS_SWEEP: usize = 32;

pub(crate) async fn fetch_or_cached(
    parts: Option<AttachmentClientParts<'_>>,
    cache_root: &Path,
    r: &AttachmentRef,
    max_bytes: usize,
) -> Served {
    let slot = match slot_path(cache_root, r) {
        Some(p) => p,
        None => return Served::NotFound,
    };

    // Serialize all work on this slot (cache read / fetch / rename).
    let slot_lock = {
        let mut map = SLOT_LOCKS.lock().await;
        // Opportunistic sweep: strong_count == 1 means only the map holds the
        // lock (no active or queued caller) — an orphaned entry from a pruned
        // slot. Held-busy entries (count >= 2) survive.
        if map.len() > SLOT_LOCKS_SWEEP {
            map.retain(|_, v| Arc::strong_count(v) > 1);
        }
        map.entry(slot.clone())
            .or_insert_with(|| Arc::new(TokioMutex::new(())))
            .clone()
    };
    let _slot_guard = slot_lock.lock().await;

    // HIT: serve the existing slot directly.
    if let Ok(data) = tokio::fs::read(&slot).await {
        return Served::Bytes { data };
    }

    let parts = match parts {
        Some(p) => p,
        None => return Served::NotFound,
    };

    let url = format!(
        "{}/api/attachment/{}/{}",
        parts.base_url.trim_end_matches('/'),
        r.item_uuid,
        encode_path_segment(&r.name)
    );

    let mut resp = match parts
        .http
        .get(&url)
        .timeout(Duration::from_secs(30))
        .header("x-api-key", parts.api_key)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            log::warn!("fetch_or_cached: transport error for {}: {e}", r.name);
            return stale_or_notfound(&slot).await;
        }
    };

    if !resp.status().is_success() {
        return stale_or_notfound(&slot).await;
    }

    let part = part_path(&slot);
    if let Some(parent) = part.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            log::warn!("fetch_or_cached: create dir for .part failed: {e}");
            return stale_or_notfound(&slot).await;
        }
    }

    let mut file = match tokio::fs::File::create(&part).await {
        Ok(f) => f,
        Err(e) => {
            log::warn!("fetch_or_cached: create .part failed: {e}");
            return stale_or_notfound(&slot).await;
        }
    };

    let mut total: usize = 0;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                total += chunk.len();
                if total > max_bytes {
                    drop(file);
                    if let Err(e) = tokio::fs::remove_file(&part).await {
                        log::warn!("fetch_or_cached: cleanup oversize .part failed: {e}");
                    }
                    return stale_or_notfound(&slot).await;
                }
                if let Err(e) = tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await {
                    drop(file);
                    if let Err(e2) = tokio::fs::remove_file(&part).await {
                        log::warn!("fetch_or_cached: cleanup .part after write error: {e2}");
                    }
                    log::warn!("fetch_or_cached: write .part failed: {e}");
                    return stale_or_notfound(&slot).await;
                }
            }
            Ok(None) => break,
            Err(e) => {
                drop(file);
                if let Err(e2) = tokio::fs::remove_file(&part).await {
                    log::warn!("fetch_or_cached: cleanup .part after stream error: {e2}");
                }
                log::warn!("fetch_or_cached: stream error for {}: {e}", r.name);
                return stale_or_notfound(&slot).await;
            }
        }
    }

    drop(file);

    if total == 0 {
        if let Err(e) = tokio::fs::remove_file(&part).await {
            log::warn!("fetch_or_cached: cleanup empty .part failed: {e}");
        }
        return stale_or_notfound(&slot).await;
    }

    if let Err(e) = tokio::fs::rename(&part, &slot).await {
        log::warn!("fetch_or_cached: rename .part failed: {e}");
        if let Err(e2) = tokio::fs::remove_file(&part).await {
            log::warn!("fetch_or_cached: cleanup .part after rename failed: {e2}");
        }
        return stale_or_notfound(&slot).await;
    }

    let data = match tokio::fs::read(&slot).await {
        Ok(d) => d,
        Err(e) => {
            log::warn!("fetch_or_cached: read new slot failed: {e}");
            return Served::NotFound;
        }
    };

    Served::Bytes { data }
}

pub(crate) async fn prune_cache(cache_root: &Path, cap: u64) {
    if !cache_root.exists() {
        return;
    }

    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    let part_cutoff = SystemTime::now() - Duration::from_secs(600);
    let mut dirs_to_check: Vec<PathBuf> = Vec::new();

    // Walk recursively (real layout is one level deep, but be defensive).
    let mut stack: Vec<PathBuf> = vec![cache_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(e) => e,
            Err(e) => {
                log::warn!("prune_cache: read_dir {} failed: {e}", dir.display());
                continue;
            }
        };

        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(e) => {
                    log::warn!("prune_cache: next_entry failed: {e}");
                    continue;
                }
            };

            let path = entry.path();
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(e) => {
                    log::warn!("prune_cache: metadata failed: {e}");
                    continue;
                }
            };

            if meta.is_dir() {
                stack.push(path.clone());
                dirs_to_check.push(path);
                continue;
            }

            if !meta.is_file() {
                continue;
            }

            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();

            if name.ends_with(".part") {
                // .part files are transient: never count them and purge stale ones.
                if mtime < part_cutoff {
                    if let Err(e) = tokio::fs::remove_file(&path).await {
                        log::warn!("prune_cache: failed to remove stale .part {}: {e}", path.display());
                    }
                }
                continue;
            }

            let size = meta.len();
            total += size;
            files.push((path, size, mtime));
        }
    }

    if total > cap {
        files.sort_by(|a, b| a.2.cmp(&b.2));

        for (path, size, _) in files {
            if total <= cap {
                break;
            }
            if let Err(e) = tokio::fs::remove_file(&path).await {
                log::warn!("prune_cache: failed to remove {}: {e}", path.display());
                continue;
            }
            total -= size;
        }
    }

    // Remove uuid directories that became empty after pruning — DEEPEST first,
    // so a child emptied in this pass lets its parent be removed too
    // (recheck 2026-12-07).
    dirs_to_check.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in dirs_to_check {
        match tokio::fs::read_dir(&dir).await {
            Ok(mut rd) => match rd.next_entry().await {
                Ok(None) => {
                    if let Err(e) = tokio::fs::remove_dir(&dir).await {
                        log::warn!("prune_cache: failed to remove empty dir {}: {e}", dir.display());
                    }
                }
                _ => {}
            },
            Err(_) => {}
        }
    }
}

pub(crate) fn register_jottyatt_protocol(
    b: tauri::Builder<tauri::Wry>,
) -> tauri::Builder<tauri::Wry> {
    b.register_asynchronous_uri_scheme_protocol("jottyatt", |ctx, request, responder| {
        let uri = request.uri().to_string();
        let Some(r) = parse_jottyatt_request(&uri) else {
            responder.respond(not_found_response());
            return;
        };

        let app = ctx.app_handle().clone();
        tauri::async_runtime::spawn(async move {
            // ALL work runs in an inner task that RETURNS the response (never
            // responds); the outer task awaits it and responds EXACTLY ONCE on
            // every branch — a panic/cancellation inside the inner task
            // surfaces as a JoinError and still produces the 404-style reply
            // (recheck 2026-12-07).
            let work = tauri::async_runtime::spawn(async move {
                let cache_root = match app.path().app_cache_dir() {
                    Ok(dir) => dir.join("attachments"),
                    Err(e) => {
                        log::warn!("jottyatt: app_cache_dir failed: {e}");
                        return Err(());
                    }
                };

                // Clone the client out of the managed state so the fetch does not
                // hold the RwLock across the network call.
                let client_opt = {
                    let state = app.state::<crate::state::AppState>();
                    let guard = state.client.read().await;
                    guard.clone()
                };
                let parts = client_opt.as_ref().map(|c| c.attachment_client_parts());

                Ok(match fetch_or_cached(parts, &cache_root, &r, DEFAULT_MAX_BYTES).await {
                    Served::Bytes { data } => http::Response::builder()
                        .status(http::StatusCode::OK)
                        .header(http::header::CONTENT_TYPE, mime_of(&r.name))
                        .header(
                            http::header::CACHE_CONTROL,
                            "private, max-age=31536000, immutable",
                        )
                        .body(data)
                        .unwrap_or_else(|e| {
                            log::warn!("jottyatt: response build failed: {e}");
                            not_found_response()
                        }),
                    Served::NotFound => not_found_response(),
                })
            });
            let response = match work.await {
                Ok(Ok(resp)) => resp,
                Ok(Err(())) => not_found_response(),
                Err(join_err) => {
                    log::warn!("jottyatt: handler task failed: {join_err}");
                    not_found_response()
                }
            };
            responder.respond(response);
        });
    })
}

fn not_found_response() -> http::Response<Vec<u8>> {
    http::Response::builder()
        .status(http::StatusCode::NOT_FOUND)
        .body(Vec::new())
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;
    use std::path::PathBuf;
    use std::sync::LazyLock;
    use tempfile::TempDir;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const UUID: &str = "550e8400-e29b-41d4-a716-446655440000";
    const UUID_UPPER: &str = "550E8400-E29B-41D4-A716-446655440000";

    fn expect(uuid: &str, name: &str) -> Option<AttachmentRef> {
        Some(AttachmentRef {
            item_uuid: uuid.to_string(),
            name: name.to_string(),
        })
    }

    /// Shared reqwest client reused across wiremock tests (no per-fetch builder).
    static SHARED_HTTP: LazyLock<reqwest::Client> =
        LazyLock::new(|| reqwest::Client::new());

    fn client_parts(base_url: String, api_key: String) -> AttachmentClientParts<'static> {
        AttachmentClientParts {
            http: &*SHARED_HTTP,
            base_url,
            api_key,
        }
    }

    #[test]
    fn parse_cases() {
        let long_name = "a".repeat(200);
        let cases: Vec<(String, Option<AttachmentRef>)> = vec![
            // three accepted host/authority forms
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), expect(UUID, "photo.png")),
            ("jottyatt://localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), expect(UUID, "photo.png")),
            ("http://jottyatt.localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), expect(UUID, "photo.png")),
            // percent-encoded name
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/my%20file.png".into(), expect(UUID, "my file.png")),
            // unicode percent-encoded name
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/%C3%A9.png".into(), expect(UUID, "é.png")),
            // cache-buster query stripped
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/photo.png?r=1234567".into(), expect(UUID, "photo.png")),
            ("http://jottyatt.localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png?r=7654321".into(), expect(UUID, "photo.png")),
            ("jottyatt://localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png?r=111".into(), expect(UUID, "photo.png")),
            // uppercase uuid accepted and lowered
            ("jottyatt://att/550E8400-E29B-41D4-A716-446655440000/photo.png".into(), expect(UUID, "photo.png")),
            // mixed-case uuid accepted and lowered
            ("jottyatt://att/550E8400-e29b-41D4-A716-446655440000/photo.png".into(), expect(UUID, "photo.png")),
            // mixed case extension preserved
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/photo.PNG".into(), expect(UUID, "photo.PNG")),
            // wrong scheme
            ("https://jottyatt.localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            // wrong http host (must be jottyatt.localhost)
            ("http://jottyatt.other/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            ("http://localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            ("http://att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            // jottyatt scheme rejects any non-localhost authority and the windows authority
            ("jottyatt://jottyatt.localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            ("jottyatt://other/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            ("jottyatt://att:8080/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            // missing /att/ prefix
            ("jottyatt://api/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            ("http://jottyatt.localhost/api/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            // missing name
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000".into(), None),
            // wrong depth
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/a/b.png".into(), None),
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/".into(), None),
            // empty segments
            ("jottyatt://att//550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            ("http://jottyatt.localhost/att//550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            ("jottyatt://localhost/att//550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            // name containing slash after decode
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/foo%2Fbar.png".into(), None),
            // percent-encoded control / DEL / leading dot / backslash rejected (decode-then-gate)
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/foo%00bar.png".into(), None),
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/%7F.png".into(), None),
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/%2Ehidden.png".into(), None),
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/foo%5Cbar.png".into(), None),
            // strict percent decoding rejects invalid sequences
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/foo%ZZ.png".into(), None),
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/foo%2.png".into(), None),
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/%".into(), None),
            // bad uuid
            ("jottyatt://att/550e8400-e29b-41d4-a716-44665544000g/photo.png".into(), None),
            ("jottyatt://att/550e8400e29b41d4a716446655440000/photo.png".into(), None),
            ("jottyatt://att/not-a-uuid/photo.png".into(), None),
            // dirty names
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/.hidden".into(), None),
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/foo\\bar.png".into(), None),
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/..".into(), None),
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/%".into(), None),
            // 200-byte name rejected
            (format!("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/{}", long_name), None),
        ];
        for (uri, expected) in cases {
            assert_eq!(
                parse_jottyatt_request(&uri),
                expected,
                "parse failed for: {}",
                uri
            );
        }
    }

    #[test]
    fn is_clean_name_cases() {
        let ok: Vec<String> = vec![
            "a".into(),
            "file.png".into(),
            "my file".into(),
            "é.png".into(),
            "a".repeat(180),
            "é".repeat(90), // 180 bytes, exactly at the limit
        ];
        for name in ok {
            assert!(is_clean_name(&name), "should be clean: {:?}", name);
        }
        let bad: Vec<String> = vec![
            "".into(),
            "a".repeat(181),
            "é".repeat(91), // 182 bytes, one byte over the limit
            ".hidden".into(),
            "foo/bar".into(),
            "foo\\bar".into(),
            "foo%bar".into(),
            "foo\u{0000}bar".into(),
            "foo\u{001f}bar".into(),
            "foo\u{007f}bar".into(),
        ];
        for name in bad {
            assert!(!is_clean_name(&name), "should NOT be clean: {:?}", name);
        }
    }

    #[test]
    fn mime_map() {
        let cases: Vec<(&str, &str)> = vec![
            ("x.png", "image/png"),
            ("x.PNG", "image/png"),
            ("x.jpg", "image/jpeg"),
            ("x.JPEG", "image/jpeg"),
            ("x.gif", "image/gif"),
            ("x.webp", "image/webp"),
            ("x.avif", "image/avif"),
            ("x.mp4", "video/mp4"),
            ("x.webm", "video/webm"),
            ("x.mov", "video/quicktime"),
            ("x.pdf", "application/pdf"),
            ("x.txt", "text/plain"),
            ("archive.tar.gz", "application/octet-stream"),
            ("no-dot", "application/octet-stream"),
        ];
        for (name, expected) in cases {
            assert_eq!(mime_of(name), expected, "mime for {}", name);
        }
    }

    #[test]
    fn http_client_accessor_is_exposed() {
        use crate::jotty::client::JottyClient;
        let c = JottyClient::new("http://localhost:12345", "ak").unwrap();
        // Use the accessor so adding it is not a dead-code warning.
        let _ = c.http_client();
    }

    #[test]
    fn slot_path_cases() {
        let base = PathBuf::from("/tmp/cache");
        let r = AttachmentRef {
            item_uuid: UUID_UPPER.into(),
            name: "photo.png".into(),
        };
        assert_eq!(
            slot_path(&base, &r),
            Some(base.join(UUID).join("photo.png"))
        );

        let mut bad = r.clone();
        bad.name = "..".into();
        assert_eq!(slot_path(&base, &bad), None);

        bad.name = "sub/photo.png".into();
        assert_eq!(slot_path(&base, &bad), None);

        bad.name = "C:photo.png".into();
        assert_eq!(slot_path(&base, &bad), None);
    }

    #[test]
    fn part_path_appends_part_extension() {
        let slot = PathBuf::from("/cache/uuid/photo.png");
        assert_eq!(part_path(&slot), PathBuf::from("/cache/uuid/photo.png.part"));
    }

    // ---- CAPTUREPIP #21 P1: cache/fetch/stale/prune tests ------------------

    const A_UUID: &str = "550e8400-e29b-41d4-a716-446655440000";

    fn aref(name: &str) -> AttachmentRef {
        AttachmentRef {
            item_uuid: A_UUID.into(),
            name: name.into(),
        }
    }

    #[tokio::test]
    async fn miss_fetches_and_serves_bytes_not_from_cache() {
        let s = MockServer::start().await;
        let body = b"attachment-bytes".to_vec();
        let r = aref("photo.png");
        let expected_path = format!("/api/attachment/{}/photo.png", A_UUID);
        Mock::given(method("GET"))
            .and(path(&expected_path))
            .and(header("x-api-key", "ak_test"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
            .mount(&s)
            .await;

        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();
        let served = fetch_or_cached(
            Some(client_parts(s.uri(), "ak_test".into())),
            &cache_root,
            &r,
            DEFAULT_MAX_BYTES,
        )
        .await;
        match served {
            Served::Bytes { data } => {
                assert_eq!(data, body);
            }
            other => panic!("expected Bytes, got {:?}", other),
        }

        let slot = cache_root.join(A_UUID).join("photo.png");
        assert_eq!(tokio::fs::read(&slot).await.unwrap(), body);
        assert!(!part_path(&slot).exists());

        let reqs = s.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].url.path(), expected_path);
        assert_eq!(
            reqs[0]
                .headers
                .get("x-api-key")
                .unwrap()
                .to_str()
                .unwrap(),
            "ak_test"
        );
    }

    #[tokio::test]
    async fn hit_serves_cached_slot_without_network() {
        let s = MockServer::start().await;
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let body = b"cached-bytes".to_vec();
        let r = aref("x.png");

        Mock::given(method("GET"))
            .and(path(format!("/api/attachment/{}/x.png", A_UUID)))
            .respond_with(move |_: &wiremock::Request| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_bytes(b"network-bytes")
            })
            .mount(&s)
            .await;

        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();
        let slot = cache_root.join(A_UUID).join("x.png");
        tokio::fs::create_dir_all(slot.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&slot, &body).await.unwrap();

        let served = fetch_or_cached(
            Some(client_parts(s.uri(), "ak".into())),
            &cache_root,
            &r,
            DEFAULT_MAX_BYTES,
        )
        .await;
        match served {
            Served::Bytes { data } => {
                assert_eq!(data, body);
            }
            other => panic!("expected Bytes, got {:?}", other),
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stale_while_error_serves_cached_on_server_error() {
        let s = MockServer::start().await;
        let body = b"stale-bytes".to_vec();
        let r = aref("x.png");
        Mock::given(method("GET"))
            .and(path(format!("/api/attachment/{}/x.png", A_UUID)))
            .respond_with(ResponseTemplate::new(500))
            .mount(&s)
            .await;

        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();
        let slot = cache_root.join(A_UUID).join("x.png");
        tokio::fs::create_dir_all(slot.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&slot, &body).await.unwrap();

        let served = fetch_or_cached(
            Some(client_parts(s.uri(), "ak".into())),
            &cache_root,
            &r,
            DEFAULT_MAX_BYTES,
        )
        .await;
        match served {
            Served::Bytes { data } => {
                assert_eq!(data, body);
            }
            other => panic!("expected Bytes, got {:?}", other),
        }
        assert_eq!(tokio::fs::read(&slot).await.unwrap(), body);
        assert!(!part_path(&slot).exists());
    }

    #[tokio::test]
    async fn non_2xx_returns_not_found_and_leaves_cache_clean() {
        let statuses = [401u16, 403, 404, 500];
        for status in statuses {
            let s = MockServer::start().await;
            let r = aref("x.png");
            Mock::given(method("GET"))
                .and(path(format!("/api/attachment/{}/x.png", A_UUID)))
                .respond_with(ResponseTemplate::new(status))
                .mount(&s)
                .await;

            let _tmp = TempDir::new().unwrap();
            let cache_root = _tmp.path().to_path_buf();
            let served = fetch_or_cached(
                Some(client_parts(s.uri(), "ak".into())),
                &cache_root,
                &r,
                DEFAULT_MAX_BYTES,
            )
            .await;
            assert!(
                matches!(served, Served::NotFound),
                "status {} should produce NotFound",
                status
            );

            let slot = cache_root.join(A_UUID).join("x.png");
            assert!(!slot.exists(), "status {} wrote a slot", status);
            assert!(
                !part_path(&slot).exists(),
                "status {} left a .part",
                status
            );
            let reqs = s.received_requests().await.unwrap();
            assert_eq!(
                reqs.len(),
                1,
                "status {} must have actually reached the server (vacuity guard)",
                status
            );
        }
    }

    #[tokio::test]
    async fn not_connected_returns_not_found_without_network() {
        // Ruling: cache-first is the binding success criterion (works offline
        // after first display). The "not connected => 404" line in the spec
        // governs the FETCH path. With no cache and no client we must 404 and
        // make zero network requests.
        let s = MockServer::start().await;
        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();
        let r = aref("x.png");
        let served = fetch_or_cached(None, &cache_root, &r, DEFAULT_MAX_BYTES).await;
        assert!(matches!(served, Served::NotFound));
        let slot = cache_root.join(A_UUID).join("x.png");
        assert!(!slot.exists());
        assert!(s.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn not_connected_serves_warm_cache_without_network() {
        // Cache-first even when no JottyClient is available: the spec's
        // offline rule is satisfied as long as the slot exists.
        let s = MockServer::start().await;
        let body = b"warm-bytes".to_vec();
        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();
        let r = aref("x.png");
        let slot = cache_root.join(A_UUID).join("x.png");
        tokio::fs::create_dir_all(slot.parent().unwrap()).await.unwrap();
        tokio::fs::write(&slot, &body).await.unwrap();

        let served = fetch_or_cached(None, &cache_root, &r, DEFAULT_MAX_BYTES).await;
        match served {
            Served::Bytes { data } => {
                assert_eq!(data, body);
            }
            other => panic!("expected Bytes, got {:?}", other),
        }
        assert!(s.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn over_max_bytes_aborts_fetch_and_cleans_up() {
        let s = MockServer::start().await;
        let body = b"01234567890123456789".to_vec(); // 20 bytes
        let r = aref("big.png");
        Mock::given(method("GET"))
            .and(path(format!("/api/attachment/{}/big.png", A_UUID)))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&s)
            .await;

        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();
        let served = fetch_or_cached(
            Some(client_parts(s.uri(), "ak".into())),
            &cache_root,
            &r,
            8,
        )
        .await;
        assert!(matches!(served, Served::NotFound));

        let slot = cache_root.join(A_UUID).join("big.png");
        assert!(!slot.exists());
        assert!(!part_path(&slot).exists());
    }

    #[tokio::test]
    async fn concurrent_fetches_serialize_on_slot_single_network_hit() {
        let s = MockServer::start().await;
        let body = b"shared-bytes".to_vec();
        let body_for_closure = body.clone();
        let r = aref("photo.png");

        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        Mock::given(method("GET"))
            .and(path(format!("/api/attachment/{}/photo.png", A_UUID)))
            .respond_with(move |_: &wiremock::Request| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .set_body_bytes(body_for_closure.clone())
                    .set_delay(Duration::from_millis(50))
            })
            .mount(&s)
            .await;

        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();

        let f = || async {
            fetch_or_cached(
                Some(client_parts(s.uri(), "ak".into())),
                &cache_root,
                &r,
                DEFAULT_MAX_BYTES,
            )
            .await
        };

        let (a, b, c) = tokio::join!(f(), f(), f());
        for (i, served) in [a, b, c].iter().enumerate() {
            match served {
                Served::Bytes { data, .. } => assert_eq!(
                    *data,
                    body,
                    "task {} received mismatched bytes",
                    i
                ),
                other => panic!("task {} expected Bytes, got {:?}", i, other),
            }
        }

        let slot = cache_root.join(A_UUID).join("photo.png");
        assert_eq!(tokio::fs::read(&slot).await.unwrap(), body);
        assert!(!part_path(&slot).exists());
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only one network hit should occur for the same slot"
        );
        assert_eq!(s.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn outgoing_percent_encodes_name_with_space_and_ampersand() {
        let s = MockServer::start().await;
        let r1 = aref("my file.png");
        let r2 = aref("a&b.png");

        Mock::given(method("GET"))
            .and(path(format!("/api/attachment/{}/my%20file.png", A_UUID)))
            .and(header("x-api-key", "ak"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"space"))
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/api/attachment/{}/a%26b.png", A_UUID)))
            .and(header("x-api-key", "ak"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"amp"))
            .mount(&s)
            .await;

        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();

        let served1 = fetch_or_cached(
            Some(client_parts(s.uri(), "ak".into())),
            &cache_root,
            &r1,
            DEFAULT_MAX_BYTES,
        )
        .await;
        let served2 = fetch_or_cached(
            Some(client_parts(s.uri(), "ak".into())),
            &cache_root,
            &r2,
            DEFAULT_MAX_BYTES,
        )
        .await;

        assert!(matches!(served1, Served::Bytes { data, .. } if data == b"space"));
        assert!(matches!(served2, Served::Bytes { data, .. } if data == b"amp"));

        let reqs = s.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 2);
        let paths: Vec<&str> = reqs.iter().map(|r| r.url.path()).collect();
        assert!(paths.contains(&format!("/api/attachment/{}/my%20file.png", A_UUID).as_str()));
        assert!(paths.contains(&format!("/api/attachment/{}/a%26b.png", A_UUID).as_str()));
        for p in &paths {
            assert!(!p.contains("%25"), "path must not be double-encoded: {}", p);
            assert!(!p.contains('?'), "ampersand must encode inside the path, not split query: {}", p);
        }
    }

    #[tokio::test]
    async fn prune_recursively_drops_oldest_nested_files_cleans_parts_and_empty_dirs() {
        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();
        let uuid_a = A_UUID;
        let uuid_b = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

        let f_old = cache_root.join(uuid_a).join("photo.png");
        let f_mid = cache_root.join(uuid_a).join("doc.pdf");
        let f_new = cache_root.join(uuid_b).join("note.txt");
        let stale_part = cache_root.join(uuid_b).join("stale.png.part");
        let fresh_part = cache_root.join(uuid_b).join("fresh.png.part");

        tokio::fs::create_dir_all(f_old.parent().unwrap()).await.unwrap();
        tokio::fs::create_dir_all(f_new.parent().unwrap()).await.unwrap();

        tokio::fs::write(&f_old, &[0u8; 200]).await.unwrap();
        tokio::fs::write(&f_mid, &[0u8; 200]).await.unwrap();
        tokio::fs::write(&f_new, &[0u8; 200]).await.unwrap();
        tokio::fs::write(&stale_part, &[0u8; 50]).await.unwrap();
        tokio::fs::write(&fresh_part, &[0u8; 50]).await.unwrap();

        let now = SystemTime::now();
        let t_old = now - Duration::from_secs(300);
        let t_mid = now - Duration::from_secs(200);
        let t_new = now - Duration::from_secs(100);
        let t_stale_part = now - Duration::from_secs(900); // > 10 minutes old
        let t_fresh_part = now - Duration::from_secs(30);  // recent, keep

        for (p, t) in [
            (&f_old, t_old),
            (&f_mid, t_mid),
            (&f_new, t_new),
            (&stale_part, t_stale_part),
            (&fresh_part, t_fresh_part),
        ] {
            let f = std::fs::File::open(p).unwrap();
            f.set_times(FileTimes::new().set_modified(t)).unwrap();
        }

        // cap = 400 bytes: must drop the oldest 200-byte file to get under cap.
        prune_cache(&cache_root, 400).await;

        assert!(!f_old.exists(), "oldest nested file should have been pruned");
        assert!(f_mid.exists(), "middle nested file should survive");
        assert!(f_new.exists(), "newest nested file should survive");
        assert!(!stale_part.exists(), "stale .part file should be purged");
        assert!(fresh_part.exists(), "fresh .part file should survive");

        // uuid_a dir is now empty (both its files pruned? actually f_old pruned, f_mid stays)
        assert!(cache_root.join(uuid_a).exists(), "uuid_a still has f_mid");
        assert!(cache_root.join(uuid_b).exists(), "uuid_b still has files");

        // Drop f_mid as well and verify the empty uuid_a dir is removed.
        tokio::fs::remove_file(&f_mid).await.unwrap();
        prune_cache(&cache_root, 100).await;
        assert!(!cache_root.join(uuid_a).exists(), "empty uuid dir should be removed");
        assert!(cache_root.join(uuid_b).exists(), "non-empty uuid dir should survive");
    }

    #[tokio::test]
    async fn prune_drops_oldest_files_until_under_cap() {
        // Retained for the flat-layout regression shape: the implementation now
        // recurses, so flat files still behave identically.
        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();
        let f1 = cache_root.join("oldest.bin");
        let f2 = cache_root.join("middle.bin");
        let f3 = cache_root.join("newest.bin");

        tokio::fs::write(&f1, &[0u8; 200]).await.unwrap();
        tokio::fs::write(&f2, &[0u8; 200]).await.unwrap();
        tokio::fs::write(&f3, &[0u8; 200]).await.unwrap();

        let now = SystemTime::now();
        let t1 = now - Duration::from_secs(300);
        let t2 = now - Duration::from_secs(200);
        let t3 = now - Duration::from_secs(100);

        for (p, t) in [(&f1, t1), (&f2, t2), (&f3, t3)] {
            let f = std::fs::File::open(p).unwrap();
            f.set_times(FileTimes::new().set_modified(t)).unwrap();
        }

        prune_cache(&cache_root, 400).await;
        assert!(!f1.exists(), "oldest file should have been pruned");
        assert!(f2.exists(), "middle file should survive");
        assert!(f3.exists(), "newest file should survive");

        // empty directory is a no-op
        let _empty_tmp = TempDir::new().unwrap();
        let empty = _empty_tmp.path().to_path_buf();
        prune_cache(&empty, 100).await;
    }

    #[tokio::test]
    async fn slot_lock_registry_sweeps_orphaned_entries() {
        // The per-slot lock registry is process-wide; entries no caller holds
        // (strong_count == 1, only the map itself) must be dropped once the
        // registry passes the sweep threshold (recheck 2026-12-07 leak fix).
        use super::SLOT_LOCKS;
        {
            let mut map = SLOT_LOCKS.lock().await;
            for i in 0..40u32 {
                map.insert(
                    PathBuf::from(format!("/orphan/slot-{i}")),
                    Arc::new(tokio::sync::Mutex::new(())),
                );
            }
        }
        // 40 filler orphans + sweep fires on the next acquisition (len > 32).
        let _tmp = TempDir::new().unwrap();
        let cache_root = _tmp.path().to_path_buf();
        let r = aref("sweep-probe.png");
        let served = fetch_or_cached(None, &cache_root, &r, DEFAULT_MAX_BYTES).await;
        assert!(matches!(served, Served::NotFound));

        // Another parallel test may hold the registry lock at this instant —
        // poll briefly instead of failing on a transient contention. Other
        // tests' LIVE entries may legitimately exist; what must be gone are
        // the 40 planted orphans.
        let mut orphans_left = 40usize;
        for _ in 0..50 {
            if let Ok(m) = SLOT_LOCKS.try_lock() {
                orphans_left = (0..40u32)
                    .filter(|i| {
                        m.contains_key(&PathBuf::from(format!("/orphan/slot-{i}")))
                    })
                    .count();
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            orphans_left, 0,
            "registry must sweep orphaned lock entries"
        );
    }
}
