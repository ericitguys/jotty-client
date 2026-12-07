import { describe, expect, it } from 'vitest';
import { decorateAttachmentSrc, isProxyableAttachmentSrc } from './attachmentProxy';

// Tables mirror the upstream 1.29.1 isCleanName mirror + the Rust parser's
// contract (jottyatt://[localhost]/att/... | http://jottyatt.localhost/att/...).
const U = '550e8400-e29b-41d4-a716-446655440000';

describe('isProxyableAttachmentSrc', () => {
  const proxyable: string[] = [
    `/api/attachment/${U}/photo.png`,
    '/api/attachment/' + U + '/my%20file.png', // encoded name, decodes clean
    '/api/attachment/' + U + '/a&b.png', // & is not in the unsafe set
    '/api/attachment/' + U + '/é.png',
    '/api/attachment/' + U + '/a'.repeat(1) + '.png' + 'x'.repeat(170), // 178-byte name
    '/api/attachment/' + U + '/sub.jpeg', // deep segments: last is the name
  ];
  for (const src of proxyable) {
    it(`proxyable: ${src.slice(-40)}`, () => expect(isProxyableAttachmentSrc(src)).toBe(true));
  }

  const notProxyable: string[] = [
    'https://example.com/att.png', // absolute external
    '/api/image/user/file.png', // legacy route (cannot key-auth upstream)
    '/api/file/user/file.png',
    '/api/video/user/f.mp4',
    './rel.png', // relative
    'data:image/png;base64,AAAA', // data url
    '/api/attachment/', // uuid+name missing
    '/api/attachment/' + U + '/', // empty name
    '/api/attachment/' + U, // single segment (no name)
    '/api/attachment/' + U + '/%2Ehidden.png', // leading dot post-decode
    '/api/attachment/' + U + '/foo%00bar.png', // control char post-decode
    '/api/attachment/' + U + '/foo%5Cbar.png', // backslash post-decode
    '/api/attachment/' + U + '/foo%ZZ.png', // invalid percent seq
    '/api/attachment/' + U + '/50%25off.png', // decodes to '50%off.png' — literal % rejected by the gate
    '/api/attachment/' + U + '/' + 'a'.repeat(181) + '.png', // byte cap
    // é = 2 bytes: 91 chars = 182 bytes → over; 90 chars = 180 bytes → ok
    `/api/attachment/${U}/${'é'.repeat(91)}`,
  ];
  for (const src of notProxyable) {
    it(`not proxyable: ${src.slice(-40)}`, () => expect(isProxyableAttachmentSrc(src)).toBe(false));
  }

  it('byte-cap boundary: 180 UTF-8 bytes passes', () => {
    // 90 é chars = exactly 180 bytes → proxyable
    expect(isProxyableAttachmentSrc(`/api/attachment/${U}/${'é'.repeat(90)}`)).toBe(true);
  });
});

describe('decorateAttachmentSrc', () => {
  it('decorates a proxyable src to the bare jottyatt form (jsdom fallback)', () => {
    expect(decorateAttachmentSrc(`/api/attachment/${U}/photo.png`)).toBe(
      `jottyatt://att/${U}/photo.png`,
    );
  });

  it('keeps the percent-encoded name VERBATIM in the rest (decode is for the gate only)', () => {
    expect(decorateAttachmentSrc('/api/attachment/' + U + '/my%20file.png')).toBe(
      'jottyatt://att/' + U + '/my%20file.png',
    );
  });

  it('returns null for non-proxyable srcs', () => {
    expect(decorateAttachmentSrc('https://example.com/att.png')).toBeNull();
    expect(decorateAttachmentSrc('/api/image/user/file.png')).toBeNull();
    expect(decorateAttachmentSrc('./rel.png')).toBeNull();
    expect(decorateAttachmentSrc('/api/attachment/')).toBeNull();
  });
});
