import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { Editor } from '@tiptap/core';
import { EditorContent } from '@tiptap/react';

import { noteEditorExtensions } from './extensions';
import { AttachmentImageView } from './AttachmentImageView';
import { decorateAttachmentSrc } from './attachmentProxy';

const U = '550e8400-e29b-41d4-a716-446655440000';
const PROXY_SRC = `/api/attachment/${U}/n.png`;
const DECORATED = decorateAttachmentSrc(PROXY_SRC);

interface TestNode {
  attrs: {
    src: string;
    alt?: string;
    title?: string;
    style?: string | null;
    width?: number | null;
    height?: number | null;
  };
}

const baseNode = (attrs: TestNode['attrs']): TestNode => ({ attrs });

function editorWith(content: string): Editor {
  const ed = new Editor({
    extensions: noteEditorExtensions(),
    content,
  });
  return ed;
}

const liveEditors: Editor[] = [];
function editorWithTracked(content: string): Editor {
  const ed = editorWith(content);
  liveEditors.push(ed);
  return ed;
}

afterEach(() => {
  cleanup();
  for (const ed of liveEditors.splice(0)) ed.destroy();
});

/** Attrs of the first node of the given type in the doc. */
function firstNodeAttrs(editor: Editor, type: string): Record<string, unknown> | undefined {
  const json = editor.getJSON() as { content?: Array<{ type: string; attrs?: Record<string, unknown> }> };
  return json.content?.find((n) => n.type === type)?.attrs;
}

describe('AttachmentImageView', () => {
  it('renders the decorated jottyatt src for a proxyable attachment', () => {
    render(<AttachmentImageView node={baseNode({ src: PROXY_SRC })} />);
    const img = document.querySelector('img');
    expect(img).not.toBeNull();
    expect(img?.getAttribute('src')).toBe(DECORATED);
  });

  it('preserves alt and title attributes from the node', () => {
    render(<AttachmentImageView node={baseNode({ src: PROXY_SRC, alt: 'alt text', title: 'tip' })} />);
    const img = document.querySelector('img');
    expect(img?.getAttribute('alt')).toBe('alt text');
    expect(img?.getAttribute('title')).toBe('tip');
  });

  it('shows the retry chip on img error and clears it when retry is clicked', () => {
    render(<AttachmentImageView node={baseNode({ src: PROXY_SRC })} />);
    const img = document.querySelector('img') as HTMLImageElement;
    expect(screen.queryByText('image unavailable — retry')).toBeNull();
    fireEvent.error(img);
    const chip = screen.getByText('image unavailable — retry');
    expect(chip).toBeInTheDocument();
    fireEvent.click(chip);
    const nextImg = document.querySelector('img') as HTMLImageElement;
    expect(nextImg.getAttribute('src')).toMatch(/\?r=\d+$/);
    expect(screen.queryByText('image unavailable — retry')).toBeNull();
    fireEvent.load(nextImg);
    expect(screen.queryByText('image unavailable — retry')).toBeNull();
  });

  it('derives the same style from width/height attrs as the JottyImage renderHTML path', () => {
    const ref = editorWithTracked('<p>x</p>');
    ref.commands.insertImage({ src: 'https://example.com/i.png', width: 300, height: 200 });
    const html = ref.getHTML();
    const match = html.match(/style="([^"]*)"/);
    const expected = match?.[1] ?? '';

    render(<AttachmentImageView node={baseNode({ src: PROXY_SRC, width: 300, height: 200 })} />);
    const img = document.querySelector('img');
    expect(img?.getAttribute('style')).toBe(expected);
  });

  it('uses the explicit style attr verbatim when present', () => {
    render(<AttachmentImageView node={baseNode({ src: PROXY_SRC, style: 'border-radius: 4px; width: 120px' })} />);
    const img = document.querySelector('img');
    // React normalizes the trailing semicolon when setting style from an object.
    expect(img?.getAttribute('style')).toBe('border-radius: 4px; width: 120px;');
  });
});

describe('JottyImage node view integration', () => {
  it('model-purity fence: the doc src is unchanged after mount and round-trip', () => {
    const editor = editorWithTracked(`<img src="${PROXY_SRC}" alt="pic">`);
    const attrs = firstNodeAttrs(editor, 'image');
    expect(attrs?.src).toBe(PROXY_SRC);
    expect(attrs?.alt).toBe('pic');
    const html = editor.getHTML();
    expect(html).toContain(`src="${PROXY_SRC}"`);
    expect(html).not.toContain('jottyatt://');
  });

  it('mounts the node view for proxyable attachments so the live img uses the decorated src', async () => {
    const editor = editorWithTracked(`<img src="${PROXY_SRC}" alt="pic">`);
    render(<EditorContent editor={editor} />);
    await waitFor(() => expect(document.querySelector('img')?.getAttribute('src')).toBe(DECORATED));
    expect(editor.view.dom.querySelector('img[src^="jottyatt://"]')).not.toBeNull();
  });

  it('does not mount the node view for non-attachment srcs (default rendering)', () => {
    const editor = editorWithTracked('<img src="https://example.com/i.png" alt="external">');
    const img = editor.view.dom.querySelector('img');
    expect(img).not.toBeNull();
    expect(img?.getAttribute('src')).toBe('https://example.com/i.png');
    expect(editor.view.dom.querySelector('img[src^="jottyatt://"]')).toBeNull();
    expect(editor.getHTML()).not.toContain('jottyatt://');
  });
});

// Keep the updateAttributes prop honest even though the component does not use it.
void vi;
