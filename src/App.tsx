import { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { listen } from '@tauri-apps/api/event';
import Sidebar from './components/Sidebar';
import AgendaView from './components/AgendaView';
import NoteList from './components/NoteList';
import ChecklistList from './components/ChecklistList';
import TriageView from './components/TriageView';
import ChecklistView from './components/ChecklistView';
import NoteEditor from './components/NoteEditor';
import BrainView from './components/BrainView';
import SyncBadge from './components/SyncBadge';
import VoicePendingBadge from './components/VoicePendingBadge';
import RecurrenceSweepTimer from './components/RecurrenceSweepTimer';
import ReminderSweepTimer from './components/ReminderSweepTimer';
import ConflictDialog from './components/ConflictDialog';
import CommandBar from './components/CommandBar';
import { QuickCapture } from './components/QuickCapture';
import SettingsModal from './components/SettingsModal';
import VoiceNoteReview from './components/VoiceNoteReview';
import * as api from './api/client';
import type { VoiceRecordingDto } from './api/types';
import { useStore, isCaptureZone } from './stores/store';
import { Icon } from './components/icons';

type VoiceFlow =
  | { mode: 'new' }
  | { mode: 'resume'; recording: VoiceRecordingDto }
  | { mode: 'retranscribe'; noteId: string };

export default function App() {
  const { connection, notes, checklists, selectedNoteId, selectedChecklistId, selectedCategory, listMode, prefs, branding, themeOverride, reduceMotion, selectNote, selectChecklist, refreshAll, refreshUpdate, brainFocusId, brainPrefs, setBrainFocus, setBrainPrefs, setBrainDimension } = useStore();
  const [showConflicts, setShowConflicts] = useState(false);
  const [voice, setVoice] = useState<VoiceFlow | null>(null);
  const [resumeRows, setResumeRows] = useState<VoiceRecordingDto[] | null>(null);
  const [contentNonce, setContentNonce] = useState(0); // remounts NoteEditor after a retranscribe save
  // Storm guard (kimi audit 5.1): while one voice_retry_pending pass is still
  // running, debounced 'online' bursts must not start a second parallel pass
  // (the Rust side guards only per-row state). A ref lives across effect
  // re-runs and is read live by the listener closure, so it never goes stale.
  const voiceRetryInFlightRef = useRef(false);

  // Branding mirror: window title follows the instance's app name. The native
  // setTitle call is best-effort (skipped outside a real webview, e.g. tests)
  // and needs the core:window:allow-set-title capability grant — core:default
  // alone does NOT allow it, and the denial would surface here as a silent
  // catch (the 0.15.2 "titlebar never followed branding" bug).
  const title = branding?.name ?? 'jotty·desktop';
  useEffect(() => {
    document.title = title;
    (async () => {
      try {
        const { getCurrentWindow } = await import('@tauri-apps/api/window');
        await getCurrentWindow().setTitle(title);
      } catch { /* no Tauri webview (vitest), or ACL-denied */ }
    })();
  }, [title]);
  const [showSearch, setShowSearch] = useState(false);
  const [showSettings, setShowSettings] = useState(false);
  // Quick capture (capture-foundation P1 T2): the hotkey bumps this nonce and
  // QuickCapture focuses its input when the increment lands.
  const [qcFocus, setQcFocus] = useState(0);
  // Mobile layout (Pixel 9 etc.): the sidebar becomes an off-canvas drawer and
  // the editor takes the full screen; the desktop grid is untouched (CSS gates
  // both behaviors behind a max-width media query).
  const [drawerOpen, setDrawerOpen] = useState(false);
  useEffect(() => { setDrawerOpen(false); }, [selectedNoteId, selectedChecklistId]);

  // Category filter: exact path match or a descendant (prefix) — clicking the
  // parent "Work" also shows notes in "Work/Projects".
  const inCategory = (cat: string, path: string) => cat === path || cat.startsWith(`${path}/`);
  // Capture-zone isolation (capture-foundation P1 T3): `!INBOX` notes surface
  // ONLY on the inbox category view — hidden from the default wall and from
  // every other notes-category view; when the inbox IS selected, it shows ONLY
  // capture-zone rows. The checklists branch has no capture zone and keeps the
  // plain prefix match.
  const inboxSelected =
    selectedCategory?.type === 'notes' && isCaptureZone(selectedCategory.path);
  const filteredNotes = selectedCategory?.type === 'notes'
    ? (notes ?? []).filter((n) =>
        inboxSelected
          ? isCaptureZone(n.category)
          : inCategory(n.category, selectedCategory.path) && !isCaptureZone(n.category),
      )
    : (notes ?? []).filter((n) => !isCaptureZone(n.category));
  const filteredChecklists = selectedCategory?.type === 'checklists'
    ? checklists.filter((c) => inCategory(c.category, selectedCategory.path))
    : checklists;

  // Web preference mirror: default filters (read-only — edited on the web).
  const noteFilter = prefs?.defaultNoteFilter ?? 'all';
  const listFilter = prefs?.defaultChecklistFilter ?? 'all';
  const visibleNotes = (() => {
    // Inbox surface (capture-foundation P1 T3): the pinned/recent preference
    // filters are BYPASSED inside !INBOX — a default 'pinned' pref must never
    // swallow the just-captured card the user navigated here to triage.
    if (inboxSelected) return filteredNotes;
    let list = filteredNotes;
    if (noteFilter === 'pinned' && prefs) list = list.filter((n) => prefs.pinnedNotes.includes(n.id));
    if (noteFilter === 'recent') list = [...list].sort((a, b) => (b.updatedAt ?? '').localeCompare(a.updatedAt ?? ''));
    return list;
  })();
  const visibleChecklists = (() => {
    let list = filteredChecklists;
    if (listFilter === 'pinned' && prefs) list = list.filter((c) => prefs.pinnedLists.includes(c.id));
    if (listFilter === 'completed') list = list.filter((c) => c.completed);
    if (listFilter === 'incomplete') list = list.filter((c) => !c.completed);
    if (listFilter === 'task' || listFilter === 'simple') list = list.filter((c) => c.listType === listFilter);
    return list;
  })();

  // Triage integration (P2 T5): the capture surface's rows — EVERY capture-zone
  // note (nested !INBOX/* zones too), newest capture first (createdAt desc, id
  // tiebreak mirroring the view's own defensive sort). visibleNotes stays
  // untouched: TriageView is a SEPARATE branch of the wall swap, the P1
  // semantics for every other surface are byte-stable.
  const inboxNotes = (notes ?? [])
    .filter((n) => isCaptureZone(n.category))
    .sort((a, b) => {
      const ka = a.createdAt ?? '';
      const kb = b.createdAt ?? '';
      if (ka !== kb) return ka < kb ? 1 : -1;
      return a.id < b.id ? -1 : 1;
    });

  // Theme mirror: light/dark/system (any custom theme id falls back to dark).
  // "system" follows the OS live via prefers-color-scheme. matchMedia is
  // feature-detected (jsdom lacks it; every real webview has it).
  const mq = typeof window.matchMedia === 'function'
    ? window.matchMedia('(prefers-color-scheme: dark)') : null;
  const systemPrefersDark = useSyncExternalStore(
    (cb) => { mq?.addEventListener('change', cb); return () => mq?.removeEventListener('change', cb); },
    () => mq?.matches ?? true,
    () => true, // jsdom/server snapshot: dark
  );
  const themeId = prefs?.preferredTheme ?? 'dark';
  // Site themes with a ported palette render as themselves; everything else
  // falls back to dark (upstream adds themes faster than we port them).
  const THEMED = ['light', 'rwmarkable-dark'] as const;
  // 0.10.7: when the user has no personal theme, adopt the site's scheme from
  // the manifest theme_color (upstream writes getThemeBackgroundColor there).
  const SITE_BG: Record<string, string> = { '#111827': 'rwmarkable-dark' };
  const siteTheme = branding?.themeColor ? SITE_BG[branding.themeColor.toLowerCase()] : undefined;
  // 0.10.8: an explicit in-app choice (Settings → Theme) wins over everything;
  // 'auto' / null restores the mirror chain (site pref → manifest → dark).
  const dataTheme = themeOverride && themeOverride !== 'auto' ? themeOverride
    : (THEMED as readonly string[]).includes(themeId) ? themeId
    : themeId === 'system' ? (systemPrefersDark ? 'dark' : 'light')
    : siteTheme ?? 'dark';

  useEffect(() => {
    refreshAll();
    refreshUpdate();
    // resume prompt (spec §6): unsaved non-recording drafts survive restart
    refreshVoiceDrafts();
    const un = listen('sync-updated', () => refreshAll());
    const uv = listen('voice-updated', () => { refreshAll(); refreshVoiceDrafts(); });
    // Reconnect tap (2026-09-30 offline-voice run): the moment the webview sees
    // the network return, run the transcription retry pass so offline voice
    // notes transcribe in seconds instead of waiting for the next sync tick.
    // The pass emits 'voice-updated', which refreshes drafts + the count chip.
    // WebKitGTK/Android WebView both fire 'online' on OS network changes; jsdom
    // tests dispatch the event manually. A failed tap is silent: the next sync
    // tick retries the same rows anyway.
    // Storm guard (kimi audit 5.1, FIX-NOW): flapping networks deliver rapid
    // 'online' bursts — a 1s debounce coalesces each burst into ONE pass, and
    // voiceRetryInFlightRef keeps overlapping bursts from queueing parallel
    // passes. The guard is checked when the pass would START (after the
    // debounce window), so a burst arriving mid-pass is simply dropped.
    let onlineDebounce: ReturnType<typeof setTimeout> | null = null;
    const onOnline = () => {
      if (onlineDebounce != null) clearTimeout(onlineDebounce);
      onlineDebounce = setTimeout(() => {
        onlineDebounce = null;
        if (voiceRetryInFlightRef.current) return; // next sync tick retries anyway
        voiceRetryInFlightRef.current = true;
        api.voiceRetryPending().catch(() => {}).finally(() => { voiceRetryInFlightRef.current = false; });
      }, 1000);
    };
    window.addEventListener('online', onOnline);
    return () => {
      if (onlineDebounce != null) clearTimeout(onlineDebounce);
      un.then((f) => f()); uv.then((f) => f());
      window.removeEventListener('online', onOnline);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refreshAll, refreshUpdate]);

  // Draft surfacing (field report 2026-09-25): a voice draft created mid-session
  // (e.g. a transcription failed and the modal was closed) must reach the resume
  // prompt without waiting for the next app start. Called on mount, on voice
  // modal close, and on the voice-updated event. In-flight transcriptions are
  // withheld — they surface on a later refresh once completed (or as failed
  // drafts after the startup sweep on restart).
  const refreshVoiceDrafts = () => {
    api.voiceListUnsaved().then((rows) => {
      if (Array.isArray(rows) && rows.length > 0) setResumeRows(rows.filter((r) => r.state !== 'transcribing'));
    }).catch(() => {});
  };

  const startVoiceNote = async () => {
    // unconfigured AI server -> prompt to open Settings (spec §4)
    try {
      const s = await api.getAiSettings();
      if (!s.baseUrl || !s.hasKey) { setShowSettings(true); return; }
    } catch { setShowSettings(true); return; }
    setVoice({ mode: 'new' });
  };

  const noteSaved = (noteId: string) => {
    setVoice(null);
    setContentNonce((n) => n + 1); // retranscribe saves change content under an open editor
    selectNote(noteId);
    refreshAll();
  };

  // Closing a voice modal re-checks for unsaved drafts: a mid-session draft
  // (failed transcription, abandoned recording) surfaces in the resume prompt
  // immediately instead of waiting for the next app start (field report 2026-09-25).
  const closeVoice = () => {
    setVoice(null);
    refreshVoiceDrafts();
  };

  // Audit F2 fix: App-level hotkeys must not fire behind open modals. The
  // empty-deps listener cannot read fresh state — mirror the modal flags per
  // render (the established ref-mirror law), and the handler reads the ref.
  const modalOpen = !!(showSearch || showSettings || showConflicts || voice || resumeRows);
  const modalOpenRef = useRef(modalOpen);
  modalOpenRef.current = modalOpen;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (modalOpenRef.current) return;
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setShowSearch(true);
      }
      // capture hotkey (capture-foundation P1 T2): land on the notes wall and
      // focus the capture input. setListMode is not React state — read it off
      // the store singleton so the empty-deps listener never goes stale.
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === 'j') {
        e.preventDefault();
        useStore.getState().setListMode('notes');
        setQcFocus((n) => n + 1);
      }
      // triage hotkey (P2 T5): the inbox IS the triage surface — selecting the
      // capture zone swaps the wall to TriageView. Store-singleton read keeps
      // the empty-deps listener fresh (same law as the capture hotkey).
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === 'i') {
        e.preventDefault();
        useStore.getState().selectCategory({ type: 'notes', path: '!INBOX' });
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  if (!connection) {
    return (
      <div id="app">
        <SettingsModal mode="onboarding" onClose={() => {}} onConnected={refreshAll} />
        <p>Not connected — open settings to connect your jotty instance.</p>
      </div>
    );
  }

  return (
    <div id="app" data-theme={dataTheme} data-reduce-motion={reduceMotion ? 'true' : undefined} className={drawerOpen ? 'drawer-open' : ''}>
    <header className="topbar">
      <button
        className="menu-btn"
        aria-label="Toggle navigation"
        onClick={() => setDrawerOpen((o) => !o)}
      ><Icon name="menu" size={17}/></button>
      <span className="topbar-title">{title}</span>
    </header>
    {drawerOpen && <div className="drawer-backdrop" onClick={() => setDrawerOpen(false)} />}
    <Sidebar onOpenSettings={() => { setDrawerOpen(false); setShowSettings(true); }} />
    {/* Full swap (v0.27.0): an open editor/view REPLACES the wall — the list unmounts; back-btn returns. */}
    <main className={selectedNoteId || selectedChecklistId ? '' : 'list-only'}>
      {/* quick-capture strip (capture-foundation P1 T2): pinned above the notes
          wall only — a sibling BEFORE the swap ternary, never inside it. */}
      {!selectedNoteId && !selectedChecklistId && listMode === 'notes' && (
        <QuickCapture focusSignal={qcFocus} onSubmit={(text) => useStore.getState().quickCapture(text)} />
      )}
      {selectedNoteId ? (
        <NoteEditor key={`${selectedNoteId}-${contentNonce}`} noteId={selectedNoteId} onRetranscribe={(id) => setVoice({ mode: 'retranscribe', noteId: id })}/>
      ) : selectedChecklistId ? (
        <ChecklistView checklistId={selectedChecklistId}/>
      ) : inboxSelected ? (
        // Triage (P2 T5): the inbox category is NOT a plain list — the wall
        // swaps to the keyboard-first triage surface BEFORE the agenda branch.
        <TriageView notes={inboxNotes} />
      ) : listMode === 'agenda' ? (
        <AgendaView />
      ) : listMode === 'brain' ? (
        <BrainView />
      ) : listMode === 'notes' ? (
        <NoteList notes={visibleNotes} onStartVoiceNote={startVoiceNote} onOpenSettings={() => setShowSettings(true)} />
      ) : (
        <ChecklistList checklists={visibleChecklists} />
      )}
    </main>
      {(selectedNoteId || selectedChecklistId) && (
        <button
          className="back-btn"
          aria-label="Back to list"
          onClick={() => {
            // Return to the section of the entity being closed: calling BOTH
            // select actions made the checklist call win and back always landed
            // on the checklists list (field report 2026-09-21).
            if (selectedNoteId) selectNote(null);
            else selectChecklist(null);
          }}
        ><Icon name="back" size={17}/></button>
      )}
      <SyncBadge onOpenConflicts={() => setShowConflicts(true)} onOpenSettings={() => setShowSettings(true)} />
      {showConflicts && <ConflictDialog onClose={() => setShowConflicts(false)} />}
      {showSearch && (
        <CommandBar
          onClose={() => setShowSearch(false)}
          onSelectNote={(id) => selectNote(id)}
          onSelectChecklist={(id) => selectChecklist(id)}
          onStartVoiceNote={startVoiceNote}
          onOpenSettings={() => setShowSettings(true)}
        />
      )}
      {showSettings && <SettingsModal mode="settings" onClose={() => setShowSettings(false)} />}
      {resumeRows && (
        <div className="modal-backdrop" onClick={() => setResumeRows(null)}>
          <div className="modal" onClick={(e) => e.stopPropagation()}>
            <h2>Unfinished voice note</h2>
            <p>You have a voice recording that was never saved.</p>
            <div className="voice-actions">
              <button className="primary" onClick={() => { setVoice({ mode: 'resume', recording: resumeRows[0] }); setResumeRows(null); }}>Resume review</button>
              <button onClick={async () => {
                for (const r of resumeRows) {
                  try { await api.voiceDeleteRecording(r.id); } catch { /* best-effort */ }
                }
                setResumeRows(null);
              }}>Discard</button>
            </div>
          </div>
        </div>
      )}
      {voice?.mode === 'new' && (
        <VoiceNoteReview mode="new" onClose={closeVoice} onSaved={noteSaved} />
      )}
      {voice?.mode === 'resume' && (
        <VoiceNoteReview mode="resume" recording={voice.recording} onClose={closeVoice} onSaved={noteSaved} />
      )}
      {voice?.mode === 'retranscribe' && (
        <VoiceNoteReview mode="retranscribe" noteId={voice.noteId} onClose={closeVoice} onSaved={noteSaved} />
      )}
      {/* waiting-to-transcribe chip (2026-09-30 offline-voice run): OUTSIDE
          SyncBadge so its fetch failures can never take the sync bar down —
          a SyncBadge child's own effect can only unmount itself, not the
          footer (root cause of the failed 1st implementation attempt). */}
      <VoicePendingBadge onOpenDraft={(recording) => setVoice({ mode: 'resume', recording })} />
      {/* recurrence sweep (task 4): immediate on mount + every 60s, upstream
          scanner parity — a null-rendering effect shell; failures stay silent
          (the next tick and the rust-side sweep seats retry anyway). */}
      <RecurrenceSweepTimer />
      {/* reminder sweep (task 2): immediate on mount + every 60s — posts one
          OS notification per fired reminder behind a permission guard. */}
      <ReminderSweepTimer />
    </div>
  );
}