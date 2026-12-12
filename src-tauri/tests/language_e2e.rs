//! Transcribes a folder of recordings in one spoken language through the
//! app's own queue and pipeline, and writes the words out for scoring.
//!
//!   FLY_LANG_CLIPS=<folder of .wav> FLY_LANG=hi-en FLY_LANG_TIER=light \\
//!   cargo test -p fly-app --features harnesses --test language_e2e -- --ignored --nocapture
//!
//! Writes `<clip>.<language>.json` (`{"words": [{"text", "start_ms", …}]}`)
//! next to the recordings. Engines and models are hardlinked from the real
//! data dir into a temporary one. Uses the GPU if its build is installed
//! (pick one with GGML_VK_VISIBLE_DEVICES), unless FLY_LANG_CPU is set.

use std::path::{Path, PathBuf};

use fly_app_lib::state::AppState;
use fly_app_lib::{models, pipeline, scheduler};
use fly_core::RecordingRef;

fn link_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap().flatten() {
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            link_tree(&entry.path(), &target);
        } else {
            std::fs::hard_link(entry.path(), &target).unwrap();
        }
    }
}

#[test]
#[ignore = "needs recordings (FLY_LANG_CLIPS) and installed models; run with --ignored"]
fn clips_transcribe_in_the_chosen_language() {
    let clips = PathBuf::from(std::env::var_os("FLY_LANG_CLIPS").expect("FLY_LANG_CLIPS"));
    let language = std::env::var("FLY_LANG").unwrap_or_else(|_| "hi-en".into());
    let tier = std::env::var("FLY_LANG_TIER").unwrap_or_else(|_| "balanced".into());
    let only = std::env::var("FLY_LANG_ONLY").unwrap_or_default();

    let real = dirs::data_dir().unwrap().join("FlyOnTheWall");
    let tmp = tempfile::tempdir().unwrap();
    for sub in ["bin/whisper", "bin/sherpa", "models/diarize"] {
        link_tree(&real.join(sub), &tmp.path().join(sub));
    }
    let gpu =
        std::env::var_os("FLY_LANG_CPU").is_none() && real.join("bin/whisper-vulkan").is_dir();
    if gpu {
        link_tree(
            &real.join("bin/whisper-vulkan"),
            &tmp.path().join("bin/whisper-vulkan"),
        );
    }
    std::fs::create_dir_all(tmp.path().join("models/asr")).unwrap();
    for model in ["ggml-small-q5_1", "ggml-large-v3-turbo-q5_0"] {
        let rel = models::artifact(model).unwrap().probe_rel;
        std::fs::hard_link(real.join(rel), tmp.path().join(rel)).unwrap();
    }

    let secrets = std::sync::Arc::new(fly_secrets::MemorySecretStore::default());
    let state = AppState::init_with(tmp.path().to_path_buf(), secrets).unwrap();
    {
        let s = state.storage.lock().unwrap();
        s.set_setting("asr.tier", &tier).unwrap();
        s.set_setting("asr.use_gpu", if gpu { "true" } else { "false" })
            .unwrap();
        // skip the speed test: this measures words, not engines
        let wanted = fly_app_lib::hw::default_model_for_tier(&tier, false);
        let model = fly_app_lib::hw::model_for_language(wanted, Some(&language));
        let bench = serde_json::json!({
            "verdict": "gpu", "reason": "forced", "gpu_secs": null, "cpu_secs": null,
            "model_id": model,
        });
        s.set_setting("asr.gpu_bench", &bench.to_string()).unwrap();
    }

    let mut wavs: Vec<PathBuf> = std::fs::read_dir(&clips)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "wav"))
        .filter(|p| {
            let name = p.file_stem().unwrap().to_string_lossy().into_owned();
            only.is_empty() || only.split(',').any(|o| o == name)
        })
        .collect();
    wavs.sort();
    assert!(!wavs.is_empty(), "no .wav in {}", clips.display());

    let rt = tokio::runtime::Runtime::new().unwrap();
    for wav in wavs {
        let name = wav.file_stem().unwrap().to_string_lossy().into_owned();
        let (_, rate, frames) = {
            let r = fly_audio::mix::read_wav_mono(&wav).unwrap();
            ((), r.1 as u64, r.0.len() as u64)
        };
        let meeting = {
            let s = state.storage.lock().unwrap();
            let note = s.create_note(&name, None).unwrap();
            let meeting = s.create_meeting(&name, &note.id, &[]).unwrap();
            let dir = tmp.path().join("recordings").join(&meeting.id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::copy(&wav, dir.join("recording.mixed.wav")).unwrap();
            let recording = RecordingRef {
                mic_path: None,
                system_path: None,
                mixed_path: Some(format!("recordings/{}/recording.mixed.wav", meeting.id)),
                playback_path: None,
                duration_ms: frames * 1000 / rate,
            };
            s.end_meeting(&meeting.id, &recording).unwrap();
            meeting.id
        };
        let on_stage = |p: pipeline::PipelineProgress| {
            if let Some(d) = p.detail {
                eprintln!("  {}: {d}", p.stage);
            }
        };
        let on_model = |_: models::ModelProgress| {};
        scheduler::enqueue_in(&state, &on_stage, &meeting, Some(&language)).unwrap();
        let started = std::time::Instant::now();
        let tick = rt.block_on(scheduler::tick(&state, &on_stage, &on_model));
        assert!(matches!(tick, scheduler::Tick::Completed(_)), "{tick:?}");

        let s = state.storage.lock().unwrap();
        let t = s.get_transcript(&meeting).unwrap().unwrap();
        assert_eq!(
            s.meeting_language(&meeting).unwrap(),
            Some(language.clone())
        );
        let words: Vec<_> = t.segments.iter().flat_map(|s| &s.words).collect();
        eprintln!(
            "{name}: {:.0} s for {:.0} s, {} words, engine {}, language {:?}, {} speakers",
            started.elapsed().as_secs_f64(),
            frames as f64 / rate as f64,
            words.len(),
            t.engine,
            t.language,
            t.speakers.len()
        );
        assert!(words.iter().all(|w| w.start_ms <= w.end_ms));
        assert!(words.windows(2).all(|w| w[0].start_ms <= w[1].start_ms));
        for segment in &t.segments {
            assert!(t.speakers.iter().any(|s| s.key == segment.speaker_key));
        }
        let out = serde_json::json!({ "words": words, "segments": t.segments });
        std::fs::write(
            clips.join(format!("{name}.{language}.json")),
            serde_json::to_string(&out).unwrap(),
        )
        .unwrap();
    }
}
