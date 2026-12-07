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
    // v0.35.1 diag-trace lesson: JNIEnv::find_class from inside the wry
    // dispatch closure resolves via the CALLER-T Thread context class
    // loader, which cannot see APK app classes (page.jotty.desktop.*) —
    // find_class("page/jotty/desktop/ReminderScheduler") throws
    // NoClassDefFoundError, and the pending exception (if not cleared)
    // propagates on return and kills the app on the main thread. Instead:
    // getClass().getClassLoader().loadClass(...) on the ACTIVITY object,
    // which uses the app's PathClassLoader and always finds app classes.
    let class_name = env
        .new_string("page.jotty.desktop.ReminderScheduler")
        .map_err(|e| crate::diag::trace(&format!("alarm-bridge: new_string(class) failed: {e}")));
    let class_name = match class_name {
        Ok(s) => s,
        // audit 2026-12-07: a failed new_string leaves a PENDING JVM exception
        // (e.g. OOM) — returning without clearing it insta-closed the app in
        // the 0.35.0 class of leaks. Clear before every JNI error return.
        Err(_) => { let _ = env.exception_clear(); return; }
    };
    let load: std::result::Result<jni::objects::JClass<'_>, jni::errors::Error> = (|| {
        let class_obj = env
            .call_method(
                activity,
                "getClass",
                "()Ljava/lang/Class;",
                &[],
            )?
            .l()?;
        let loader = env
            .call_method(
                &class_obj,
                "getClassLoader",
                "()Ljava/lang/ClassLoader;",
                &[],
            )?
            .l()?;
        let cls = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&class_name)],
            )?
            .l()?;
        Ok(jni::objects::JClass::from(cls))
    })();
    let class = match load {
        Ok(c) => c,
        Err(e) => {
            let _ = env.exception_clear();
            crate::diag::trace(&format!("alarm-bridge: loadClass via activity loader failed: {e}"));
            return;
        }
    };
    let _ = env.exception_clear();
    let jjson = match env.new_string(json) {
        Ok(s) => s,
        Err(e) => {
            let _ = env.exception_clear();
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
        let _ = env.exception_clear();
        crate::diag::trace(&format!("alarm-bridge: ReminderScheduler.refresh failed: {e}"));
    } else {
        crate::diag::trace("alarm-bridge: refresh ok");
    }
}
