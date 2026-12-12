//! The spoken language of a meeting: the default in Settings (`asr.language`),
//! the choice for one meeting (`meetings.language`) and for one run
//! (`transcription_jobs.language`). What each value means to the engines is in
//! `fly_asr::language`.

use fly_asr::language;
use fly_storage::Storage;
use serde::Serialize;
use tauri::State;

use crate::scheduler;
use crate::state::AppState;

/// The default's settings row. Written by `set_asr_settings` only.
pub const SETTING_KEY: &str = "asr.language";

/// [`set_meeting_language`]'s error while the meeting waits or transcribes.
pub const BUSY: &str = "busy";

/// What was chosen for one meeting, if anything was.
pub struct Chosen {
    run: Option<String>,
    meeting: Option<String>,
}

/// Read the choices for `meeting_id`: its unfinished job's, and its own.
pub fn chosen(storage: &Storage, meeting_id: &str) -> Result<Chosen, String> {
    let job = storage
        .transcription_job(meeting_id)
        .map_err(|e| e.to_string())?
        .filter(is_unfinished);
    Ok(Chosen {
        run: job.and_then(|j| j.language),
        meeting: storage
            .meeting_language(meeting_id)
            .map_err(|e| e.to_string())?,
    })
}

impl Chosen {
    /// The language to transcribe in, given the default in Settings.
    pub fn resolve(&self, default: Option<&str>) -> String {
        language::resolve(self.run.as_deref(), self.meeting.as_deref(), default)
    }
}

/// Whether Groq can transcribe this language. It takes one for a whole upload,
/// so Hindi + English would lose one of the two.
pub fn cloud_can(language: &str) -> bool {
    language != language::HINDI_ENGLISH
}

fn is_unfinished(job: &fly_storage::TranscriptionJob) -> bool {
    job.status == fly_storage::JOB_QUEUED || job.status == fly_storage::JOB_RUNNING
}

/// The language live captions of a recording are made in: one chosen for this
/// meeting. Hindi + English is detected too: telling the two apart takes
/// several runs for every few seconds of speech, and the recording needs the
/// computer. Without a choice captions detect it, as they always did: the default is
/// English until someone changes it, which says nothing about this meeting.
pub fn for_captions(storage: &Storage, meeting_id: &str) -> Option<String> {
    let own = storage.meeting_language(meeting_id).ok().flatten()?;
    language::canonical(&own)
        .filter(|l| ![language::AUTO, language::HINDI_ENGLISH].contains(l))
        .map(str::to_string)
}

#[derive(Serialize)]
pub struct LanguageOption {
    pub value: &'static str,
    pub label: &'static str,
}

/// The default and the menu, as Settings gets them.
#[derive(Serialize)]
pub struct LanguageSetting {
    pub value: String,
    pub options: Vec<LanguageOption>,
}

pub fn setting(storage: &Storage) -> LanguageSetting {
    let saved = storage.get_setting(SETTING_KEY).ok().flatten();
    LanguageSetting {
        value: language::resolve(None, None, saved.as_deref()),
        options: language::choices()
            .map(|(value, label)| LanguageOption { value, label })
            .collect(),
    }
}

/// Save the default. A value set by hand that isn't in the menu may be saved
/// back unchanged, so saving another setting doesn't fail on it.
pub fn save_setting(storage: &Storage, value: &str) -> Result<(), String> {
    if value == setting(storage).value {
        return Ok(());
    }
    storage
        .set_setting(SETTING_KEY, known(value)?)
        .map_err(|e| e.to_string())
}

/// `value` as it is stored, or an error for one the app doesn't know.
pub fn known(value: &str) -> Result<&'static str, String> {
    language::canonical(value).ok_or_else(|| "unknown language".to_string())
}

/// The language a meeting's run under way was asked for, else the one chosen
/// for the meeting or its transcript was made in. `None`: neither, so it
/// follows the default.
#[tauri::command]
pub fn get_meeting_language(
    state: State<'_, AppState>,
    meeting_id: String,
) -> Result<Option<String>, String> {
    shown(&state.storage.lock().unwrap(), &meeting_id)
}

/// A failed run counts as long as there is no transcript: Retry repeats it.
/// With one, the transcript still on screen is in the meeting's own language.
fn shown(storage: &Storage, meeting_id: &str) -> Result<Option<String>, String> {
    let err = |e: fly_storage::StorageError| e.to_string();
    let job = storage.transcription_job(meeting_id).map_err(err)?;
    let run = match job {
        Some(j) if is_unfinished(&j) => j.language,
        Some(j) if j.status == fly_storage::JOB_FAILED => {
            let transcribed = storage.get_transcript(meeting_id).map_err(err)?.is_some();
            j.language.filter(|_| !transcribed)
        }
        _ => None,
    };
    let own = storage.meeting_language(meeting_id).map_err(err)?;
    Ok([run, own]
        .iter()
        .flatten()
        .find_map(|l| language::canonical(l))
        .map(Into::into))
}

/// Choose a meeting's language before it is transcribed. Refused (`"busy"`)
/// while it waits or transcribes: `transcribe_meeting` with a language starts
/// that run over.
#[tauri::command]
pub fn set_meeting_language(
    state: State<'_, AppState>,
    meeting_id: String,
    language: Option<String>,
) -> Result<(), String> {
    choose(&state.storage.lock().unwrap(), &meeting_id, language)
}

fn choose(storage: &Storage, meeting_id: &str, language: Option<String>) -> Result<(), String> {
    let language = language.as_deref().map(known).transpose()?;
    let job = storage
        .transcription_job(meeting_id)
        .map_err(|e| e.to_string())?;
    if job.is_some_and(|j| is_unfinished(&j)) {
        return Err(BUSY.into());
    }
    storage
        .forget_failed_transcription_language(meeting_id)
        .and_then(|()| storage.set_meeting_language(meeting_id, language))
        .map_err(|e| e.to_string())
}

