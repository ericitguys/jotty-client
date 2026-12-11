//! camelCase DTOs for the Tauri command layer (Task 14).
use crate::db::reminders::FiredReminder;
use crate::db::{checklists, items, notes};
use serde::Serialize;

/// One future reminder the android alarm scheduler should arm (CAPTUREPIP #24
/// task 3). The same rows also feed the JNI bridge as JSON (lib.rs android
/// setup → ReminderScheduler.refresh) — camelCase keys are the CONTRACT for
/// the Kotlin SharedPreferences re-arm list ('jotty_next_reminders').
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReminderHintDto {
    pub item_local_id: String,
    pub text: String,
    pub list_title: String,
    pub datetime: String,
}

/// One reminder notification that actually fired (fire = won the claim UPDATE).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FiredReminderDto {
    pub item_local_id: String,
    pub checklist_id: String,
    pub text: String,
    pub list_title: String,
    pub datetime: String,
    pub kanban_family: bool,
    pub server_item_id: Option<String>,
}

impl FiredReminderDto {
    pub fn from_fired(f: FiredReminder) -> Self {
        Self {
            item_local_id: f.item_local_id,
            checklist_id: f.checklist_id,
            text: f.text,
            list_title: f.list_title,
            datetime: f.datetime,
            kanban_family: f.kanban_family,
            server_item_id: f.server_item_id,
        }
    }
}

/// Instance branding (v0.9.0): name + icon data-URL from /api/manifest.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrandingDto {
    pub name: Option<String>,
    pub icon_data_url: Option<String>,
    /// The site's theme background color (#rrggbb) — lets the frontend adopt
    /// the site's scheme even when the user has no personal theme preference.
    pub theme_color: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteDto {
    pub id: String,
    pub title: String,
    pub content: String,
    pub category: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub deleted_at: Option<String>,
    pub dirty: bool,
    pub audio_path: Option<String>,
    pub audio_duration_secs: Option<f64>,
}

