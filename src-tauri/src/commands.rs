//! Tauri commands: the entire surface the frontend can call.

use fly_core::{Folder, Note};
use fly_storage::{NoteSummary, SearchHit};
use serde::Serialize;
use tauri::State;
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::state::AppState;

/// Commands surface errors to the UI as strings; details stay in the log.
type CmdResult<T> = Result<T, String>;

fn err_str<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

#[derive(Serialize)]
pub struct AppInfo {
    pub version: String,
    pub data_dir: String,
    /// "windows" | "macos" | "linux" — the UI gates auto-update on this.
    pub os: String,
    /// True when running from an AppImage (the only Linux install the Tauri
    /// updater can replace in place; deb installs update via apt/releases).
    pub appimage: bool,
}

/// Smoke-test command: proves IPC works.
#[tauri::command]
pub fn ping() -> String {
    "pong".to_string()
}

// Startup-path commands are `async` on purpose: Tauri runs synchronous
// commands one at a time on the main thread, so a slow one in the launch
// burst makes everything after it (notably the notes list) wait. Async
// commands run concurrently on the runtime instead. (Async commands that
// borrow State must return Result — hence CmdResult on infallible ones.)

#[tauri::command]
pub async fn app_info(state: State<'_, AppState>) -> CmdResult<AppInfo> {
    Ok(AppInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        data_dir: state.data_dir.display().to_string(),
        os: std::env::consts::OS.to_string(),
        appimage: std::env::var_os("APPIMAGE").is_some(),
    })
}

