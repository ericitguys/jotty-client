//! Android alarm bridge (CAPTUREPIP #24 task 3): Rust side of the ONE JNI
//! handoff between the reminder engine and the Kotlin scheduler. Compiles on
//! android only; desktop never sees this module (lib.rs cfg-gates the call).
//!
//! Shape (controller ruling): NO DB access anywhere in Kotlin. This side
//! queries `db::reminders::next_unserved_reminders` on the AppState
//! connection, serializes camelCase ReminderHintDto JSON, and invokes
//! `page.jotty.desktop.ReminderScheduler.refresh(Context, String)` via the
//! wry main-pipe dispatch (runs the closure on the activity thread). The
//! Kotlin scheduler arms the exact alarms and writes the SharedPreferences
//! re-arm list the boot receiver reads.
//!
//! Threading: the db lock is taken BEFORE dispatch, so no lock is ever held
//! across a JNI hop; the dispatch closure only touches JNI.

#[cfg(target_os = "android")]
pub(crate) fn arm_scheduler_from_db(handle: tauri::AppHandle) {
    use tauri::Manager;

    // 1. Snapshot the hints on this thread (tokio lock, short). AppState was
    //    managed immediately above (lib.rs setup) — .state() here is safe; a
    //    panic would surface loudly rather than silently skipping the arm.
    let state = handle.state::<crate::state::AppState>();
    let hints: Vec<crate::commands::dto::ReminderHintDto> = {
        let conn = state.db.blocking_lock();
        match crate::db::reminders::next_unserved_reminders(&conn, chrono::Utc::now(), 2) {
            Ok(hints) => hints
                .into_iter()
                .map(|h| crate::commands::dto::ReminderHintDto {
                    item_local_id: h.item_local_id,
                    text: h.text,
                    list_title: h.list_title,
                    datetime: h.datetime,
                })
                .collect(),
            Err(e) => {
                crate::diag::trace(&format!("alarm-bridge: query failed (alarms unchanged): {e}"));
                return;
            }
        }
    };
    let json = match serde_json::to_string(&hints) {
        Ok(j) => j,
        Err(e) => {
            crate::diag::trace(&format!("alarm-bridge: serialize failed: {e}"));
            return;
        }
    };
    crate::diag::trace(&format!("alarm-bridge: dispatching refresh with {}", hints.len()));

    // 2. Hand the JSON to Kotlin on the activity thread. Call the STATIC
    //    method page.jotty.desktop.ReminderScheduler.refresh(context, json).
    tauri::wry::prelude::dispatch(move |env: &mut jni::JNIEnv,
                                        activity: &jni::objects::JObject,
                                        _webview: &jni::objects::JObject| {
        refresh_over_jni(env, activity, &json);
    });
}

#[cfg(target_os = "android")]
fn refresh_over_jni(env: &mut jni::JNIEnv, activity: &jni::objects::JObject, json: &str) {
    use jni::objects::JValue;
    // The activity IS a valid Context (MainActivity extends WryActivity).
    let class = match env.find_class("page/jotty/desktop/ReminderScheduler") {
        Ok(c) => c,
        Err(e) => {
            crate::diag::trace(&format!("alarm-bridge: find_class failed: {e}"));
            return;
        }
    };
    let jjson = match env.new_string(json) {
        Ok(s) => s,
        Err(e) => {
            crate::diag::trace(&format!("alarm-bridge: new_string failed: {e}"));
            return;
        }
    };
    let r = env.call_static_method(
        class,
        "refresh",
        "(Landroid/content/Context;Ljava/lang/String;)V",
        &[JValue::Object(activity), JValue::Object(&jjson)],
    );
    if let Err(e) = r {
        crate::diag::trace(&format!("alarm-bridge: ReminderScheduler.refresh failed: {e}"));
    } else {
        crate::diag::trace("alarm-bridge: refresh ok");
    }
}
