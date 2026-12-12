import { invoke, convertFileSrc } from '@tauri-apps/api/core';
import type * as T from './types';

export interface BrainNodeWire {
  id: string;
  kind: string;
  title: string;
  category?: string | null;
  owner?: string | null;
  links: number;
  distance?: number | null;
  tags?: string[] | null;
}

export interface BrainEdgeWire {
  source: string;
  target: string;
  kind: string;
  weight?: number | null;
}

export interface BrainFetchResult {
  graph: {
    status: string;
    focus: string | null;
    nodes: BrainNodeWire[];
    edges: BrainEdgeWire[];
    total: number;
    truncated: boolean;
  };
  fetchedAt: string;
  fromCache: boolean;
  stale: boolean;
}

export const getConnection = () => invoke<T.ConnectInfo | null>('get_connection');
export const listNotes = () => invoke<T.NoteDto[]>('list_notes');
export const getNote = (id: string) => invoke<T.NoteDto>('get_note', { id });
export const createNote = (title: string, category: string) => invoke<T.NoteDto>('create_note', { title, category });
// Atomic capture (capture-foundation P1 T2): entropy-titled !INBOX note, Rust-side.
export const quickCapture = (text: string) => invoke<T.NoteDto>('quick_capture', { text });
export const updateNote = (id: string, title: string, content: string, category: string) => invoke<T.NoteDto>('update_note', { id, title, content, category });
// Editor paths use the stamp-checked variant: the durable layer DROPS a flush
// whose expected stamp no longer matches (a retranscribe/delete/another client
// wrote under it) instead of overwriting what landed (leaf-E HIGH fix).
export const updateNoteChecked = (id: string, title: string, content: string, category: string, expectedUpdatedAt: string | null) =>
  invoke<T.NoteUpdateOutcome>('update_note_checked', { id, title, content, category, expectedUpdatedAt });
export const deleteNote = (id: string) => invoke<void>('delete_note', { id });
// Triage promote (2026-10-07-triage-view-p2 Task 2 command): ONE Rust tx
// inserts the board card AND moves the note to PROCESSED with a provenance
// line; both outbox ops replay together. Invoke keys mirror the Rust command
// params exactly (note_id/board_id/card_text/new_title → camelCase).
export const promoteNoteToBoard = (noteId: string, boardId: string, cardText: string, newTitle: string) =>
  invoke<T.NoteDto>('promote_note_to_board', { noteId, boardId, cardText, newTitle });
export const listChecklists = () => invoke<T.ChecklistDto[]>('list_checklists');
export const getChecklist = (id: string) => invoke<T.ChecklistDto>('get_checklist', { id });
export const createChecklist = (title: string, category: string) => invoke<T.ChecklistDto>('create_checklist', { title, category });
export const updateChecklist = (id: string, title: string, category: string) => invoke<T.ChecklistDto>('update_checklist', { id, title, category });
export const deleteChecklist = (id: string) => invoke<void>('delete_checklist', { id });
// Optional targetDate: key sent ONLY when provided (kanban add form) — call
// sites without it keep the exact 4-key invoke shape (byte-frozen fences).
export const addItem = (checklistId: string, text: string, parentLocalId: string | null, status: string | null, targetDate?: string | null) => {
  const args: Record<string, unknown> = { checklistId, text, parentLocalId, status };
  if (targetDate) args.targetDate = targetDate;
  return invoke<T.ItemDto>('add_item', args);
};
export const setItemText = (checklistId: string, itemLocalId: string, text: string) => invoke<void>('set_item_text', { checklistId, itemLocalId, text });
export const setItemChecked = (checklistId: string, itemLocalId: string, checked: boolean) => invoke<void>('set_item_checked', { checklistId, itemLocalId, checked });
export const setItemStatus = (checklistId: string, itemLocalId: string, status: string) => invoke<void>('set_item_status', { checklistId, itemLocalId, status });
// Set/clear a kanban card's target date (appointments): null clears server-side.
// Optional startDate follows addItem's targetDate precedent (client.ts add_item):
// the key is added ONLY when provided (`!== undefined`, so an explicit null IS
// forwarded — the command layer's Option<String> collapses absent vs null; only
// the replayed op payload distinguishes them). 3-arg call sites keep the exact
// 3-key invoke shape (KanbanBoard fences assert it with deep equality).
export const setItemTargetDate = (checklistId: string, itemLocalId: string, targetDate: string | null, startDate?: string | null) => {
  const args: Record<string, unknown> = { checklistId, itemLocalId, targetDate };
  if (startDate !== undefined) args.startDate = startDate;
  return invoke<void>('set_item_target_date', args);
};
// Set/clear a kanban card's reminder (appointments T3): datetime null clears
// server-side. Invoke keys mirror the Rust command params exactly
// (checklist_id/item_local_id/datetime -> camelCase; NOT reminderDatetime).
export const setItemReminder = (checklistId: string, itemLocalId: string, datetime: string | null) => invoke<void>('set_item_reminder', { checklistId, itemLocalId, datetime });
// P8 card details (task 2): description / whole-hour estimate / priority
// setters — null clears server-side (the queued op payload keeps the key with
// a null value; the push arm PATCHes {"<field>": null}). Invoke keys mirror
// the Rust command params exactly (checklist_id/item_local_id/estimated_time
// -> camelCase; NOT e.g. hours), following setItemTargetDate's arg-casing law.
export const setDescription = (checklistId: string, itemLocalId: string, description: string | null) =>
  invoke<void>('set_item_description', { checklistId, itemLocalId, description });