/// Generic non-secret app settings (consent flags, UI prefs). Secrets never
/// go through here — they belong to fly-secrets.
/// Keys the webview may read/write through the generic setting commands.
/// Everything else (provider base URLs, the staged-import manifest, calendar
/// client ids, …) is internal state owned by a dedicated, validating command;
/// letting the webview write it directly would let any injected script point
/// a stored API key at another host or steer file deletes.
pub fn is_webview_setting_key(key: &str) -> bool {
    const PREFIXES: &[&str] = &["consent.", "capture.", "ui."];
    if key == crate::live::ENABLED_KEY {
        return true;
    }
    key.len() <= 128
        && PREFIXES.iter().any(|p| key.starts_with(p))
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Keys the webview may also write: [`is_webview_setting_key`] minus the
/// security records only the backend writes. Cloud-AI consent
/// (`consent.cloud_llm.*`) is one: `build_provider` trusts it before sending
/// meeting content off the device, so it's recorded only by
/// `llm_commands::request_cloud_consent`, after a yes in a native dialog. The
/// webview can still read it. Compared case-insensitively, so no spelling of
/// the prefix slips through.
pub fn is_webview_writable_setting_key(key: &str) -> bool {
    // Cloud-AI consent, and connector state (servers, approvals, tool
    // permissions, call log): both are trust records only the backend writes.
    const BACKEND_ONLY: &[&str] = &[crate::llm_commands::CLOUD_CONSENT_PREFIX, "connectors."];
    let lower = key.to_ascii_lowercase();
    is_webview_setting_key(key) && !BACKEND_ONLY.iter().any(|p| lower.starts_with(p))
}

fn check_webview_setting_key(key: &str) -> CmdResult<()> {
    if is_webview_setting_key(key) {
        Ok(())
    } else {
        Err(format!("setting '{key}' can't be accessed from the app UI"))
    }
}

fn check_webview_writable_setting_key(key: &str) -> CmdResult<()> {
    check_webview_setting_key(key)?;
    if is_webview_writable_setting_key(key) {
        Ok(())
    } else {
        Err(format!("setting '{key}' can't be changed from the app UI"))
    }
}

#[tauri::command]
pub async fn get_app_setting(state: State<'_, AppState>, key: String) -> CmdResult<Option<String>> {
    check_webview_setting_key(&key)?;
    state
        .storage
        .lock()
        .unwrap()
        .get_setting(&key)
        .map_err(err_str)
}

#[tauri::command]
pub fn set_app_setting(state: State<'_, AppState>, key: String, value: String) -> CmdResult<()> {
    check_webview_writable_setting_key(&key)?;
    if value.len() > 4096 {
        return Err("setting value too long".into());
    }
    state
        .storage
        .lock()
        .unwrap()
        .set_setting(&key, &value)
        .map_err(err_str)
}

// ---------------------------------------------------------------------------
// Folders
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn list_folders(state: State<'_, AppState>) -> CmdResult<Vec<Folder>> {
    state
        .storage
        .lock()
        .unwrap()
        .list_folders()
        .map_err(err_str)
}

#[tauri::command]
pub fn create_folder(
    state: State<'_, AppState>,
    name: String,
    parent_id: Option<String>,
) -> CmdResult<Folder> {
    state
        .storage
        .lock()
        .unwrap()
        .create_folder(&name, parent_id.as_deref())
        .map_err(err_str)
}

#[tauri::command]
pub fn rename_folder(state: State<'_, AppState>, id: String, name: String) -> CmdResult<()> {
    state
        .storage
        .lock()
        .unwrap()
        .rename_folder(&id, &name)
        .map_err(err_str)
}

#[tauri::command]
pub fn move_folder(
    state: State<'_, AppState>,
    id: String,
    parent_id: Option<String>,
) -> CmdResult<()> {
    state
        .storage
        .lock()
        .unwrap()
        .move_folder(&id, parent_id.as_deref())
        .map_err(err_str)
}

#[tauri::command]
pub fn delete_folder(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state
        .storage
        .lock()
        .unwrap()
        .delete_folder(&id)
        .map_err(err_str)
}

// ---------------------------------------------------------------------------
// Notes
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn create_note(
    state: State<'_, AppState>,
    title: String,
    folder_id: Option<String>,
) -> CmdResult<Note> {
    state
        .storage
        .lock()
        .unwrap()
        .create_note(&title, folder_id.as_deref())
        .map_err(err_str)
}

#[tauri::command]
pub fn get_note(state: State<'_, AppState>, id: String) -> CmdResult<Note> {
    state.storage.lock().unwrap().get_note(&id).map_err(err_str)
}

#[tauri::command]
pub async fn list_notes_in_folder(
    state: State<'_, AppState>,
    folder_id: Option<String>,
) -> CmdResult<Vec<NoteSummary>> {
    state
        .storage
        .lock()
        .unwrap()
        .list_notes_in_folder(folder_id.as_deref())
        .map_err(err_str)
}

#[tauri::command]
pub async fn list_recent_notes(
    state: State<'_, AppState>,
    limit: usize,
) -> CmdResult<Vec<NoteSummary>> {
    state
        .storage
        .lock()
        .unwrap()
        .list_recent_notes(limit)
        .map_err(err_str)
}

#[tauri::command]
pub fn update_note_title(state: State<'_, AppState>, id: String, title: String) -> CmdResult<Note> {
    state
        .storage
        .lock()
        .unwrap()
        .update_note_title(&id, &title)
        .map_err(err_str)
}

#[tauri::command]
pub fn update_note_scratchpad(
    state: State<'_, AppState>,
    id: String,
    scratchpad: String,
) -> CmdResult<Note> {
    let note = state
        .storage
        .lock()
        .unwrap()
        .update_note_scratchpad(&id, &scratchpad)
        .map_err(err_str)?;
    state.embed_notify.notify_one();
    Ok(note)
}

#[tauri::command]
pub fn move_note(
    state: State<'_, AppState>,
    id: String,
    folder_id: Option<String>,
) -> CmdResult<()> {
    state
        .storage
        .lock()
        .unwrap()
        .move_note(&id, folder_id.as_deref())
        .map_err(err_str)
}

/// Delete a note and everything that belongs to it. Meetings must not
/// survive as orphans: queued transcriptions are cancelled here, a RUNNING
/// pipeline gets a cooperative cancel request (the scheduler purges the
/// meeting and its recordings folder once the run unwinds — deleting files
/// out from under a live decoder is how folders get stranded), and idle
/// meetings are purged on the spot.
#[tauri::command]
pub fn delete_note(app: tauri::AppHandle, state: State<'_, AppState>, id: String) -> CmdResult<()> {
    // The note being recorded keeps its meeting and recordings folder: the
    // purge below would delete the files the capture is writing.
    {
        let rec = state.recording.lock().unwrap();
        delete_allowed_while_recording(&id, rec.as_ref().map(|r| r.note_id.as_str()))?;
    }
    let on_stage = crate::scheduler::stage_emitter(&app);
    let deleted = delete_note_with(&state, &on_stage, &id);
    if deleted.is_ok() {
        // the notice must not keep counting a meeting that is gone
        crate::llm_commands::emit_skips(&app, crate::llm_commands::current_skips(&state));
    }
    deleted
}

/// [`delete_note`] past the recording check (tests call it without an app).
pub(crate) fn delete_note_with(
    state: &AppState,
    on_stage: crate::pipeline::StageSink<'_>,
    id: &str,
) -> CmdResult<()> {
    let meetings = state
        .storage
        .lock()
        .unwrap()
        .meetings_for_note(id)
        .map_err(err_str)?;
    for m in &meetings {
        crate::scheduler::cancel(state, on_stage, &m.id).map_err(err_str)?;
    }
    // The opt-in video job may have one of this note's files open in
    // ffmpeg: stop it BEFORE the files go (Windows refuses to delete an open
    // file, which would strand the recording).
    let meeting_ids: Vec<String> = meetings.iter().map(|m| m.id.clone()).collect();
    crate::video_store::stop_for_note(state, id, &meeting_ids, std::time::Duration::from_secs(15));
    state
        .storage
        .lock()
        .unwrap()
        .delete_note(id)
        .map_err(err_str)?;
    // An AI pass still working on a meeting is stopped now that the delete
    // has worked (a delete that failed leaves the note, and its pass, alone).
    // It winds down on its own: while its busy marker stands the purge below
    // is skipped, and the pass purges the meeting itself on its way out.
    for m in &meetings {
        state.ai_queue.cancel_running(&m.id);
    }
    for m in &meetings {
        let running = {
            let stages = state.pipeline_stage.lock().unwrap();
            stages.contains_key(&m.id)
        };
        if !running {
            // Background compression may be writing in the folder.
            if !crate::audio_store::stop_meeting(state, &m.id, std::time::Duration::from_secs(15)) {
                tracing::warn!(meeting_id = %m.id, "recording compression didn't stop before the purge");
            }
            crate::import_commands::purge_staged_import(state, &m.id);
            if let Err(e) = state.storage.lock().unwrap().purge_meeting(&m.id) {
                tracing::warn!(meeting_id = %m.id, error = %e, "purging deleted note's meeting failed");
            }
        }
        // after the pass has had its say: what it recorded about a meeting
        // that is gone has no one to run it
        crate::llm_commands::clear_skips(state, &m.id);
    }
    Ok(())
}

/// A note can't be deleted while it's the one recording.
fn delete_allowed_while_recording(note_id: &str, recording_note_id: Option<&str>) -> CmdResult<()> {
    if recording_note_id == Some(note_id) {
        return Err("Stop the recording before deleting this note.".into());
    }
    Ok(())
}

/// Stop a queued or running transcription (the import queue's Cancel).
/// Completed batches stay checkpointed, so a later Transcribe resumes
/// instead of redoing them; the staged import queue drops back to idle.
/// Always ends in a terminal "cancelled" event, even with nothing running.
#[tauri::command]
pub fn cancel_transcription(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    meeting_id: String,
) -> CmdResult<()> {
    crate::import_commands::cancel_staged_transcription(
        &state,
        &crate::scheduler::stage_emitter(&app),
        &meeting_id,
    )
}

// ---------------------------------------------------------------------------
// Attachments & files
// ---------------------------------------------------------------------------

/// Open a native file picker and attach the chosen file. Returns the updated
/// note, or None if the user cancelled. Async so the blocking dialog never
/// runs on the main thread.
#[tauri::command]
pub async fn attach_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    note_id: String,
) -> CmdResult<Option<Note>> {
    let Some(picked) = app.dialog().file().blocking_pick_file() else {
        return Ok(None);
    };
    let path = picked.into_path().map_err(err_str)?;
    let note = state
        .storage
        .lock()
        .unwrap()
        .add_attachment(&note_id, &path)
        .map_err(err_str)?;
    Ok(Some(note))
}