impl From<notes::NoteRow> for NoteDto {
    fn from(r: notes::NoteRow) -> Self {
        NoteDto {
            id: r.id,
            title: r.title,
            content: r.content,
            category: r.category,
            created_at: r.created_at,
            updated_at: r.updated_at,
            deleted_at: r.deleted_at,
            dirty: r.dirty,
            audio_path: r.audio_path,
            audio_duration_secs: r.audio_duration_secs,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteTranscribeDto {
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemDto {
    pub local_id: String,
    pub checklist_id: String,
    pub parent_local_id: Option<String>,
    pub text: String,
    pub completed: bool,
    pub position: i64,
    pub dirty: bool,
    pub status: Option<String>,
    pub priority: Option<String>,
    pub target_date: Option<String>,
    pub start_date: Option<String>,
    pub server_item_id: Option<String>,
    pub reminder_datetime: Option<String>,
    pub reminder_notified: Option<bool>,
    pub recurrence: Option<String>,
    // P8 card details (task 2): description text + whole-hour estimate; both
    // arrive NULL for legacy rows (migration v6) and serialize null when clear.
    pub description: Option<String>,
    pub estimated_time: Option<i64>,
    pub children: Vec<ItemDto>,
}

impl From<items::ItemRow> for ItemDto {
    fn from(r: items::ItemRow) -> Self {
        ItemDto {
            local_id: r.local_id,
            checklist_id: r.checklist_id,
            parent_local_id: r.parent_id,
            text: r.text,
            completed: r.completed,
            position: r.position,
            dirty: r.dirty,
            status: r.status,
            priority: r.priority,
            target_date: r.target_date,
            start_date: r.start_date,
            server_item_id: r.server_item_id,
            reminder_datetime: r.reminder_datetime,
            reminder_notified: r.reminder_notified,
            recurrence: r.recurrence.clone(),
            description: r.description,
            estimated_time: r.estimated_time,
            children: Vec::new(),
        }
    }
}

/// One agenda row (appointments Task 4): a dated item joined with its list —
/// the flat cross-list feed AgendaView groups into Overdue/Today/Tomorrow/
/// Next 7d/Later. camelCase for the frontend (mirrors ItemDto's field casing).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgendaEntryDto {
    pub checklist_id: String,
    pub checklist_title: String,
    pub item_local_id: String,
    pub text: String,
    pub completed: bool,
    pub start_date: Option<String>,
    pub target_date: Option<String>,
    pub reminder_datetime: Option<String>,
    pub reminder_notified: Option<bool>,
    pub status: Option<String>,
    pub position: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChecklistDto {
    pub id: String,
    pub title: String,
    pub category: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub deleted_at: Option<String>,
    pub dirty: bool,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub list_type: String,
    #[serde(default)]
    pub items: Vec<ItemDto>,
    // tier A task 3: list-row metadata rides the catalog wire (list_checklists
    // only); defaults keep any partial-path construction honest at 0/0.
    #[serde(default)]
    pub item_count: i64,
    #[serde(default)]
    pub done_count: i64,
}

impl From<checklists::ChecklistRow> for ChecklistDto {
    fn from(r: checklists::ChecklistRow) -> Self {
        ChecklistDto {
            id: r.id,
            title: r.title,
            category: r.category,
            created_at: r.created_at,
            updated_at: r.updated_at,
            deleted_at: r.deleted_at,
            dirty: r.dirty,
            completed: false,
            list_type: r.list_type,
            items: Vec::new(),
            item_count: 0,
            done_count: 0,
        }
    }
}

/// Kanban column (Task 3): one board_statuses cache row or one server status,
/// serialized camelCase (`autoComplete`) for the frontend board renderer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardStatusDto {
    pub id: String,
    pub label: String,
    pub color: Option<String>,
    pub order: i64,
    pub auto_complete: bool,
}

impl From<crate::db::board::BoardStatusRow> for BoardStatusDto {
    fn from(r: crate::db::board::BoardStatusRow) -> Self {
        BoardStatusDto { id: r.status_id, label: r.label, color: r.color, order: r.sort_order, auto_complete: r.auto_complete }
    }
}

impl From<crate::jotty::models::ServerStatus> for BoardStatusDto {
    fn from(s: crate::jotty::models::ServerStatus) -> Self {
        BoardStatusDto { id: s.id, label: s.label, color: s.color, order: s.order, auto_complete: s.auto_complete }
    }
}

/// A board's columns: cache rows when cached, site defaults when not (spec §6).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardDto {
    pub checklist_id: String,
    pub statuses: Vec<BoardStatusDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectInfo {
    pub instance_url: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryNodeDto {
    pub name: String,
    pub path: String,
    pub count: i64,
    pub level: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoriesDto {
    pub notes: Vec<CategoryNodeDto>,
    pub checklists: Vec<CategoryNodeDto>,
}

impl From<crate::jotty::models::Categories> for CategoriesDto {
    fn from(c: crate::jotty::models::Categories) -> Self {
        let map = |v: Vec<crate::jotty::models::CategoryNode>| {
            v.into_iter()
                .map(|n| CategoryNodeDto { name: n.name, path: n.path, count: n.count, level: n.level })
                .collect()
        };
        CategoriesDto { notes: map(c.notes), checklists: map(c.checklists) }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteHit {
    pub id: String,
    pub title: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListHit {
    pub id: String,
    pub title: String,
    pub item_text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResultsDto {
    pub notes: Vec<NoteHit>,
    pub checklists: Vec<ListHit>,
}

// trigger_sync's report: the verbatim `sync::do_sync` (Task 13 transplant) returns ()
// and reports via the "sync-updated" event; the UI ignores this command's payload
// (plan line 3629: `invoke<unknown>('trigger_sync')`), so the DTO mirrors the
// post-sync outbox snapshot instead of fabricating push/pull stats.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReportDto {
    pub pending: i64,
    pub conflicts: i64,
    pub last_sync_at: Option<String>,
    // T3: per-board kanban reminder enrichment failures. The verbatim do_sync
    // reports the real count via the "sync-updated" event; this command-payload
    // mirror reports 0 (the outbox snapshot it reflects carries no pull stats).
    pub enrichment_errors: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictDto {
    pub seq: i64,
    pub entity: String,
    pub entity_id: String,
    pub op_type: String,
    pub last_error: Option<String>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDto {
    pub instance_url: Option<String>,
    pub sync_interval_minutes: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDivergenceDto {
    pub id: i64,
    pub created_at: String,
    pub entity: String,
    pub entity_id: String,
    pub detail: Option<String>,
}

impl From<crate::db::sync_journal::DivergenceRow> for SyncDivergenceDto {
    fn from(r: crate::db::sync_journal::DivergenceRow) -> Self {
        SyncDivergenceDto {
            id: r.id,
            created_at: r.created_at,
            entity: r.entity,
            entity_id: r.entity_id,
            detail: r.detail,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncJournalEntryDto {
    pub id: i64,
    pub created_at: String,
    pub kind: String,
    pub entity: String,
    pub entity_id: String,
    pub detail: Option<String>,
}

impl From<crate::db::sync_journal::JournalRow> for SyncJournalEntryDto {
    fn from(r: crate::db::sync_journal::JournalRow) -> Self {
        SyncJournalEntryDto {
            id: r.id,
            created_at: r.created_at,
            kind: r.kind,
            entity: r.entity,
            entity_id: r.entity_id,
            detail: r.detail,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatusDto {
    pub pending: i64,
    pub last_sync_at: Option<String>,
    pub syncing: bool,
    // most recent outbox failure (pending or conflict rows), None when clean —
    // surfaced in the badge so "sync now does nothing" becomes "sync failed: <why>"
    pub last_error: Option<String>,
    // audit 4.2: pull-side failures that never enter the outbox queue now surface
    // in the badge via a dedicated sync_state key.
    pub last_pull_error: Option<String>,
    // L5: number of open sync divergences awaiting user repair.
    pub divergences: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceRecordingDto {
    pub id: String,
    pub path: String,
    pub duration_secs: f64,
    pub raw_transcript: Option<String>,
    pub tidied_transcript: Option<String>,
    pub state: String,
    pub last_error: Option<String>,
    pub created_at: String,
}

impl From<crate::db::voice::VoiceRecordingRow> for VoiceRecordingDto {
    fn from(r: crate::db::voice::VoiceRecordingRow) -> Self {
        VoiceRecordingDto {
            id: r.id,
            path: r.path,
            duration_secs: r.duration_secs,
            raw_transcript: r.raw_transcript,
            tidied_transcript: r.tidied_transcript,
            state: r.state,
            last_error: r.last_error,
            created_at: r.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TidyDto {
    pub tidied: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiSettingsDto {
    pub base_url: String,
    pub model: String,
    pub language_hint: String,
    pub api_path_suffix: String,
    pub has_key: bool,
}

/// One LLM-extracted appointment draft (voice → appointment, Task 8): nullable
/// fields — a null title means "no appointment in the transcript". Mirrors
/// voice_ai::AppointmentDraft; the TS contract lives in src/api/types.ts.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppointmentDraftDto {
    pub title: Option<String>,
    pub date: Option<String>,
    pub time: Option<String>,
}

impl From<crate::voice_ai::AppointmentDraft> for AppointmentDraftDto {
    fn from(d: crate::voice_ai::AppointmentDraft) -> Self {
        AppointmentDraftDto { title: d.title, date: d.date, time: d.time }
    }
}

/// Report of the on-demand transcription retry pass (voice_retry_pending):
/// mirrors voice_ai::RetryStats (internal struct) for the wire — the same
/// shape the sync-hook glue logs after every successful sync. TS contract in
/// src/api/types.ts (VoiceRetryStatsDto).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceRetryStatsDto {
    pub staging_retried: usize,
    pub staging_succeeded: usize,
    pub notes_filled: usize,
}

impl From<crate::voice_ai::RetryStats> for VoiceRetryStatsDto {
    fn from(s: crate::voice_ai::RetryStats) -> Self {
        VoiceRetryStatsDto {
            staging_retried: s.staging_retried,
            staging_succeeded: s.staging_succeeded,
            notes_filled: s.notes_filled,
        }
    }
}

// ---- AI-augmented triage (P3 Task 1) -------------------------------------
// One suggestion per input note (advisory; the route literal was validated
// Rust-side). TS contract: src/api/types.ts TriageSuggestionDto.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TriageSuggestionDto {
    pub note_id: String,
    pub route: String,
    pub suggested_board: Option<String>,
    pub suggested_title: Option<String>,
    pub suggested_tags: Vec<String>,
    pub confidence: f64,
}

impl From<crate::triage_ai::TriageSuggestion> for TriageSuggestionDto {
    fn from(s: crate::triage_ai::TriageSuggestion) -> Self {
        TriageSuggestionDto {
            note_id: s.note_id,
            route: s.route,
            suggested_board: s.suggested_board,
            suggested_title: s.suggested_title,
            suggested_tags: s.suggested_tags,
            confidence: s.confidence,
        }
    }
}

// Confidence-threshold setting (kv TEXT storage, facts §18); the wire key is
// camelCase 'confidenceThreshold'.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TriageSettingsDto {
    pub confidence_threshold: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triage_suggestion_dto_wire_keys_are_camelcase() {
        let dto = TriageSuggestionDto {
            note_id: "n1".into(),
            route: "TODO".into(),
            suggested_board: Some("Maintenance".into()),
            suggested_title: None,
            suggested_tags: vec!["todo".into()],
            confidence: 0.8,
        };
        let v = serde_json::to_value(&dto).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["confidence", "noteId", "route", "suggestedBoard", "suggestedTags", "suggestedTitle"],
            "wire key SET pinned for the TS bindings (serde_json emits sorted; order is not the contract)"
        );
        assert_eq!(v["noteId"], "n1");
        assert_eq!(v["suggestedBoard"], "Maintenance");
        let s = serde_json::to_value(&TriageSettingsDto { confidence_threshold: 0.7 }).unwrap();
        assert_eq!(s.as_object().unwrap().keys().map(|k| k.as_str()).collect::<Vec<_>>(), vec!["confidenceThreshold"]);
    }
    use crate::db::items::ItemRow;

    #[test]
    fn item_dto_carries_appointment_fields() {
        let row = ItemRow {
            local_id: "l1".into(),
            checklist_id: "c1".into(),
            parent_id: None,
            text: "Dentist".into(),
            completed: false,
            position: 0,
            server_path: Some("0".into()),
            dirty: false,
            status: None,
            priority: None,
            target_date: Some("2026-10-01".into()),
            start_date: Some("2026-10-01".into()),
            server_item_id: Some("srv-1".into()),
            reminder_datetime: Some("2026-10-01T09:00:00.000Z".into()),
            reminder_notified: Some(true),
            recurrence: None,
            description: None,
            estimated_time: None,
            server_shadow: None,
            dirty_epoch: 0,
        };
        let dto = ItemDto::from(row);
        assert_eq!(dto.start_date.as_deref(), Some("2026-10-01"));
        assert_eq!(dto.server_item_id.as_deref(), Some("srv-1"));
        assert_eq!(dto.reminder_datetime.as_deref(), Some("2026-10-01T09:00:00.000Z"));
        assert_eq!(dto.reminder_notified, Some(true));
        let v = serde_json::to_value(&dto).unwrap();
        assert_eq!(v["startDate"], "2026-10-01");
        assert_eq!(v["serverItemId"], "srv-1");
        assert_eq!(v["reminderDatetime"], "2026-10-01T09:00:00.000Z");
        assert_eq!(v["reminderNotified"], true);
    }

    #[test]
    fn item_dto_carries_recurrence_json() {
        use crate::db::items::ItemRow;
        let row = ItemRow {
            local_id: "i1".into(),
            checklist_id: "l1".into(),
            parent_id: None,
            text: "T".into(),
            completed: false,
            position: 0,
            server_path: None,
            dirty: false,
            status: None,
            priority: None,
            target_date: None,
            start_date: None,
            server_item_id: None,
            reminder_datetime: None,
            reminder_notified: None,
            recurrence: Some("{\"rrule\":\"FREQ=WEEKLY;INTERVAL=1\"}".into()),
            description: None,
            estimated_time: None,
            server_shadow: None,
            dirty_epoch: 0,
        };
        let dto: ItemDto = row.clone().into();
        let v = serde_json::to_value(&dto).unwrap();
        assert_eq!(v["recurrence"], "{\"rrule\":\"FREQ=WEEKLY;INTERVAL=1\"}");
        let mut row2 = row;
        row2.recurrence = None;
        let v2 = serde_json::to_value(&Into::<ItemDto>::into(row2)).unwrap();
        assert!(v2.get("recurrence").is_none() || v2["recurrence"].is_null());
    }

    #[test]
    fn item_dto_carries_details_fields() {
        // P8 task 2: the TS contract (src/api/types.ts) mirrors these two
        // fields exactly — description (text|null) + estimatedTime (integer
        // hours; serde camelCase; null = cleared).
        use crate::db::items::ItemRow;
        let row = ItemRow {
            local_id: "i2".into(),
            checklist_id: "l1".into(),
            parent_id: None,
            text: "T".into(),
            completed: false,
            position: 1,
            server_path: Some("1".into()),
            dirty: false,
            status: None,
            priority: Some("low".into()),
            target_date: None,
            start_date: None,
            server_item_id: None,
            reminder_datetime: None,
            reminder_notified: None,
            recurrence: None,
            description: Some("hello".into()),
            estimated_time: Some(2),
            server_shadow: None,
            dirty_epoch: 0,
        };
        let dto = ItemDto::from(row.clone());
        assert_eq!(dto.description.as_deref(), Some("hello"));
        assert_eq!(dto.estimated_time, Some(2));
        let v = serde_json::to_value(&dto).unwrap();
        assert_eq!(v["description"], "hello");
        assert_eq!(v["estimatedTime"], serde_json::json!(2), "wire key estimatedTime (camelCase), INTEGER hours");
        // a cleared card keeps both fields null on the wire (key always present)
        let mut row2 = row;
        row2.local_id = "i3".into();
        row2.description = None;
        row2.estimated_time = None;
        let v2 = serde_json::to_value(&Into::<ItemDto>::into(row2)).unwrap();
        assert!(v2["description"].is_null());
        assert!(v2["estimatedTime"].is_null());
    }

    #[test]
    fn sync_status_dto_serializes_last_pull_error_camel_case() {
        let dto = SyncStatusDto {
            pending: 0,
            last_sync_at: Some("2026-10-10T12:00:00Z".into()),
            syncing: false,
            last_error: None,
            last_pull_error: Some("pull endpoint returned 500".into()),
            divergences: 0,
        };
        let v = serde_json::to_value(&dto).unwrap();
        assert_eq!(v["lastPullError"], "pull endpoint returned 500");
        assert!(v.get("last_pull_error").is_none(), "snake_case key must not leak");
        assert_eq!(v["divergences"], 0, "camelCase divergences key");
        let empty = SyncStatusDto {
            pending: 0,
            last_sync_at: None,
            syncing: false,
            last_error: None,
            last_pull_error: None,
            divergences: 0,
        };
        let v2 = serde_json::to_value(&empty).unwrap();
        assert!(v2["lastPullError"].is_null());
    }
}

