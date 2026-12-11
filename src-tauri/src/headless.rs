//! Headless probe helper for T6 (CAPTUREPIP #21). Enabled only by the `headless`
//! feature; never compiled into release builds.
//!
//! Run the binary with:
//!   JOTTY_HEADLESS_URL=http://127.0.0.1:1122 \
//!   JOTTY_HEADLESS_API_KEY=<key> \
//!   DISPLAY=:99 XDG_DATA_HOME=/tmp/jotty-t6-data ./jotty-client

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::Manager;

const ONLINE_RESULT: &str = "/tmp/jotty-t6-online-result.json";
const OFFLINE_RESULT: &str = "/tmp/jotty-t6-offline-result.json";
const GRAB_BIN: &str = "/tmp/jotty-t6-grab";

pub async fn run_probe(app: tauri::AppHandle) {
    eprintln!("HEADLESS: run_probe started");
    let url = std::env::var("JOTTY_HEADLESS_URL").unwrap_or_default();
    let key = std::env::var("JOTTY_HEADLESS_API_KEY").unwrap_or_default();
    let title = std::env::var("JOTTY_HEADLESS_NOTE_TITLE").unwrap_or_else(|_| "Attachment Fixture".into());
    eprintln!("HEADLESS: url={} key-set={} title={}", url, !key.is_empty(), title);
    if url.is_empty() || key.is_empty() {
        eprintln!("HEADLESS: missing env, skipping");
        return;
    }

    let state = app.state::<crate::state::AppState>();

    // wait until AppState is managed
    let mut polls = 0u32;
    loop {
        if app.try_state::<crate::state::AppState>().is_some() {
            break;
        }
        polls += 1;
        if polls > 200 {
            eprintln!("HEADLESS: AppState never managed");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    eprintln!("HEADLESS: AppState managed");

    // connect (headless keystore reads the same env var)
    eprintln!("HEADLESS: connecting...");
    if let Err(e) = crate::commands::inner_connect(&state, &app, &url, &key).await {
        eprintln!("HEADLESS: connect failed: {e}");
        return;
    }
    eprintln!("HEADLESS: connected");

    // wait for sync idle (best-effort)
    for _ in 0..30 {
        let (pending, syncing) = {
            let conn = state.db.lock().await;
            let pending = crate::db::outbox::pending_count(&conn).unwrap_or(0);
            (pending, state.syncing.load(Ordering::Relaxed))
        };
        eprintln!("HEADLESS: pending={pending} syncing={syncing}");
        if pending == 0 && !syncing {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    eprintln!("HEADLESS: sync wait done");

    let window = match app.get_webview_window("main") {
        Some(w) => w,
        None => {
            eprintln!("HEADLESS: main webview window not found");
            return;
        }
    };
    eprintln!("HEADLESS: got webview window");

    // wait for webview ready
    loop {
        let ready = eval_wait(&window, "document.readyState").await;
        eprintln!("HEADLESS: readyState={ready}");
        if ready == "\"complete\"" { break; }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    // wait for the notes list to render and click the target note
    let title_json = serde_json::to_string(&title).unwrap();
    let select_js = format!(
        "(function(){{ var titles = Array.from(document.querySelectorAll('#notes .item-title')); var li = titles.find(function(t){{ return t.textContent.includes({}); }})?.closest('li'); if (li) {{ li.click(); return 'clicked'; }} return 'not-found'; }})()",
        title_json
    );
    for i in 0..60 {
        let r = eval_wait(&window, &select_js).await;
        eprintln!("HEADLESS: select attempt {i}: {r}");
        if r == "\"clicked\"" { break; }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    // wait for the attachment image to load
    let img_js = "(function(){ var img = document.querySelector('.attachment-image-view img'); if (img && img.naturalWidth > 0) { return JSON.stringify({src: img.src, naturalWidth: img.naturalWidth, naturalHeight: img.naturalHeight}); } var img2 = document.querySelector('img[src*=\"jottyatt\"], img[src*=\"jottyatt.localhost\"]'); if (img2) { return JSON.stringify({src: img2.src, naturalWidth: img2.naturalWidth, naturalHeight: img2.naturalHeight, found: 'fallback'}); } return JSON.stringify({error: 'no img'}); })()";
    let mut online = String::new();
    for i in 0..60 {
        online = eval_wait(&window, img_js).await;
        eprintln!("HEADLESS: img attempt {i}: {online}");
        if online.contains("\"naturalWidth\"") && !online.contains("\"naturalWidth\":0") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    std::fs::write(ONLINE_RESULT, &online).ok();
    eprintln!("HEADLESS: online result written");

    // screenshot at 1280
    if let Err(e) = window.set_size(tauri::Size::Logical(tauri::LogicalSize { width: 1280.0, height: 800.0 })) {
        eprintln!("HEADLESS: resize 1280 failed: {e}");
    }
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    capture_screenshot("/home/zeus/.hermes/cache/scratch/t6-still-1280.png").await;

    // screenshot at 412
    if let Err(e) = window.set_size(tauri::Size::Logical(tauri::LogicalSize { width: 412.0, height: 800.0 })) {
        eprintln!("HEADLESS: resize 412 failed: {e}");
    }
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    capture_screenshot("/home/zeus/.hermes/cache/scratch/t6-still-412.png").await;

    // offline probe: caller stops docker, then touches /tmp/jotty-t6-offline-now
    let offline_flag = PathBuf::from("/tmp/jotty-t6-offline-now");
    for _ in 0..120 {
        if offline_flag.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if offline_flag.exists() {
        eprintln!("HEADLESS: offline flag seen");
        let _ = window.reload();
        tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
        for i in 0..60 {
            let r = eval_wait(&window, &select_js).await;
            eprintln!("HEADLESS: offline select attempt {i}: {r}");
            if r == "\"clicked\"" { break; }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let mut offline = String::new();
        for i in 0..60 {
            offline = eval_wait(&window, img_js).await;
            eprintln!("HEADLESS: offline img attempt {i}: {offline}");
            if offline.contains("\"naturalWidth\"") && !offline.contains("\"naturalWidth\":0") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        std::fs::write(OFFLINE_RESULT, &offline).ok();
        eprintln!("HEADLESS: offline result written");
    }

    eprintln!("HEADLESS: probe complete");
}

async fn eval_wait(window: &tauri::WebviewWindow, js: &str) -> String {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx = Arc::new(std::sync::Mutex::new(Some(tx)));
    match window.eval_with_callback(js, move |res| {
        if let Some(tx) = tx.lock().unwrap().take() {
            let _ = tx.send(res);
        }
    }) {
        Ok(()) => {
            let res = rx.await.unwrap_or_else(|_| "(recv-error)".into());
            res
        }
        Err(e) => format!("(eval-error: {e})"),
    }
}

async fn capture_screenshot(path: &str) {
    if !std::path::Path::new(GRAB_BIN).exists() {
        eprintln!("HEADLESS: grab binary not found at {GRAB_BIN}");
        return;
    }
    let _ = std::fs::remove_file(path);
    match std::process::Command::new(GRAB_BIN).arg(path).output() {
        Ok(out) => {
            if !out.status.success() {
                eprintln!("HEADLESS: grab failed: {}", String::from_utf8_lossy(&out.stderr));
            } else {
                eprintln!("HEADLESS: screenshot saved to {path}");
            }
        }
        Err(e) => eprintln!("HEADLESS: grab spawn failed: {e}"),
    }
}