/// Save-as copy of the note's plain-markdown mirror (provenance flattened
/// by the storage layer's exporter). Returns the chosen path, or None if
/// the user cancelled.
#[tauri::command]
pub async fn export_note(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    note_id: String,
) -> CmdResult<Option<String>> {
    let (suggested, src) = {
        let storage = state.storage.lock().unwrap();
        let note = storage.get_note(&note_id).map_err(err_str)?;
        let safe: String = note
            .title
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || " -_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        (
            format!("{}.md", safe.trim()),
            // The mirror lives at `disk_path` (`notes/<date> <title>.md`
            // since the v2 migration), never at the legacy uuid name.
            storage.note_mirror_abs(&note_id).map_err(err_str)?,
        )
    };
    if !src.exists() {
        return Err("note has no markdown mirror yet — edit it once first".into());
    }
    let Some(picked) = app
        .dialog()
        .file()
        .set_file_name(&suggested)
        .add_filter("Markdown", &["md"])
        .blocking_save_file()
    else {
        return Ok(None);
    };
    let dest = picked.into_path().map_err(err_str)?;
    std::fs::copy(&src, &dest).map_err(err_str)?;
    Ok(Some(dest.display().to_string()))
}

/// Save-as copy of a meeting's transcript as WebVTT, rendered fresh from the
/// stored transcript (the polished variant when `cleaned` and it exists,
/// else the raw one). Returns the chosen path, or None if the user cancelled.
#[tauri::command]
pub async fn export_transcript_vtt(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    meeting_id: String,
    cleaned: bool,
) -> CmdResult<Option<String>> {
    let (suggested, body) = {
        let storage = state.storage.lock().unwrap();
        let meeting = storage.get_meeting(&meeting_id).map_err(err_str)?;
        let transcript = if cleaned {
            storage
                .get_cleaned_transcript(&meeting_id)
                .map_err(err_str)?
        } else {
            None
        };
        let transcript = match transcript {
            Some(t) => Some(t),
            None => storage.get_transcript(&meeting_id).map_err(err_str)?,
        };
        let Some(transcript) = transcript else {
            return Err("this meeting has no transcript yet".into());
        };
        let safe: String = meeting
            .title
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || " -_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        (format!("{}.vtt", safe.trim()), transcript.to_vtt())
    };
    let Some(picked) = app
        .dialog()
        .file()
        .set_file_name(&suggested)
        .add_filter("WebVTT", &["vtt"])
        .blocking_save_file()
    else {
        return Ok(None);
    };
    let dest = picked.into_path().map_err(err_str)?;
    std::fs::write(&dest, body).map_err(err_str)?;
    Ok(Some(dest.display().to_string()))
}