export const setEstimatedTime = (checklistId: string, itemLocalId: string, estimatedTime: number | null) =>
  invoke<void>('set_item_est_time', { checklistId, itemLocalId, estimatedTime });
export const setPriority = (checklistId: string, itemLocalId: string, priority: 'critical' | 'high' | 'medium' | 'low' | 'none' | null) =>
  invoke<void>('set_item_priority', { checklistId, itemLocalId, priority });
// P9 board columns: thin async wrappers; null = key absent for optional fields.
// addBoardColumn color null -> no color key; updateBoardColumn's label/color/autoComplete
// are tri-state (null = leave untouched, false is a real toggle value).
export const addBoardColumn = (checklistId: string, label: string, color: string | null) =>
  invoke<void>('add_board_column', { checklistId, label, color });
export const updateBoardColumn = (checklistId: string, statusId: string, label: string | null, color: string | null, autoComplete: boolean | null) =>
  invoke<void>('update_board_column', { checklistId, statusId, label, color, autoComplete });
export const deleteBoardColumn = (checklistId: string, statusId: string) =>
  invoke<void>('delete_board_column', { checklistId, statusId });
export const moveBoardColumn = (checklistId: string, statusId: string, direction: 'up' | 'down') =>
  invoke<void>('move_board_column', { checklistId, statusId, direction });
// Client-side card recurrence (task 4): preset is one of the rust engine's
// Preset::key literals ('daily'|'weekly'|'biweekly'|'monthly'|'yearly') or
// null to clear. Invoke keys mirror the Rust command params exactly
// (checklist_id/item_local_id/preset -> camelCase). LOCAL-ONLY: writes the
// device-local recurrence column, never an outbox op.
export const setItemRecurrence = (checklistId: string, itemLocalId: string, preset: string | null) =>
  invoke<void>('set_item_recurrence', { checklistId, itemLocalId, preset });
// jotty-rec 1.30.0 round-trip: write the recurrence to the SERVER (PATCH/PUT)
// and mirror the server-echoed rule (stamped serverNextDue) onto the local
// row. rule = the raw RRULE string ('FREQ=...') or null to clear. Requires a
// live connection; the LOCAL authoring command stays for offline use.
export const setItemRecurrenceRemote = (checklistId: string, itemLocalId: string, rule: string | null) =>
  invoke<void>('set_item_recurrence_remote', { checklistId, itemLocalId, rule });
