//! sherpa-onnx sidecar diarization: pyannote segmentation + speaker
//! embedding + agglomerative clustering, all on CPU, all local — on every
//! tier (§6.3). When the speaker count is unknown, the sidecar's clustering
//! is only the INITIAL pass: its (deliberately over-split) clusters are
//! refined in-process by VBx (crate::refine), which merges the shattered
//! clusters that agglomerative thresholds cannot fix.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use fly_core::SpeakerTurn;

use crate::checkpoint::DiarizeCheckpoint;
use crate::vbx::VbxParams;
use crate::{DiarizationEngine, DiarizeError, DiarizeOptions, Result};

/// Initial-clustering cut used when VBx refinement follows (measured
/// operating point, docs/BENCHMARKS.md Phase 3).
const VBX_INIT_THRESHOLD: f32 = 0.8;

pub struct SherpaDiarizeEngine {
    /// Path to sherpa-onnx-offline-speaker-diarization(.exe).
    pub exe: PathBuf,
    /// pyannote segmentation model (model.onnx).
    pub segmentation_model: PathBuf,
    /// Speaker embedding model (CAM++ ONNX) — used by the sidecar AND by
    /// the in-process VBx refinement.
    pub embedding_model: PathBuf,
    pub threads: usize,
    /// VBx refinement of the sidecar's clustering (the shipped path is
    /// `Some(VbxParams::default())`). `None` = raw sidecar output — kept for
    /// harness A/B comparisons. A user-provided speaker count bypasses
    /// refinement either way: the count is forced, and VBx can only merge.
    pub refine: Option<VbxParams>,
    /// Keep finished steps next to the input wav (crate::checkpoint), and
    /// stop between steps with [`DiarizeError::Paused`] while background work
    /// must step aside (`fly_sidecar::step_aside`). The sidecar itself is
    /// never stopped for that: it is minutes of work, so it finishes at idle
    /// priority.
    pub resume: bool,
}

#[async_trait::async_trait]
impl DiarizationEngine for SherpaDiarizeEngine {
    fn id(&self) -> &'static str {
        "sherpa-onnx"
    }

    async fn diarize(&self, wav_path: &Path, opts: &DiarizeOptions) -> Result<Vec<SpeakerTurn>> {
        for (what, p) in [
            ("segmentation model", &self.segmentation_model),
            ("embedding model", &self.embedding_model),
        ] {
            if !p.exists() {
                return Err(DiarizeError::ModelMissing(format!(
                    "{what}: {}",
                    p.display()
                )));
            }
        }
        if !wav_path.exists() {
            return Err(DiarizeError::BadAudio(wav_path.display().to_string()));
        }

        // With VBx refinement on (and no forced speaker count), the sidecar's
        // clustering is only the init — run it deliberately over-split: VBx
        // merges shattered clusters but cannot split merged ones, so too many
        // init clusters is the safe side (docs/BENCHMARKS.md, Phase 3).
        let mut init_opts = opts.clone();
        if self.refine.is_some() && opts.num_speakers.is_none() {
            init_opts.cluster_threshold = Some(VBX_INIT_THRESHOLD);
        }
        let mut done = match self.resume {
            true => Some(DiarizeCheckpoint::open(
                wav_path,
                &self.settings_key(&init_opts),
            )?),
            false => None,
        };
        if let Some(turns) = done.as_ref().and_then(DiarizeCheckpoint::finished) {
            return Ok(turns);
        }
        let aside = fly_sidecar::step_aside().filter(|_| self.resume);
        let must_pause = move || aside.as_ref().is_some_and(fly_sidecar::StepAside::is_set);

        let turns = match done.as_ref().and_then(DiarizeCheckpoint::sidecar) {
            Some(turns) => {
                tracing::info!("resuming diarization after the sidecar's pass");
                turns
            }
            None if must_pause() => return Err(DiarizeError::Paused),
            None => {
                let turns = self.run_sidecar(wav_path, &init_opts).await?;
                if let Some(done) = &mut done {
                    done.save_sidecar(&turns);
                }
                turns
            }
        };

        // VBx refinement: only when the speaker count is unknown (a forced
        // count already fixes the cluster structure) and refinement is on.
        let turns = match (&self.refine, opts.num_speakers) {
            (Some(params), None) if !turns.is_empty() => {
                self.refine_turns(
                    wav_path,
                    turns,
                    params,
                    &opts.speaker_key_prefix,
                    must_pause,
                )
                .await?
            }
            _ => turns,
        };
        if let Some(done) = &mut done {
            done.save_finished(&turns);
        }
        Ok(turns)
    }
}