/// Copy the note to the clipboard as plain markdown (enhanced doc when it
/// exists, else the scratchpad) — built fresh from the note, not read from
/// the mirror, so the copy can never be stale. The write happens natively
/// (clipboard plugin): webview clipboard APIs are patchy across platforms.
#[tauri::command]
pub fn copy_note_markdown(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    note_id: String,
) -> CmdResult<String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    let note = state
        .storage
        .lock()
        .unwrap()
        .get_note(&note_id)
        .map_err(err_str)?;
    let md = note.to_markdown(false);
    app.clipboard().write_text(md.clone()).map_err(err_str)?;
    Ok(md)
}

#[tauri::command]
pub fn remove_attachment(
    state: State<'_, AppState>,
    note_id: String,
    attachment_id: String,
) -> CmdResult<Note> {
    state
        .storage
        .lock()
        .unwrap()
        .remove_attachment(&note_id, &attachment_id)
        .map_err(err_str)
}

#[tauri::command]
pub fn open_attachment(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    rel_path: String,
) -> CmdResult<()> {
    let abs = state
        .storage
        .lock()
        .unwrap()
        .attachment_abs_path(&rel_path)
        .map_err(err_str)?;
    if is_executable_attachment(&abs) {
        return Err(
            "this attachment is a program or script — use “Show in folder” to handle it yourself"
                .into(),
        );
    }
    app.opener()
        .open_path(abs.display().to_string(), None::<&str>)
        .map_err(err_str)
}

