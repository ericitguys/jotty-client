#![allow(dead_code)]

use percent_encoding::percent_decode_str;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentRef {
    pub item_uuid: String,
    pub name: String,
}

/// Parses BOTH uri forms; strips any query (cache-buster); pct-decodes name.
/// None on: wrong scheme/host/path-prefix/depth, bad uuid, is_clean_name fail.
/// Accept host forms: jottyatt://att/<uuid>/<name> and
/// http://jottyatt.localhost/att/<uuid>/<name>.
/// The <uuid> segment must be a hex uuid (8-4-4-4-12, case-insensitive).
pub(crate) fn parse_jottyatt_request(uri: &str) -> Option<AttachmentRef> {
    let rest = if let Some(s) = uri.strip_prefix("http://jottyatt.localhost/att/") {
        s
    } else if let Some(s) = uri.strip_prefix("jottyatt://att/") {
        s
    } else {
        return None;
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

pub(crate) fn cache_path(base: &std::path::Path, r: &AttachmentRef) -> Option<std::path::PathBuf> {
    if r.name.is_empty() {
        return None;
    }
    let uuid_lower = r.item_uuid.to_ascii_lowercase();
    let expected = base.join("attachments").join(&uuid_lower);
    let joined = expected.join(&r.name);

    let expected_comps: Vec<std::path::Component<'_>> = expected.components().collect();
    let joined_comps: Vec<std::path::Component<'_>> = joined.components().collect();
    if joined_comps.len() != expected_comps.len() + 1 {
        return None;
    }
    if !joined_comps.starts_with(&expected_comps) {
        return None;
    }
    match joined_comps[expected_comps.len()] {
        std::path::Component::Normal(n) if n.to_str() == Some(&r.name) => {}
        _ => return None,
    }
    Some(joined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const UUID: &str = "550e8400-e29b-41d4-a716-446655440000";
    const UUID_UPPER: &str = "550E8400-E29B-41D4-A716-446655440000";

    fn expect(uuid: &str, name: &str) -> Option<AttachmentRef> {
        Some(AttachmentRef {
            item_uuid: uuid.to_string(),
            name: name.to_string(),
        })
    }

    #[test]
    fn parse_cases() {
        let long_name = "a".repeat(200);
        let cases: Vec<(String, Option<AttachmentRef>)> = vec![
            // both host forms, happy path
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), expect(UUID, "photo.png")),
            ("http://jottyatt.localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), expect(UUID, "photo.png")),
            // percent-encoded name
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/my%20file.png".into(), expect(UUID, "my file.png")),
            // unicode percent-encoded name
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/%C3%A9.png".into(), expect(UUID, "é.png")),
            // cache-buster query stripped
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/photo.png?r=1234567".into(), expect(UUID, "photo.png")),
            ("http://jottyatt.localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png?r=7654321".into(), expect(UUID, "photo.png")),
            // uppercase uuid accepted and lowered
            ("jottyatt://att/550E8400-E29B-41D4-A716-446655440000/photo.png".into(), expect(UUID, "photo.png")),
            // mixed case extension preserved
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/photo.PNG".into(), expect(UUID, "photo.PNG")),
            // wrong scheme
            ("https://jottyatt.localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            // wrong http host
            ("http://jottyatt.other/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            ("http://localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
            // jottyatt host-form oddities: only att host accepted
            ("jottyatt://localhost/att/550e8400-e29b-41d4-a716-446655440000/photo.png".into(), None),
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
            // name containing slash after decode
            ("jottyatt://att/550e8400-e29b-41d4-a716-446655440000/foo%2Fbar.png".into(), None),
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
        ];
        for name in ok {
            assert!(is_clean_name(&name), "should be clean: {:?}", name);
        }
        let bad: Vec<String> = vec![
            "".into(),
            "a".repeat(181),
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
    fn cache_path_cases() {
        let base = PathBuf::from("/tmp/cache");
        let r = AttachmentRef {
            item_uuid: UUID_UPPER.into(),
            name: "photo.png".into(),
        };
        assert_eq!(
            cache_path(&base, &r),
            Some(base.join("attachments").join(UUID).join("photo.png"))
        );

        let mut bad = r.clone();
        bad.name = "..".into();
        assert_eq!(cache_path(&base, &bad), None);

        bad.name = "sub/photo.png".into();
        assert_eq!(cache_path(&base, &bad), None);
    }
}