/// Raises its flag when dropped.
#[derive(Default)]
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl SherpaDiarizeEngine {
    /// Everything but the audio that decides the result.
    fn settings_key(&self, opts: &DiarizeOptions) -> String {
        format!(
            "{}|{}|{}|{:?}|{opts:?}",
            self.exe.display(),
            self.segmentation_model.display(),
            self.embedding_model.display(),
            self.refine,
        )
    }

    /// The sidecar's pass: segmentation, embeddings, agglomerative clustering.
    async fn run_sidecar(
        &self,
        wav_path: &Path,
        opts: &DiarizeOptions,
    ) -> Result<Vec<SpeakerTurn>> {
        // The sidecar reads argv through the ANSI code page on Windows: a
        // non-ASCII profile folder must reach it as short/relative ASCII.
        let sp = fly_sidecar::prepare(&[
            self.segmentation_model.as_path(),
            self.embedding_model.as_path(),
            wav_path,
        ])
        .map_err(DiarizeError::Engine)?;
        let mut cmd = tokio::process::Command::new(&self.exe);
        cmd.args(self.cli_args_with(opts, &sp.args[0], &sp.args[1]));
        cmd.arg(&sp.args[2]);
        if let Some(dir) = &sp.current_dir {
            cmd.current_dir(dir);
        }
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS: diarization is
            // background work — recording and foreground apps win the CPU.
            cmd.creation_flags(0x0800_0000 | 0x0000_4000);
        }

        let output = fly_sidecar::output(&mut cmd)
            .await
            .map_err(|e| DiarizeError::Engine(format!("failed to launch sherpa-onnx: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(DiarizeError::Engine(format!(
                "sherpa-onnx exited with {}: {}",
                output.status,
                stderr.chars().take(500).collect::<String>()
            )));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_diarization_output(&stdout, &opts.speaker_key_prefix))
    }

    /// Merge the sidecar's shattered clusters (crate::refine).
    async fn refine_turns(
        &self,
        wav_path: &Path,
        turns: Vec<SpeakerTurn>,
        params: &VbxParams,
        prefix: &str,
        must_pause: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Vec<SpeakerTurn>> {
        ensure_ort_dylib(&self.exe)?;
        let samples = crate::refine::read_wav_mono_16k(wav_path)
            .map_err(|e| DiarizeError::BadAudio(format!("{}: {e}", wav_path.display())))?;
        let (model, threads, params, prefix) = (
            self.embedding_model.clone(),
            self.threads.max(1),
            params.clone(),
            prefix.to_string(),
        );
        // Dropping this future (the run was cancelled, or failed elsewhere)
        // doesn't stop a thread, so it is told.
        let dropped = StopOnDrop::default();
        let gone = dropped.0.clone();
        // CPU-bound minute of work: off the async runtime, on a thread of its
        // own so its priority can be lowered for good.
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            fly_sidecar::lower_this_thread();
            let stop = || must_pause() || gone.load(Ordering::SeqCst);
            let refined =
                crate::refine::refine_with_vbx(&samples, &turns, &model, threads, &params, &stop);
            let _ = tx.send(refined);
        });
        let refined = rx
            .await
            // the sender goes with a thread that panicked
            .map_err(|_| DiarizeError::Engine("vbx refinement task failed".into()))?
            .map_err(DiarizeError::Engine)?
            .ok_or(DiarizeError::Paused)?;
        Ok(refined
            .into_iter()
            .map(|mut t| {
                // refine emits spk_N; honor the caller's prefix
                if let Some(idx) = t.speaker_key.strip_prefix("spk_") {
                    t.speaker_key = format!("{prefix}_{idx}");
                }
                t
            })
            .collect())
    }

    /// All CLI arguments except the trailing wav path. A user-provided
    /// speaker count wins over the clustering threshold (sherpa ignores the
    /// threshold when num-clusters is set; we don't pass both).
    #[cfg(test)]
    fn cli_args(&self, opts: &DiarizeOptions) -> Vec<String> {
        self.cli_args_with(opts, &self.segmentation_model, &self.embedding_model)
    }

    /// `cli_args` with the model paths as they must appear on the command
    /// line (see `fly_sidecar::prepare`).
    fn cli_args_with(&self, opts: &DiarizeOptions, seg: &Path, emb: &Path) -> Vec<String> {
        let mut args = vec![
            format!("--segmentation.pyannote-model={}", seg.display()),
            format!("--embedding.model={}", emb.display()),
            format!("--segmentation.num-threads={}", self.threads.max(1)),
            format!("--embedding.num-threads={}", self.threads.max(1)),
        ];
        match (opts.num_speakers, opts.cluster_threshold) {
            (Some(n), _) => args.push(format!("--clustering.num-clusters={n}")),
            (None, Some(threshold)) => {
                args.push(format!("--clustering.cluster-threshold={threshold}"))
            }
            (None, None) => {}
        }
        args
    }
}