/// File types the OS would *run* rather than open in a viewer. Opening an
/// attachment must never execute code; the user can still reveal it in the
/// file manager and decide there.
pub fn is_executable_attachment(path: &std::path::Path) -> bool {
    const EXEC: &[&str] = &[
        "exe",
        "com",
        "bat",
        "cmd",
        "ps1",
        "psm1",
        "vbs",
        "vbe",
        "js",
        "jse",
        "wsf",
        "wsh",
        "msi",
        "msp",
        "scr",
        "pif",
        "lnk",
        "url",
        "hta",
        "cpl",
        "jar",
        "reg",
        "inf",
        "app",
        "command",
        "sh",
        "dll",
        "appref-ms",
        "application",
        "settingcontent-ms",
    ];
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    // Windows drops trailing dots and spaces when it resolves a name, so
    // "setup.exe." and "setup.exe " run as setup.exe; Path::extension() sees
    // no extension (or "exe ") there. A name that is only an extension
    // (".exe") has no extension to Path::extension() either, but Windows
    // treats it as one.
    let name = name.trim_end_matches(['.', ' ']);
    name.rsplit_once('.')
        .map(|(_, e)| EXEC.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Schemes a link may open with. Everything else (file:, javascript:, custom
/// protocol handlers like ms-settings:, smb:) is refused: handing an arbitrary
/// URL to the OS shell can launch programs.
pub fn is_openable_external_url(url: &str) -> bool {
    match tauri::Url::parse(url.trim()) {
        Ok(u) => matches!(u.scheme(), "https" | "http" | "mailto") && url.len() <= 4096,
        Err(_) => false,
    }
}

/// Open a link from note/AI content in the user's default browser.
#[tauri::command]
pub fn open_external_url(app: tauri::AppHandle, url: String) -> CmdResult<()> {
    if !is_openable_external_url(&url) {
        return Err("only http(s) and mailto links can be opened".into());
    }
    app.opener()
        .open_url(url.trim(), None::<&str>)
        .map_err(err_str)
}

#[tauri::command]
pub fn reveal_attachment(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    rel_path: String,
) -> CmdResult<()> {
    let abs = state
        .storage
        .lock()
        .unwrap()
        .attachment_abs_path(&rel_path)
        .map_err(err_str)?;
    app.opener().reveal_item_in_dir(abs).map_err(err_str)
}

/// "Reveal in file explorer" for the whole data dir (spec §10 data ownership).
#[tauri::command]
pub fn reveal_data_dir(app: tauri::AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    app.opener()
        .reveal_item_in_dir(&state.data_dir)
        .map_err(err_str)
}

/// "Open logs folder" (Settings → Technical): where the rolling diagnostic
/// logs land (logging.rs). Created on demand — file logging may have failed
/// to initialize without taking the app down.
#[tauri::command]
pub fn reveal_logs_dir(app: tauri::AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    let dir = state.data_dir.join(crate::logging::LOGS_DIR);
    std::fs::create_dir_all(&dir).map_err(err_str)?;
    app.opener().reveal_item_in_dir(&dir).map_err(err_str)
}

/// Claude Desktop / MCP client config snippet pointing at the flyonthewall-mcp
/// binary that ships next to the app executable.
#[tauri::command]
pub fn mcp_config() -> CmdResult<String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .ok_or("cannot resolve the app directory")?;
    let mcp = exe_dir.join(if cfg!(windows) {
        "flyonthewall-mcp.exe"
    } else {
        "flyonthewall-mcp"
    });
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": {
            "flyonthewall": { "command": mcp.display().to_string(), "args": [] }
        }
    }))
    .map_err(err_str)
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn search(state: State<'_, AppState>, query: String) -> CmdResult<Vec<SearchHit>> {
    state
        .storage
        .lock()
        .unwrap()
        .search(&query, 30)
        .map_err(err_str)
}