// Frontend sweep trigger (task 4): rolls every due recurring card; returns the
// rolled top-level count. RecurrenceSweepTimer rides it (immediate + 60s).
export const sweepRecurrence = () => invoke<number>('sweep_recurrence');
// Reminder sweep (task 2): marks due reminders + returns each fired row (camelCase DTOs);
// ReminderSweepTimer posts one OS notification per entry from it.
export const fireReminders = () => invoke<T.FiredReminderDto[]>('fire_reminders');
// Appointments agenda: one entry per dated item across synced lists (pure
// local read; the UI groups by date).
export const listAgenda = () => invoke<T.AgendaEntry[]>('list_agenda');
export const getBoardColumns = (checklistId: string) => invoke<T.BoardDto>('get_board_columns', { checklistId });
export const fetchTaskBoard = (checklistId: string) => invoke<T.BoardDto>('fetch_task_board', { checklistId });
export const createBoard = (title: string, category: string) => invoke<T.ChecklistDto>('create_task_board', { title, category });
export const deleteItem = (checklistId: string, itemLocalId: string) => invoke<void>('delete_item', { checklistId, itemLocalId });
export const reorderItems = (checklistId: string, orderedTopLevelIds: string[]) => invoke<void>('reorder_items', { checklistId, orderedTopLevelIds });
export const listCategories = () => invoke<T.CategoriesDto>('list_categories');
export const search = (query: string) => invoke<T.SearchResultsDto>('search', { query });
export const triggerSync = () => invoke<unknown>('trigger_sync');
export const syncStatus = () => invoke<T.SyncStatusDto>('sync_status');
export const listConflicts = () => invoke<T.ConflictDto[]>('list_conflicts');
export const resolveConflict = (seq: number, keep: 'mine' | 'server') => invoke<void>('resolve_conflict', { seq, keep });
export const listSyncDivergences = () => invoke<T.SyncDivergenceDto[]>('list_sync_divergences');
export const listSyncJournal = () => invoke<T.SyncJournalEntryDto[]>('list_sync_journal');
export const resolveSyncDivergence = (id: number, keep: boolean) => invoke<void>('resolve_sync_divergence', { id, keep });
export const connectInstance = (url: string, apiKey: string) => invoke<T.ConnectInfo>('connect_instance', { url, apiKey });
export const disconnectInstance = () => invoke<void>('disconnect_instance');
export const getSettings = () => invoke<{ instanceUrl: string | null; syncIntervalMinutes: number }>('get_settings');
export const setSyncInterval = (minutes: number) => invoke<void>('set_sync_interval', { minutes });
export const checkUpdate = () => invoke<T.UpdateInfo>('check_update');
export const downloadUpdate = (url: string) => invoke<string>('download_update', { url });
export const installUpdate = (path: string) => invoke<void>('install_update', { path });
// Android guided update: hand the APK URL to the system browser/Download
// Manager; the user installs via the system prompt (no silent self-install).
export const openUpdateUrl = (url: string) => invoke<void>('open_update_url', { url });
export const restartApp = () => invoke<void>('restart_app');
export const getPrefs = () => invoke<T.UserPrefs>('get_prefs');
export const getBranding = () => invoke<T.Branding>('get_branding');

export const brandingDesktopStatus = () =>
  invoke<{ supported: boolean; active: boolean }>('branding_desktop_status');
export const brandingDesktopApply = (name: string | null, iconDataUrl: string | null) =>
  invoke<string>('branding_desktop_apply', { name, iconDataUrl });
export const brandingDesktopRemove = () => invoke<void>('branding_desktop_remove');
export const voiceStartRecording = () => invoke<T.VoiceRecordingDto>('voice_start_recording');
export const voiceStopRecording = () => invoke<T.VoiceRecordingDto>('voice_stop_recording');
export const voiceTranscribe = (recordingId: string) => invoke<T.VoiceRecordingDto>('voice_transcribe', { recordingId });
export const voiceTidy = (recordingId: string | null, raw: string) => invoke<{ tidied: string }>('voice_tidy', { recordingId, raw });
export const voiceDeleteRecording = (recordingId: string) => invoke<void>('voice_delete_recording', { recordingId });
export const voiceSaveNote = (recordingId: string, title: string, category: string, useTidied: boolean, contentOverride: string | null) =>
  invoke<T.NoteDto>('voice_save_note', { recordingId, title, category, useTidied, contentOverride });
export const voiceExtractTasks = (text: string) => invoke<string[]>('voice_extract_tasks', { text });
// Voice → appointment (appointments Task 8): ONE draft or null when the model
// reports no appointment in the transcript.
export const voiceExtractAppointment = (text: string) =>
  invoke<T.AppointmentDraftDto | null>('voice_extract_appointment', { text });