/// Linux only: `ort` is built with load-dynamic there (its static prebuilts
/// need glibc ≥ 2.38; releases build on ubuntu-22.04 = glibc 2.35, the users'
/// floor), so before the first in-process session it must dlopen the
/// libonnxruntime.so that ships INSIDE the sherpa sidecar bundle — the exact
/// library already running on the user's machine. Windows/macOS statically
/// link and this is a no-op.
#[cfg(target_os = "linux")]
fn ensure_ort_dylib(sherpa_exe: &Path) -> Result<()> {
    static INIT: std::sync::OnceLock<std::result::Result<(), String>> = std::sync::OnceLock::new();
    let result = INIT.get_or_init(|| {
        let exe_dir = sherpa_exe.parent().unwrap_or(Path::new("."));
        let candidates = [exe_dir.join("../lib"), exe_dir.to_path_buf()];
        for dir in candidates {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("libonnxruntime.so") {
                    return ort::init_from(entry.path().to_string_lossy().as_ref())
                        .map(|builder| {
                            builder.commit();
                        })
                        .map_err(|e| e.to_string());
                }
            }
        }
        Err(format!(
            "libonnxruntime.so not found next to the sherpa sidecar ({})",
            sherpa_exe.display()
        ))
    });
    result
        .clone()
        .map_err(|e| DiarizeError::Engine(format!("onnxruntime dylib init failed: {e}")))
}

#[cfg(not(target_os = "linux"))]
fn ensure_ort_dylib(_sherpa_exe: &Path) -> Result<()> {
    Ok(())
}