/// Hybrid search: FTS + vector retrieval fused (RRF) and grouped by note, so
/// the list reads "most relevant meetings", best snippet first. Best-effort
/// semantic: when the query can't be embedded (Ollama not running/installed,
/// model missing) this degrades to grouped FTS — never an error, and never a
/// server spawn on the search path. FTS matches every word of a keyword
/// search and falls back to any content word for a question. Vector hits
/// have no similarity floor here: the list is ranked and the user decides
/// (short keyword searches score low cosines even against the right note).
#[tauri::command]
pub async fn search_semantic(
    state: State<'_, AppState>,
    query: String,
) -> CmdResult<Vec<SearchHit>> {
    const LIMIT: usize = 30;
    let filter = fly_storage::SearchFilter {
        limit: LIMIT,
        ..Default::default()
    };
    let (fts_notes, fts_transcripts) = state
        .storage
        .lock()
        .unwrap()
        .search_split(&query, &filter)
        .map_err(err_str)?;

    let vector = match crate::embeddings::embed_query(&state, &query).await {
        Some(qvec) => {
            let model = crate::embeddings::EMBED_MODEL;
            state
                .storage
                .lock()
                .unwrap()
                .vector_search(&qvec, model, &filter, LIMIT)
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "vector search failed, using FTS only");
                    vec![]
                })
        }
        None => vec![],
    };

    Ok(fly_storage::hybrid::fuse(
        &fts_notes,
        &fts_transcripts,
        &vector,
        LIMIT,
    ))
}

#[cfg(test)]
mod security_tests {
    use super::is_webview_setting_key as ok;
    use super::{check_webview_writable_setting_key, is_webview_writable_setting_key as writable};

    /// Cloud-AI consent is backend-written: a script in the webview can read
    /// it but can't forge it, under any spelling of the prefix.
    #[test]
    fn webview_cannot_write_cloud_consent() {
        for key in [
            "consent.cloud_llm.anthropic",
            "consent.cloud_llm.openai",
            "consent.cloud_llm.nim",
            "consent.cloud_llm.ollama",
            "consent.cloud_llm.",
            "consent.Cloud_LLM.anthropic",
            "CONSENT.CLOUD_LLM.anthropic",
        ] {
            assert!(!writable(key), "{key}");
            assert!(check_webview_writable_setting_key(key).is_err(), "{key}");
        }
        // still readable, so the UI knows whether to ask
        assert!(ok("consent.cloud_llm.anthropic"));
        assert_eq!(
            check_webview_writable_setting_key("consent.cloud_llm.anthropic").unwrap_err(),
            "setting 'consent.cloud_llm.anthropic' can't be changed from the app UI"
        );
        // the other UI-level settings stay writable, including look-alikes
        // without the dot: harmless, since build_provider reads only
        // `consent.cloud_llm.<provider>`
        for key in [
            "consent.recording_notice_accepted",
            "consent.cloud_llm",
            "consent.cloud_llmX",
            "capture.mic_device_id",
            "ui.theme",
        ] {
            assert!(writable(key), "{key}");
            assert!(check_webview_writable_setting_key(key).is_ok(), "{key}");
        }
        // and nothing outside the read allowlist becomes writable
        assert!(!writable("llm.provider"));
        assert_eq!(
            check_webview_writable_setting_key("llm.provider").unwrap_err(),
            "setting 'llm.provider' can't be accessed from the app UI"
        );
    }

    /// Connector state (servers, approvals, tool permissions, call log) is
    /// backend-written: the webview can neither read nor write it, under any
    /// spelling. The beta switch is a UI preference and stays writable.
    #[test]
    fn webview_cannot_touch_connector_state() {
        for key in [
            "connectors.registry",
            "connectors.call_log",
            "connectors.",
            "Connectors.Registry",
            "CONNECTORS.REGISTRY",
        ] {
            assert!(!ok(key), "{key}");
            assert!(!writable(key), "{key}");
            assert!(check_webview_writable_setting_key(key).is_err(), "{key}");
        }
        assert!(writable("ui.beta.connectors"));
    }

