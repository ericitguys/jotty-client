import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const invoke = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...a: unknown[]) => invoke(...a) }));

// in-memory event registry: fences drive the NoteEditor's sync-updated gate
const events = vi.hoisted(() => ({ listeners: new Map<string, Array<(e: unknown) => void>>() }));
vi.mock('@tauri-apps/api/event', () => ({
  listen: async (event: string, cb: (e: unknown) => void) => {
    const arr = events.listeners.get(event) ?? [];
    arr.push(cb);
    events.listeners.set(event, arr);
    return () => {
      const l = events.listeners.get(event);
      if (!l) return;
      const i = l.indexOf(cb);
      if (i >= 0) l.splice(i, 1);
    };
  },
}));
const emitSyncUpdated = () => {
  for (const cb of events.listeners.get('sync-updated') ?? []) cb({ payload: null });
};

import NoteEditor from './NoteEditor';
import { useStore } from '../stores/store';

beforeEach(() => {
  invoke.mockReset();
  invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
    if (cmd === 'get_note') return Promise.resolve({ id: args?.id, title: 'T', content: '<p>hello</p>', category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
    if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
    return Promise.resolve(null);
  });
});

describe('NoteEditor', () => {
  it('renders note content and saves on edit after debounce', async () => {
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    // TipTap renders into a contenteditable; assert it mounted
    expect(document.querySelector('.tiptap')).not.toBeNull();
  });

  it('category change saves with the new category after debounce', async () => {
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    fireEvent.change(screen.getByPlaceholderText('Category'), { target: { value: 'Work' } });
    // idle past the 800ms debounce window (real timers per ruling Q)
    await new Promise((resolve) => setTimeout(resolve, 1100));
    // R16 (P2 storage contract): the save payload is markdown — turndown of the legacy '<p>hello</p>' body.
    expect(invoke).toHaveBeenCalledWith('update_note_checked', { id: 'n1', title: 'T', content: 'hello', category: 'Work', expectedUpdatedAt: null });
  });

  it('save button flushes pending edits immediately and refreshes the store', async () => {
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    fireEvent.change(screen.getByPlaceholderText('Category'), { target: { value: 'Urgent' } });
    // NO debounce wait — Save must commit right away
    fireEvent.click(screen.getByText('Save'));
    // R16 (P2 storage contract): the save payload is markdown — turndown of the legacy '<p>hello</p>' body.
    await waitFor(() => expect(invoke).toHaveBeenCalledWith('update_note_checked', { id: 'n1', title: 'T', content: 'hello', category: 'Urgent', expectedUpdatedAt: null }));
    // refreshAll evidence: the store re-pulls the lists
    await waitFor(() => expect(invoke).toHaveBeenCalledWith('list_notes'));
  });

  it('note_switch_does_not_clobber_previous_note', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') {
        if (args?.id === 'n2') return Promise.resolve({ id: 'n2', title: 'T2', content: '<p>two</p>', category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
        return Promise.resolve({ id: args?.id, title: 'T', content: '<p>hello</p>', category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
      }
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    const { rerender } = render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    rerender(<NoteEditor noteId="n2" />);
    await waitFor(() => expect(screen.getByDisplayValue('T2')).toBeInTheDocument());
    // idle past the 800ms debounce window (real timers per ruling Q)
    await new Promise((resolve) => setTimeout(resolve, 1100));
    const updates = invoke.mock.calls.filter((c) => c[0] === 'update_note_checked');
    expect(updates.filter((c) => c[1]?.id === 'n1')).toEqual([]);
    for (const c of updates) expect(c[1]?.id).toBe('n2');
  });

  it('shows the voice panel with playback and duration when the note has audio', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: '<p>hi</p>', category: 'Home', audioPath: '/data/voice/n1.wav', audioDurationSecs: 65, createdAt: null, updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(document.querySelector('.voice-panel')).not.toBeNull());
    const audio = document.querySelector('.voice-panel audio');
    expect(audio).not.toBeNull();
    expect(audio?.getAttribute('src')).toContain('/data/voice/n1.wav');
    expect(document.querySelector('.voice-panel')?.textContent).toContain('1:05');
  });

  it('no audio_path means no voice panel', async () => {
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    expect(document.querySelector('.voice-panel')).toBeNull();
  });

  it('delete audio clears the panel without touching content', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: '<p>hi</p>', category: 'Home', audioPath: '/data/voice/n1.wav', audioDurationSecs: 65, createdAt: null, updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'voice_delete_note_audio') return Promise.resolve({ id: 'n1', title: 'T', content: '<p>hi</p>', category: 'Home', audioPath: null, audioDurationSecs: null, createdAt: null, updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(document.querySelector('.voice-panel')).not.toBeNull());
    fireEvent.click(screen.getByText('Delete audio'));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith('voice_delete_note_audio', { noteId: 'n1' }));
    await waitFor(() => expect(document.querySelector('.voice-panel')).toBeNull());
  });

  it('re-transcribe button calls onRetranscribe with the note id', async () => {
    const onRetranscribe = vi.fn();
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: '<p>hi</p>', category: 'Home', audioPath: '/data/voice/n1.wav', audioDurationSecs: 65, createdAt: null, updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" onRetranscribe={onRetranscribe} />);
    await waitFor(() => expect(document.querySelector('.voice-panel')).not.toBeNull());
    fireEvent.click(screen.getByText('Re-transcribe'));
    expect(onRetranscribe).toHaveBeenCalledWith('n1');
  });

  it('brain button sets brain focus on the loaded note', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'note-uuid-123', title: 'T', content: '<p>hi</p>', category: 'Home', createdAt: null, updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    useStore.setState({ listMode: 'notes', selectedNoteId: 'note-uuid-123', brainFocusId: null });
    render(<NoteEditor noteId="note-uuid-123" />);
    await waitFor(() => expect(screen.getByRole('button', { name: 'Open in Brain' })).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'Open in Brain' }));
    const s = useStore.getState();
    expect(s.listMode).toBe('brain');
    expect(s.brainFocusId).toBe('note-uuid-123');
    expect(s.selectedNoteId).toBeNull();
  });

  it('shows the code language picker in the toolbar', async () => {
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByRole('button', { name: 'Code language' })).toBeInTheDocument());
    // opens the site-style menu with the common language set
    fireEvent.click(screen.getByRole('button', { name: 'Code language' }));
    expect(await screen.findByRole('option', { name: 'Python' })).toBeInTheDocument();
    expect(screen.getAllByRole('option', { name: 'Rust' }).length).toBeGreaterThan(0);
  });

  it('selecting a language inside a code block stamps the language class', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: '<pre><code>x = 1</code></pre>', category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    // click into the code block so the cursor sits inside it
    const code = await waitFor(() => {
      const el = document.querySelector('.tiptap pre code');
      expect(el).not.toBeNull();
      return el as HTMLElement;
    });
    fireEvent.click(code);
    fireEvent.click(screen.getByRole('button', { name: 'Code language' }));
    fireEvent.click(await screen.findByRole('option', { name: 'Python' }));
    // the editor updates the block language; the hint flips to the in-block text
    await waitFor(() => expect(document.querySelector('.code-lang-hint')?.textContent).toBe('applies to this code block'));
    expect(document.querySelector('.tiptap pre code')?.className).toContain('language-python');
  });

  // P2 storage contract: the editor save payload serializes to markdown.
  it('saves markdown: visual edit persists converted markdown, not HTML', async () => {
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    // drive a visual edit the way the suite drives the editor (toolbar
    // command on the loaded paragraph): Heading turns <p>hello</p> → <h2>
    fireEvent.click(screen.getByText('hello'));
    fireEvent.click(screen.getByRole('button', { name: 'Heading' }));
    // idle past the 800ms debounce window (real timers per ruling Q)
    await new Promise((resolve) => setTimeout(resolve, 1100));
    const updates = invoke.mock.calls.filter((c) => c[0] === 'update_note_checked');
    expect(updates.length).toBeGreaterThan(0);
    const content = (updates[updates.length - 1][1] as { content: string }).content;
    expect(content).not.toMatch(/^</); // persisted as markdown, not raw HTML
    expect(content).toBe('## hello'); // md marker: turndown of <h2>hello</h2>
  });

  // P2 back-compat fence: legacy HTML notes (startsWith '<') load + edit as today.
  it('loads legacy HTML notes unchanged (startsWith <)', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: '<p>legacy html</p>', category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    // fed to TipTap as HTML: a real paragraph, not the literal markdown text
    await waitFor(() => expect(document.querySelector('.tiptap p')?.textContent).toBe('legacy html'));
    // ...and it still edits: toolbar Task list converts the loaded paragraph
    fireEvent.click(screen.getByRole('button', { name: 'Task list' }));
    expect(await screen.findByText('legacy html')).toBeInTheDocument();
    // task item node view renders li[data-checked] (no data-type attr in the DOM)
    await waitFor(() => expect(document.querySelector('.tiptap ul[data-type="taskList"] li[data-checked="false"]')).not.toBeNull());
  });

  // P2 storage contract: markdown notes (no '<' prefix) parse into the visual editor.
  it('loads markdown notes (no < prefix) parsed to the visual editor', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: '# Title\n\n- [x] done', category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    // '# Title' → <h1>; '- [x] done' → a checked task item (portal taskItem shape)
    await waitFor(() => expect(document.querySelector('.tiptap h1')?.textContent).toBe('Title'));
    const item = document.querySelector('.tiptap ul[data-type="taskList"] li[data-checked="true"]');
    expect(item).not.toBeNull();
    expect(item?.textContent).toBe('done');
  });

  // P2 task 5 (R13): the toolbar Table button opens the shared insert modal;
  // Insert drives insertTable on the live editor (3 rows + a header row).
  it('Table button opens the insert modal; Insert creates a 3-row table with a header row', async () => {
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    expect(screen.queryByLabelText('Rows')).toBeNull(); // closed until requested
    await waitFor(() => expect(screen.getByRole('button', { name: 'Table' })).toBeEnabled());
    fireEvent.click(screen.getByRole('button', { name: 'Table' }));
    await waitFor(() => expect(screen.getByLabelText('Rows')).toBeInTheDocument());
    expect(screen.getByLabelText('Rows')).toHaveValue(3);
    expect(screen.getByLabelText('Header row')).toBeChecked();
    fireEvent.click(screen.getByRole('button', { name: 'Insert' }));
    await waitFor(() => {
      expect(document.querySelectorAll('.tiptap table tr')).toHaveLength(3);
      expect(document.querySelector('.tiptap table th')).not.toBeNull();
    });
    await waitFor(() => expect(screen.queryByLabelText('Rows')).toBeNull()); // closes after insert
  });

  // P3 task 5 (R18): the file-attachment insert surface is the shared
  // "Attachment URL" PromptModal, reachable once a surface plants the
  // fileModal storage flag (the /file slash item + Extra-dropdown File
  // button land with T6). jsdom cannot reach the live editor instance to
  // plant the flag (the /table //image storage-open-effect gap class), so
  // this fence pins the R18 surface name + the closed-by-default state;
  // the confirm→sniff→setFileAttachment chain is covered headlessly in
  // p3-extensions.test.ts.
  it('keeps the Attachment URL prompt closed until the fileModal flag is planted (T6)', async () => {
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(document.querySelector('.tiptap')).not.toBeNull());
    expect(screen.queryByRole('dialog', { name: 'Attachment URL' })).toBeNull();
  });

  // FIELD BUG 2026-10-18 #2 (prod "test" note): a MARKDOWN note whose first
  // block is an inline-HTML span tripped the startsWith('<') legacy-HTML
  // detector — the load site fed raw markdown to TipTap AS HTML (structure
  // collapsed into one blob) and the Save-flush ran turndown over the raw
  // markdown string, destroying paragraphs and bullets on the server. The
  // detector must only claim BLOCK-level HTML documents.
  const SPAN_MD = [
    '<span style="color: rgb(0, 0, 0)"><span style="font-family: Arial">First paragraph of the field note.</span></span>',
    '',
    '<span style="color: rgb(0, 0, 0)"><span style="font-family: Arial">Second paragraph before the list.</span></span>',
    '',
    '-   <span style="color: rgb(0, 0, 0)"><span style="font-family: Arial">a bullet line kept as a list item</span></span>',
    '',
    '-   <span style="color: rgb(0, 0, 0)"><span style="font-family: \'Times New Roman\'">second bullet kept too</span></span>',
  ].join('\n');

  it('span-first markdown: Save-flush with NO edits stores the content verbatim (no legacy double-conversion)', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: SPAN_MD, category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    await waitFor(() => expect(document.querySelector('.tiptap')).not.toBeNull());
    // NO edit — Save flushes the untouched loaded value
    fireEvent.click(screen.getByText('Save'));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith('update_note_checked', expect.objectContaining({ id: 'n1' })));
    const saved = invoke.mock.calls.find((c) => c[0] === 'update_note_checked')?.[1] as { content: string };
    expect(saved.content).toBe(SPAN_MD);
  });

  it('span-first markdown: an EDIT keeps the markdown structure through save (no blob, spans + bullets intact)', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: SPAN_MD, category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(document.querySelector('.tiptap')).not.toBeNull());
    // one real edit so onUpdate fires and the debounced save runs. jsdom has
    // no execCommand and blind fireEvent.input doesn't drive ProseMirror —
    // reach the mounted TipTap instance through the element the EditorContent
    // rendered and drive the editor's own transaction (append ' edited' to the
    // last paragraph), exactly how the bubble tests obtain their editor.
    const editable = document.querySelector('.tiptap') as HTMLElement;
    const editorFromDom = (editable as unknown as { editor?: { commands: { insertContentAt: (pos: number | 'end', content: string) => void } } }).editor;
    if (editorFromDom) editorFromDom.commands.insertContentAt('end', ' edited');
    else console.warn('no editor on dom element — falling back');
    await new Promise((resolve) => setTimeout(resolve, 1100)); // past the 800ms debounce (real timers)
    const updates = invoke.mock.calls.filter((c) => c[0] === 'update_note_checked');
    expect(updates.length).toBeGreaterThan(0);
    const saved = updates[updates.length - 1][1] as { content: string };
    // structure fences: paragraphs stay separate, bullets stay list items,
    // spans survive — a legacy-style double conversion would have space-joined
    // everything into one line and dissolved the '-   ' markers.
    expect(saved.content).toContain('\n\n');
    expect(saved.content).toContain('-   <span');
    expect(saved.content).toContain('font-family: Arial');
    expect(saved.content).toContain('First paragraph of the field note.');
    expect(saved.content).toContain('edited');
  });

  // p19/F2: a table-OPENING markdown note must not take the legacy raw feed —
  // Save-flush with no edits stores it verbatim (same fence as span-first).
  it('table-first markdown: Save-flush with NO edits stores the content verbatim', async () => {
    const TABLE_MD = '<table><tr><td>cell a</td></tr></table>\n\n**after table in markdown**';
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: TABLE_MD, category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(document.querySelector('.tiptap')).not.toBeNull());
    fireEvent.click(screen.getByText('Save'));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith('update_note_checked', expect.objectContaining({ id: 'n1' })));
    const saved = invoke.mock.calls.find((c) => c[0] === 'update_note_checked')?.[1] as { content: string };
    expect(saved.content).toBe(TABLE_MD);
  });

  // v0.31.5 keyboard-box mobile fix: the TipTap host wrapper carries the
  // .visual-host class (the ≤700px CSS bounds + internally scrolls the editor
  // box through it; :not([hidden]) keeps markdown mode's UA hidden winning).
  // jsdom can't verify layout — the structural pin here just locks the CLASS
  // the CSS targets and the hidden attr's presence; the real box/scroll
  // geometry is gated by the headless WebKitGTK screenshot probe at 412 +
  // keyboard-simulated sizes (see the run ledger).
  it('visual host wrapper: .visual-host class present and unhidden in visual mode', async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ id: 'n1', title: 'T', content: '<p>hi</p>', category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(document.querySelector('.tiptap')).not.toBeNull());
    const host = document.querySelector('#note-editor .visual-host') as HTMLElement | null;
    expect(host).not.toBeNull();
    expect(host!.hasAttribute('hidden')).toBe(false);
  });

  /* ---- editor ping-pong fences (kimi design round 2026-12-11): server
     truth must not be undone by an idle editor's autosave, and the user must
     not be yanked while an edit is pending (the push guard resolves stale
     armed drafts by edit clock instead) ---- */

  it('a sync landing server truth reloads an IDLE open editor (no yank of pending edits)', async () => {
    // mutable server state: the first get_note serves the OLD row, the
    // post-sync get_note serves the phone's newer master copy
    let serverRow = { id: 'n1', title: 'T', content: '<p>hello</p>', category: 'Home', updatedAt: '2026-01-01T00:00:00.000Z', deletedAt: null as string | null, dirty: false };
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ ...serverRow, id: args?.id });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    expect(document.querySelector('.tiptap')?.textContent).toContain('hello');
    // the phone writes master truth; the desktop's sync adopts + emits
    serverRow = { id: 'n1', title: 'T', content: '<p>master truth</p>', category: 'Home', updatedAt: '2026-12-15T12:00:00.000Z', deletedAt: null, dirty: false };
    emitSyncUpdated();
    await waitFor(() => expect(document.querySelector('.tiptap')?.textContent).toContain('master truth'));
    // IDLE reload must not enqueue an update (no autosave churn) — the loaded
    // content rides adopt_server server-side, never a client PUT
    const updates = invoke.mock.calls.filter((c) => c[0] === 'update_note_checked');
    expect(updates).toEqual([]);
  });

  it('an armed autosave is NOT yanked by a sync — the draft keeps its base', async () => {
    let serverRow = { id: 'n1', title: 'T', content: '<p>hello</p>', category: 'Home', updatedAt: '2026-01-01T00:00:00.000Z', deletedAt: null as string | null, dirty: false };
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') return Promise.resolve({ ...serverRow, id: args?.id });
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    // the user types mid-sync: an armed autosave (pending)
    fireEvent.change(screen.getByDisplayValue('T'), { target: { value: 'T-draft' } });
    serverRow = { id: 'n1', title: 'T', content: '<p>master truth</p>', category: 'Home', updatedAt: '2026-12-15T12:00:00.000Z', deletedAt: null, dirty: false };
    emitSyncUpdated();
    await new Promise((resolve) => setTimeout(resolve, 120));
    // the draft is NOT yanked (pending gate) — the user's edit stays in place
    expect(screen.getByDisplayValue('T-draft')).toBeInTheDocument();
    // and the draft saves with ITS OWN edit clock base — LWW resolves it
    await new Promise((resolve) => setTimeout(resolve, 1100));
    expect(invoke).toHaveBeenCalledWith('update_note_checked', expect.objectContaining({ id: 'n1', title: 'T-draft', content: 'hello', category: 'Home' }));
  });

  it('a switch flush does not poison the NEXT note\u2019s stamp base (closure-3 HIGH)', async () => {
    // The A-flush's response stamp must never advance the newly-loaded B's
    // base — otherwise B's first edit carries A's old stamp and the durable
    // layer drops it (or the gate never fires again).
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note' && args?.id === 'a1') {
        return Promise.resolve({ id: 'a1', title: 'A', content: '<p>a body</p>', category: 'Home', updatedAt: '2026-01-01T00:00:00.000Z', deletedAt: null, dirty: false });
      }
      if (cmd === 'get_note' && args?.id === 'b1') {
        return Promise.resolve({ id: 'b1', title: 'B', content: '<p>b body</p>', category: 'Home', updatedAt: '2026-02-01T00:00:00.000Z', deletedAt: null, dirty: false });
      }
      if (cmd === 'update_note_checked') {
        // the durable layer echoes a NEW stamp for whichever note applied
        return Promise.resolve({ applied: true, row: { id: args?.id, title: args?.title, content: args?.content, category: args?.category, updatedAt: args?.id === 'a1' ? '2026-01-02T00:00:00.000Z' : '2026-02-01T01:00:00.000Z', deletedAt: null, dirty: false } });
      }
      return Promise.resolve(null);
    });
    const { rerender } = render(<NoteEditor noteId="a1" />);
    await waitFor(() => expect(screen.getByDisplayValue('A')).toBeInTheDocument());
    // arm A's autosave, then switch to B — the pending A edit flushes mid-switch
    fireEvent.change(screen.getByDisplayValue('A'), { target: { value: 'A-armed' } });
    rerender(<NoteEditor noteId="b1" />);
    // B loads; the A flush lands in the background (applied, stamp A1)
    await waitFor(() => expect(screen.getByDisplayValue('B')).toBeInTheDocument());
    // B's own edit must carry B's stamp (2026-02-01T00:00:00.000Z), never A's
    fireEvent.change(screen.getByDisplayValue('B'), { target: { value: 'B-armed' } });
    await new Promise((resolve) => setTimeout(resolve, 1100));
    const bSaves = invoke.mock.calls.filter((c) => c[0] === 'update_note_checked' && (c[1] as Record<string, unknown>)?.id === 'b1');
    expect(bSaves.length).toBeGreaterThanOrEqual(1);
    expect((bSaves[0][1] as Record<string, unknown>).expectedUpdatedAt).toBe('2026-02-01T00:00:00.000Z');
  });

  it('a keystroke landing mid-gate is never yanked (post-await re-check)', async () => {
    // the gate's get_note stays DEFERRED while the user types: the re-check
    // after the await must drop the reload instead of overwriting the edit
    let deferredNote!: (n: unknown) => void;
    let holdGate = false;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'get_note') {
        if (holdGate) {
          return new Promise((r) => { deferredNote = r; });
        }
        return Promise.resolve({ id: args?.id, title: 'T', content: '<p>hello</p>', category: 'Home', updatedAt: null, deletedAt: null, dirty: false });
      }
      if (cmd === 'update_note_checked') return Promise.resolve({ applied: true, row: { id: args?.id ?? 'n1', title: args?.title ?? 'T', content: args?.content ?? '', category: args?.category ?? 'Home', updatedAt: '2026-12-12T00:00:00.000Z', deletedAt: null, dirty: false } });
      return Promise.resolve(null);
    });
    render(<NoteEditor noteId="n1" />);
    await waitFor(() => expect(screen.getByDisplayValue('T')).toBeInTheDocument());
    // arm the gate with the deferred fetch
    holdGate = true;
    emitSyncUpdated();
    await new Promise((resolve) => setTimeout(resolve, 40));
    // the user types DURING the gate's flight (armed autosave)
    fireEvent.change(screen.getByDisplayValue('T'), { target: { value: 'typed-during-sync' } });
    // resolve the deferred note (master truth, newer stamp)
    deferredNote({ id: 'n1', title: 'T', content: '<p>master truth</p>', category: 'Home', updatedAt: '2026-12-15T12:00:00.000Z', deletedAt: null, dirty: false });
    await new Promise((resolve) => setTimeout(resolve, 100));
    // the post-await re-check bails: the pending keystroke is NOT yanked
    expect(screen.getByDisplayValue('typed-during-sync')).toBeInTheDocument();
    holdGate = false;
  });
});