/// Parse lines shaped `0.318 -- 6.865 speaker_00` (sherpa prints config and
/// progress around them; everything non-matching is ignored).
pub fn parse_diarization_output(output: &str, key_prefix: &str) -> Vec<SpeakerTurn> {
    let mut turns = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        let Some((times, speaker)) = line.rsplit_once(' ') else {
            continue;
        };
        let Some(num) = speaker.strip_prefix("speaker_") else {
            continue;
        };
        let Ok(idx) = num.parse::<u32>() else {
            continue;
        };
        let Some((start, end)) = times.trim().split_once("--") else {
            continue;
        };
        let (Ok(start_s), Ok(end_s)) = (start.trim().parse::<f64>(), end.trim().parse::<f64>())
        else {
            continue;
        };
        turns.push(SpeakerTurn {
            speaker_key: format!("{key_prefix}_{idx}"),
            start_ms: (start_s * 1000.0) as u64,
            end_ms: (end_s * 1000.0) as u64,
        });
    }
    turns.sort_by_key(|t| t.start_ms);
    turns
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_turn_lines_ignoring_noise() {
        let out = "\
progress 100.00%
Duration : 27.540 s
OfflineSpeakerDiarizationConfig(...)
Started
0.031 -- 1.347 speaker_00
5.465 -- 6.342 speaker_01
2.174 -- 4.655 speaker_00
";
        let turns = parse_diarization_output(out, "spk");
        assert_eq!(turns.len(), 3);
        // sorted by start
        assert_eq!(turns[0].speaker_key, "spk_0");
        assert_eq!(turns[0].start_ms, 31);
        assert_eq!(turns[1].start_ms, 2174);
        assert_eq!(turns[2].speaker_key, "spk_1");
        assert_eq!(turns[2].end_ms, 6342);
    }

    #[test]
    fn empty_output_gives_no_turns() {
        assert!(parse_diarization_output("no matches here", "spk").is_empty());
    }

    fn engine() -> SherpaDiarizeEngine {
        SherpaDiarizeEngine {
            exe: "sherpa.exe".into(),
            segmentation_model: "seg.onnx".into(),
            embedding_model: "emb.onnx".into(),
            threads: 4,
            refine: None,
            resume: false,
        }
    }

    /// An engine whose files exist but whose sidecar can't start, so a test
    /// sees whether the sidecar was asked for at all.
    fn resumable(dir: &Path) -> (SherpaDiarizeEngine, PathBuf) {
        for f in ["seg.onnx", "emb.onnx", "system.16k.wav"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let e = SherpaDiarizeEngine {
            exe: dir.join("no-such-sidecar.exe"),
            segmentation_model: dir.join("seg.onnx"),
            embedding_model: dir.join("emb.onnx"),
            resume: true,
            ..engine()
        };
        (e, dir.join("system.16k.wav"))
    }

    fn turn() -> SpeakerTurn {
        SpeakerTurn {
            speaker_key: "spk_0".into(),
            start_ms: 0,
            end_ms: 900,
        }
    }

    #[tokio::test]
    async fn it_pauses_before_the_sidecar_and_not_outside_a_background_scope() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, wav) = resumable(dir.path());
        let opts = DiarizeOptions::default();
        let flag = fly_sidecar::StepAside::default();
        flag.set(true);
        let paused = fly_sidecar::with_step_aside(flag, engine.diarize(&wav, &opts)).await;
        assert!(matches!(paused, Err(DiarizeError::Paused)), "{paused:?}");
        // not background work (or nothing to step aside for): it starts
        let started = engine.diarize(&wav, &opts).await;
        assert!(matches!(started, Err(DiarizeError::Engine(_))));
    }

    /// The sidecar's pass is minutes of work: one that finished before the
    /// pause (or the quit) is never repeated.
    #[tokio::test]
    async fn a_finished_sidecar_pass_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, wav) = resumable(dir.path());
        let opts = DiarizeOptions::default();
        DiarizeCheckpoint::open(&wav, &engine.settings_key(&opts))
            .unwrap()
            .save_sidecar(&[turn()]);
        assert_eq!(engine.diarize(&wav, &opts).await.unwrap(), vec![turn()]);
        // another speaker count is another question
        let opts = DiarizeOptions {
            num_speakers: Some(3),
            ..opts
        };
        assert!(engine.diarize(&wav, &opts).await.is_err());
    }

    #[test]
    fn default_options_pass_the_cluster_threshold() {
        let args = engine().cli_args(&DiarizeOptions::default());
        assert!(args
            .iter()
            .any(|a| a == "--clustering.cluster-threshold=0.95"));
        assert!(!args
            .iter()
            .any(|a| a.starts_with("--clustering.num-clusters")));
    }

    #[test]
    fn known_speaker_count_wins_over_threshold() {
        let opts = DiarizeOptions {
            num_speakers: Some(2),
            ..Default::default()
        };
        let args = engine().cli_args(&opts);
        assert!(args.iter().any(|a| a == "--clustering.num-clusters=2"));
        assert!(!args
            .iter()
            .any(|a| a.starts_with("--clustering.cluster-threshold")));
    }

    #[test]
    fn no_threshold_means_engine_default() {
        let opts = DiarizeOptions {
            cluster_threshold: None,
            ..Default::default()
        };
        let args = engine().cli_args(&opts);
        assert!(!args.iter().any(|a| a.contains("cluster-threshold")));
    }
}
