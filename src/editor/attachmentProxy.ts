import { convertFileSrc } from '@tauri-apps/api/core';

// Attachment src decoration (CAPTUREPIP #21 P2): the single source of truth for
// the jottyatt display-URL contract. DISPLAY-srcs only — the doc model keeps
// the original absolute-path src (byte-purity law; node views + the preview
// DOM pass never feed these back into storage).
//
// Proxyable = server-relative attachments ONLY:
//   /api/attachment/<uuid>/<name>
// Not proxyable (stay undecorated, render as today): absolute https?:// urls,
// legacy /api/image|file|video/... (server cannot auth them by API key),
// relative ./ paths, data: urls (allowBase64 false upstream parity).
//
// Protocol URL forms (parsed by src-tauri/src/jotty/assets.rs):
//   jottyatt://localhost/att/...        (linux/macos — tauri 2.12 form)
//   http://jottyatt.localhost/att/...   (windows/android form)
//   jottyatt://att/...                  (bare fallback, jsdom test determinism)

const ATTACHMENT_PREFIX = '/api/attachment/';
const NAME_MAX_BYTES = 180;

function decodeSegment(raw: string): string | null {
  try {
    return decodeURIComponent(raw);
  } catch {
    return null; // invalid percent sequence → not proxyable
  }
}

/// Upstream store.ts isCleanName mirror (1.29.1): len>0, utf8 bytes ≤ 180,
/// no leading dot, no controls/DEL, no / \ %.
function isCleanName(name: string): boolean {
  if (name.length === 0) return false;
  if (new TextEncoder().encode(name).length > NAME_MAX_BYTES) return false;
  if (name.startsWith('.')) return false;
  for (const ch of name) {
    const c = ch.codePointAt(0) as number;
    if (c <= 0x1f || c === 0x7f) return false;
    if (ch === '/' || ch === '\\' || ch === '%') return false;
  }
  return true;
}

export function isProxyableAttachmentSrc(src: string): boolean {
  if (typeof src !== 'string' || !src.startsWith(ATTACHMENT_PREFIX)) return false;
  const rest = src.slice(ATTACHMENT_PREFIX.length);
  const segments = rest.split('/');
  if (segments.length < 2) return false; // uuid + name
  const name = segments[segments.length - 1];
  if (name.length === 0) return false;
  const decoded = decodeSegment(name);
  if (decoded === null || !isCleanName(decoded)) return false;
  return true;
}

export function decorateAttachmentSrc(src: string): string | null {
  if (!isProxyableAttachmentSrc(src)) return null;
  const rest = 'att/' + src.slice(ATTACHMENT_PREFIX.length);
  // convertFileSrc is a pure string helper but reads Tauri's platform metadata
  // from the internals global — absent in jsdom/tests, where the bare
  // jottyatt:// form stays deterministic (the Rust parser accepts all forms).
  try {
    const internals = (globalThis as Record<string, unknown>).__TAURI_INTERNALS__ as
      | { platform?: () => string }
      | undefined;
    if (!internals || typeof internals.platform !== 'function') {
      return 'jottyatt://' + rest;
    }
    return convertFileSrc(rest, 'jottyatt');
  } catch {
    return 'jottyatt://' + rest;
  }
}
