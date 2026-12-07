import { useState } from 'react';
import type { CSSProperties } from 'react';
import { NodeViewWrapper } from '@tiptap/react';

import { decorateAttachmentSrc } from './attachmentProxy';

interface AttachmentImageViewProps {
  node: {
    attrs: {
      src: string;
      alt?: string;
      title?: string;
      style?: string | null;
      width?: number | null;
      height?: number | null;
    };
  };
}

function parseStyleString(style: string): CSSProperties {
  const result: CSSProperties = {};
  for (const raw of style.split(';')) {
    const decl = raw.trim();
    if (!decl) continue;
    const colon = decl.indexOf(':');
    if (colon === -1) continue;
    const key = decl.slice(0, colon).trim();
    const value = decl.slice(colon + 1).trim();
    if (!key || value === '') continue;
    const camelKey = key.replace(/-([a-z])/g, (_, letter) => letter.toUpperCase());
    (result as Record<string, string | number>)[camelKey] = value;
  }
  return result;
}

function buildImageStyle(attrs: AttachmentImageViewProps['node']['attrs']): CSSProperties | undefined {
  if (attrs.style) return parseStyleString(attrs.style);
  const result: CSSProperties = {};
  if (typeof attrs.width === 'number' && attrs.width > 0) {
    result.width = `${attrs.width}px`;
  }
  if (typeof attrs.height === 'number' && attrs.height > 0) {
    result.height = `${attrs.height}px`;
  }
  return Object.keys(result).length > 0 ? result : undefined;
}

export function AttachmentImageView({ node }: AttachmentImageViewProps) {
  const attrs = node.attrs;
  const decoratedSrc = decorateAttachmentSrc(attrs.src);
  if (!decoratedSrc) {
    // Invariant: the node view is only mounted for proxyable srcs; if the
    // gate ever leaks, fall back to nothing (the default render will run).
    return null;
  }

  const [hasError, setHasError] = useState(false);
  const [retryBuster, setRetryBuster] = useState<number | null>(null);

  const imgSrc = retryBuster !== null ? `${decoratedSrc}?r=${retryBuster}` : decoratedSrc;
  const style = buildImageStyle(attrs);

  return (
    <NodeViewWrapper className="attachment-image-view">
      <img
        key={imgSrc}
        src={imgSrc}
        alt={attrs.alt ?? ''}
        title={attrs.title ?? ''}
        style={style}
        onLoad={() => setHasError(false)}
        onError={() => setHasError(true)}
      />
      {hasError && (
        <button
          type="button"
          className="attachment-image-chip"
          onClick={() => {
            setRetryBuster(Date.now());
            setHasError(false);
          }}
        >
          image unavailable — retry
        </button>
      )}
    </NodeViewWrapper>
  );
}