export const voiceListUnsaved = () => invoke<T.VoiceRecordingDto[]>('voice_list_unsaved');
export const voiceTranscribeNote = (noteId: string) => invoke<{ text: string }>('voice_transcribe_note', { noteId });
export const voiceDeleteNoteAudio = (noteId: string) => invoke<T.NoteDto>('voice_delete_note_audio', { noteId });
// On-demand retry pass + waiting-to-transcribe badge (2026-09-30 offline voice):
// the reconnect tap and the count chip both ride these.
export const voiceRetryPending = () => invoke<T.VoiceRetryStatsDto>('voice_retry_pending');
export const voicePendingTranscriptions = () => invoke<number>('voice_get_pending_transcriptions');
export const aiGetModels = () => invoke<string[]>('ai_get_models');
export const getAiSettings = () => invoke<T.AiSettingsDto>('get_ai_settings');
export const setAiSettings = (baseUrl: string | null, model: string | null, languageHint: string | null, apiKey: string | null) =>
  invoke<T.AiSettingsDto>('set_ai_settings', { baseUrl, model, languageHint, apiKey });
// AI triage suggestions (P3 Task 2 → Task 1 commands; wire contract pinned in
// task-1-report.md — command names + arg keys noteIds/tag + camelCase DTOs).
export const triageSuggest = (noteIds: string[]) =>
  invoke<T.TriageSuggestionDto[]>('triage_suggest', { noteIds });
export const getTriageSettings = () => invoke<T.TriageSettings>('get_triage_settings');
export const setTriageSettings = (confidenceThreshold: number) =>
  invoke<T.TriageSettings>('set_triage_settings', { confidenceThreshold });
export const getTriageTagVocab = () => invoke<string[]>('triage_tag_vocab');
export const addTriageTag = (tag: string) => invoke<string[]>('triage_tag_vocab_add', { tag });
// BrainView link-map fetch (P2). The Rust command already implements the
// cache-vs-live matrix; the frontend only renders what arrives.
export const brainFetch = async (q: { focus: string | null; depth: number; limit: number; suggestions: boolean }): Promise<BrainFetchResult> => {
  const d = Math.trunc(q.depth);
  const l = Math.trunc(q.limit);
  if (!Number.isSafeInteger(d) || d < 1 || d > 3 || !Number.isSafeInteger(l) || l < 1 || l > 200) {
    throw new Error('brain query bounds: depth 1..3, limit 1..200');
  }
  return invoke<BrainFetchResult>('brain_fetch', {
    query: { focus: q.focus, depth: d, limit: l, suggestions: q.suggestions },
  });
};

// Tauri asset-protocol URL for a local audio file; the try/catch keeps jsdom
// tests honest (no __TAURI_INTERNALS__ there) — audioSrc falls back to the
// raw path, which component tests assert on.
export const audioSrc = (path: string): string => {
  try { return convertFileSrc(path); } catch { return path; }
};

// Microphone permission (Android runtime prompt): the Rust recorder (cpal/
// AAudio) cannot request RECORD_AUDIO itself, but wry's WebChromeClient maps a
// webview AUDIO_CAPTURE request onto the native RECORD_AUDIO +
// MODIFY_AUDIO_SETTINGS dialog. So: a one-shot getUserMedia({audio:true}) fires
// the system prompt (first run) and resolves once granted; tracks are stopped
// immediately — nothing is captured here, this only unlocks the permission.
// ANDROID-ONLY (v0.21.4, Fedora field report): on desktop the webview's
// getUserMedia is answered by WebKitGTK's portal path — when that denies (or
// the portal is misconfigured), it throws NotAllowedError and we HARD-GATED
// the native recorder behind an "allow mic in Android settings" message, even
// though desktop recording never touches the webview at all (native cpal with
// its own device errors). Desktop now skips the primer entirely and lets the
// Rust recorder surface real device errors.
const isAndroid = (): boolean =>
  navigator.userAgent.includes('Android');

export const ensureMicPermission = async (): Promise<void> => {
  if (!isAndroid()) return;
  const md = navigator.mediaDevices as MediaDevices | undefined;
  if (!md?.getUserMedia) return; // ancient webview: let the recorder surface any error
  let stream: MediaStream | null = null;
  try {
    stream = await md.getUserMedia({ audio: true });
  } catch (e) {
    const name = (e as { name?: string })?.name ?? '';
    throw new Error(
      name === 'NotAllowedError' || name === 'SecurityError'
        ? 'Microphone access denied — allow mic permission for jotty in Android settings, then retry.'
        : `Microphone unavailable: ${String(e)}`,
    );
  }
  for (const t of stream.getTracks()) t.stop();
};