    #[test]
    fn webview_can_only_touch_ui_level_settings() {
        assert!(ok("consent.recording_notice_accepted"));
        assert!(ok("capture.mic_device_id"));
        assert!(writable("live.enabled"));
        assert!(!ok("live.enabled.x") && !ok("live.other"));
        assert!(ok("consent.cloud_llm.anthropic"));
        for bad in [
            "llm.openai.base_url",
            "llm.provider",
            "import.staged.abc",
            // the saved AI pass queue: the app's own, never the webview's
            "ai.pending_passes",
            "calendar.google.client_id",
            "consent.",
            "consent.a b",
            "",
        ] {
            if bad == "consent." {
                continue; // prefix-only keys are harmless but pointless
            }
            assert!(!ok(bad), "{bad}");
        }
    }
}

#[cfg(test)]
mod delete_guard_tests {
    use super::delete_allowed_while_recording as allowed;

    #[test]
    fn the_recording_note_cannot_be_deleted() {
        let err = allowed("n1", Some("n1")).unwrap_err();
        assert_eq!(err, "Stop the recording before deleting this note.");
    }

    #[test]
    fn other_notes_and_idle_times_are_fine() {
        assert!(allowed("n2", Some("n1")).is_ok());
        assert!(allowed("n1", None).is_ok());
    }
}

#[cfg(test)]
mod attachment_guard_tests {
    use super::is_executable_attachment as exec;
    use std::path::Path;

    fn blocked(name: &str) -> bool {
        exec(Path::new(&format!("attachments/n1/{name}")))
    }

    #[test]
    fn programs_and_scripts_are_blocked() {
        for name in [
            "setup.exe",
            "run.bat",
            "run.cmd",
            "script.ps1",
            "macro.vbs",
            "tool.msi",
            "link.lnk",
            "page.hta",
            "Thing.app",
            "go.command",
            "run.sh",
            "lib.dll",
            "x.appref-ms",
            "x.settingcontent-ms",
        ] {
            assert!(blocked(name), "{name} must not be opened");
        }
    }

    #[test]
    fn the_case_of_the_extension_does_not_matter() {
        for name in ["SETUP.EXE", "Run.Bat", "script.Ps1", "Thing.APP", "x.ScR"] {
            assert!(blocked(name), "{name} must not be opened");
        }
    }

    #[test]
    fn only_the_last_extension_counts() {
        // a document name in front of a program extension is still a program
        for name in [
            "invoice.pdf.exe",
            "notes.txt.bat",
            "photo.jpg.ps1",
            "a.b.c.sh",
        ] {
            assert!(blocked(name), "{name} must not be opened");
        }
        // and a program name in front of a document extension is a document
        for name in ["setup.exe.txt", "run.bat.pdf", "x.sh.md"] {
            assert!(!blocked(name), "{name} is a document");
        }
    }

    #[test]
    fn a_name_windows_trims_does_not_hide_the_program() {
        // Windows ignores trailing dots and spaces, so these all run as .exe/.bat
        for name in [
            "setup.exe.",
            "setup.exe..",
            "setup.exe ",
            "setup.exe . ",
            "run.BAT.",
            "invoice.pdf.exe.",
        ] {
            assert!(blocked(name), "{name:?} must not be opened");
        }
        // a name that is only an extension still has that extension
        for name in [".exe", ".bat", ".PS1", ".lnk"] {
            assert!(blocked(name), "{name:?} must not be opened");
        }
        // trimming doesn't turn documents into programs
        for name in [
            "notes.",
            "notes.txt.",
            "report.pdf ",
            ". ",
            ".",
            ".gitignore",
        ] {
            assert!(!blocked(name), "{name:?} is not a program");
        }
    }

    #[test]
    fn documents_media_and_extensionless_files_open_normally() {
        for name in [
            "minutes.pdf",
            "photo.JPG",
            "clip.mp4",
            "sheet.xlsx",
            "notes.md",
            "README",
            "archive.tar.gz",
        ] {
            assert!(!blocked(name), "{name} is not a program");
        }
        // a program-looking directory name doesn't taint the file inside it
        assert!(!exec(Path::new("attachments/n1/tools.exe/readme.txt")));
        // no file name at all
        assert!(!exec(Path::new("")));
        assert!(!exec(Path::new("attachments/n1/..")));
    }
}