/// Queue a meeting, in `language` when given. With one, a run already waiting
/// or going starts over in it.
pub fn transcribe(
    state: &AppState,
    on_stage: crate::pipeline::StageSink<'_>,
    meeting_id: &str,
    language: Option<&str>,
) -> Result<(), String> {
    match language {
        Some(l) => scheduler::restart_in(state, on_stage, meeting_id, known(l)?),
        None => scheduler::enqueue(state, on_stage, meeting_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library() -> (tempfile::TempDir, Storage, String) {
        let dir = tempfile::tempdir().unwrap();
        let s = Storage::open(dir.path()).unwrap();
        let note = s.create_note("Standup", None).unwrap();
        let m = s.create_meeting("Standup", &note.id, &[]).unwrap();
        (dir, s, m.id)
    }

    #[test]
    fn a_run_then_the_meeting_then_the_default_decides() {
        let (_dir, s, m) = library();
        let spoken = || {
            let default = s.get_setting(SETTING_KEY).unwrap();
            chosen(&s, &m).unwrap().resolve(default.as_deref())
        };
        assert_eq!(spoken(), "en");
        save_setting(&s, "hi-en").unwrap();
        assert_eq!(spoken(), "hi-en");
        choose(&s, &m, Some("de".into())).unwrap();
        assert_eq!(spoken(), "de");
        s.enqueue_transcription_in(&m, Some("auto")).unwrap();
        assert_eq!(spoken(), "auto");
        // over: what that run was asked for is no longer a choice
        s.mark_transcription_done(&m).unwrap();
        assert_eq!(spoken(), "de");
    }

    /// Hindi + English fails with Groq on, and the user presses Retry (which
    /// names no language): the same language again, so still not to Groq.
    #[test]
    fn a_retry_keeps_the_language_and_stays_off_groq() {
        let (_dir, s, m) = library();
        s.enqueue_transcription_in(&m, Some("hi-en")).unwrap();
        assert_eq!(shown(&s, &m).unwrap().as_deref(), Some("hi-en"));
        s.mark_transcription_failed(&m, 3, "boom").unwrap();
        assert_eq!(shown(&s, &m).unwrap().as_deref(), Some("hi-en"));
        s.enqueue_transcription(&m).unwrap();
        let spoken = chosen(&s, &m).unwrap().resolve(None);
        assert_eq!(spoken, "hi-en");
        assert!(!cloud_can(&spoken) && cloud_can("en") && cloud_can("auto"));
        assert_eq!(s.meeting_language(&m).unwrap(), None);

        // after a failure, another choice on the meeting replaces the run's
        s.mark_transcription_failed(&m, 3, "boom").unwrap();
        choose(&s, &m, Some("de".into())).unwrap();
        s.enqueue_transcription(&m).unwrap();
        assert_eq!(chosen(&s, &m).unwrap().resolve(None), "de");
    }

    /// A failed re-run leaves the old transcript, and its language, on show.
    #[test]
    fn a_failed_rerun_shows_the_transcripts_own_language() {
        let (_dir, s, m) = library();
        let t = fly_core::Transcript {
            meeting_id: m.clone(),
            language: Some("en".into()),
            engine: "whisper.cpp".into(),
            segments: vec![],
            speakers: vec![],
        };
        s.save_transcript(&t).unwrap();
        s.set_meeting_language(&m, Some("en")).unwrap();
        s.enqueue_transcription_in(&m, Some("hi-en")).unwrap();
        s.mark_transcription_running(&m).unwrap();
        assert_eq!(shown(&s, &m).unwrap().as_deref(), Some("hi-en"));
        s.mark_transcription_failed(&m, 3, "boom").unwrap();
        assert_eq!(shown(&s, &m).unwrap().as_deref(), Some("en"));
    }

    #[test]
    fn choosing_is_refused_mid_run_and_for_unknown_values() {
        let (_dir, s, m) = library();
        assert!(choose(&s, &m, Some("klingon".into())).is_err());
        s.enqueue_transcription(&m).unwrap();
        assert_eq!(choose(&s, &m, Some("de".into())), Err(BUSY.into()));
        s.mark_transcription_running(&m).unwrap();
        assert_eq!(choose(&s, &m, None), Err(BUSY.into()));
        s.mark_transcription_done(&m).unwrap();
        choose(&s, &m, Some("de".into())).unwrap();
        choose(&s, &m, None).unwrap();
        assert_eq!(s.meeting_language(&m).unwrap(), None);
    }

    #[test]
    fn captions_follow_only_a_choice_for_the_meeting() {
        let (_dir, s, m) = library();
        save_setting(&s, "de").unwrap();
        assert_eq!(for_captions(&s, &m), None);
        for (chosen, captions) in [("hi-en", None), ("en", Some("en")), ("auto", None)] {
            choose(&s, &m, Some(chosen.into())).unwrap();
            assert_eq!(for_captions(&s, &m).as_deref(), captions);
        }
    }

    #[test]
    fn the_default_is_english_and_a_saved_hindi_shows_as_the_mixed_mode() {
        let (_dir, s, _) = library();
        assert_eq!(setting(&s).value, "en");
        s.set_setting(SETTING_KEY, "hi").unwrap();
        assert_eq!(setting(&s).value, "hi-en");
        assert!(save_setting(&s, "nope").is_err());
        // set by hand, saved along with another setting
        s.set_setting(SETTING_KEY, "german").unwrap();
        save_setting(&s, "german").unwrap();
        assert_eq!(s.get_setting(SETTING_KEY).unwrap().unwrap(), "german");
    }
}
