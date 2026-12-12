//! whisper.cpp sidecar engine: adaptive VAD splits the recording into speech
//! batches (long silence/noise never reaches the decoder — that is what
//! seeded 1881×-repetition hallucination loops in real meetings), each batch
//! is peak-normalized and transcribed by `whisper-cli` with word-level output
//! (`-ml 1 -sow -oj`), and word timestamps are mapped back to the original
//! timeline. Fully local; works on every hardware tier.

use std::path::{Path, PathBuf};
use std::time::Duration;

use fly_audio::vad::SpeechSpan;
use fly_core::Word;

use crate::language::HINDI_ENGLISH;
use crate::{AsrError, RawTranscript, Result, TranscribeOptions, TranscriptionEngine};

/// Batches are boosted so their peak reaches this (never attenuated) —
/// system-loopback audio routinely peaks below −12 dBFS. Shared with the
/// Groq engine so both tiers apply identical preprocessing.
pub(crate) const NORMALIZE_TARGET_PEAK: f32 = 0.85;
/// …but a nearly-silent batch is never boosted more than this (~30 dB).
pub(crate) const NORMALIZE_MAX_GAIN: f32 = 31.6;

#[derive(Clone)]
pub struct WhisperCppEngine {
    /// Path to whisper-cli(.exe).
    pub exe: PathBuf,
    /// Path to the GGML/GGUF model file.
    pub model: PathBuf,
    pub threads: usize,
    /// Pass `-ng` (--no-gpu) so a GPU-capable build (Metal on macOS, Vulkan
    /// on the pinned Windows build) decodes on CPU. False leaves the build's
    /// default untouched — identical invocation to before this flag existed.
    pub force_cpu: bool,
    /// The GPU to decode on, for the Vulkan build: a run that ends up anywhere
    /// else fails instead of passing as a GPU run, and one that hangs is
    /// stopped (`vulkan::run_limit`). `None` = the build's own default.
    pub device: Option<crate::vulkan::VulkanDevice>,
    /// Persist each completed batch next to the input wav and skip batches a
    /// previous run of the same plan already decoded (crate::checkpoint) —
    /// hours of finished ASR must survive a crash, restart, or failover.
    /// Off for short-lived callers (benchmarks, live captions).
    pub resume: bool,
}

#[async_trait::async_trait]
impl TranscriptionEngine for WhisperCppEngine {
    fn id(&self) -> &'static str {
        "whisper.cpp"
    }

    fn is_local(&self) -> bool {
        true
    }

    async fn transcribe(&self, wav_path: &Path, opts: &TranscribeOptions) -> Result<RawTranscript> {
        self.transcribe_with_progress(wav_path, opts, &|_| {}, &|| false)
            .await
    }

    async fn transcribe_with_progress(
        &self,
        wav_path: &Path,
        opts: &TranscribeOptions,
        on_progress: crate::TranscribeProgressFn<'_>,
        cancel: crate::CancelFn<'_>,
    ) -> Result<RawTranscript> {
        if opts.language.as_deref() == Some(HINDI_ENGLISH) {
            return crate::batch::transcribe_in_pieces(
                self.id(),
                &self.model,
                wav_path,
                opts,
                self.resume,
                HINDI_ENGLISH_PLAN,
                on_progress,
                cancel,
                |pieces, rate| async move { self.run_hindi_english(&pieces, rate).await },
            )
            .await;
        }
        crate::batch::transcribe_batched(
            self.id(),
            &self.model,
            wav_path,
            opts,
            self.resume,
            None,
            on_progress,
            cancel,
            |chunk, rate| async move {
                let decode = Decode {
                    language: opts.language.as_deref().unwrap_or("auto"),
                    max_context: opts.max_context,
                    prompt: opts.prompt.as_deref(),
                    ..Default::default()
                };
                let mut raw = self.run_whisper_cli(&[&chunk], rate, &decode).await?;
                Ok(raw.remove(0))
            },
        )
        .await
    }
}

/// Given to whisper with the Hindi pieces of a [`crate::language::HINDI_ENGLISH`]
/// recording: "Hello, in today's meeting we'll discuss the project's status
/// and next steps", in Devanagari with the English words in Latin script, so
/// that is how it goes on. Never with the English ones: in their quiet parts
/// whisper goes on in Hindi nobody spoke.
///
/// A prompt needs some context allowance (`-mc 0` discards it). It fits in 48
/// tokens (224 gave the same words), which leaves a bad window little room to
/// spread to the next.
/// A change here changes the words: change [`HINDI_ENGLISH_PLAN`] (part of the
/// checkpoint key) with it.
const HINDI_ENGLISH_PROMPT: &str =
    "नमस्ते, आज की meeting में हम project का status और next steps discuss करेंगे।";
const HINDI_ENGLISH_MAX_CONTEXT: i32 = 48;
const HINDI_ENGLISH_PLAN: &str = "1";

/// How one whisper-cli run decodes.
#[derive(Default)]
struct Decode<'a> {
    language: &'a str,
    /// Only find out the language; no words.
    detect_only: bool,
    max_context: Option<i32>,
    prompt: Option<&'a str>,
    /// Put the prompt before every 30 s window, not just the first, and hand
    /// it over as it is (see [`response_file`]).
    carry_prompt: bool,
}

/// whisper-cli's arguments: each of `wavs` is written to the output file at
/// the same place in `outs`.
fn cli_args(
    model: &Path,
    wavs: &[PathBuf],
    outs: &[PathBuf],
    threads: usize,
    decode: &Decode<'_>,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["-m".into(), model.into()];
    for wav in wavs {
        args.extend(["-f".into(), wav.into()]);
    }
    args.push("-oj".into());
    for out in outs {
        args.extend(["-of".into(), out.into()]);
    }
    // one word per JSON entry — the aligner needs word timestamps
    args.extend(["-ml", "1", "-sow", "-t"].map(Into::into));
    args.push(threads.max(1).to_string().into());
    args.extend(["-l".into(), decode.language.into()]);
    if decode.detect_only {
        args.push("-dl".into());
    }
    if let Some(max_context) = decode.max_context {
        // 0 disables cross-window text carryover, the fuel that lets one
        // hallucinated window poison the rest of a recording
        args.extend(["-mc".into(), max_context.to_string().into()]);
    }
    if decode.carry_prompt {
        args.push("--carry-initial-prompt".into());
    }
    if let Some(prompt) = decode.prompt {
        args.extend(["--prompt".into(), prompt.into()]);
    }
    args
}

/// whisper-cli reads its command line through the Windows code page, which
/// turns a Hindi prompt into question marks, but takes the same arguments as
/// bytes from a file, one a line (`whisper-cli @file`). `None` where argv is
/// UTF-8 anyway, and for every other run: their command line stays as it was.
fn response_file(args: &[std::ffi::OsString], decode: &Decode<'_>) -> Option<String> {
    (cfg!(windows) && decode.carry_prompt).then(|| {
        args.iter()
            .map(|a| format!("{}\n", a.to_string_lossy()))
            .collect()
    })
}

/// Which of the two a piece of a Hindi + English recording is, by the language
/// whisper detected. Hindi is often taken for Urdu, the same language to the
/// ear, or for one of its neighbours. Anything else is a short or quiet piece
/// it can't place, and English: that run invents the least on such audio.
fn is_hindi(detected: Option<&str>) -> bool {
    const HINDI_OR_NEAR: &[&str] = &["hi", "ur", "ne", "mr", "pa", "gu", "bn", "sd", "sa", "as"];
    detected.is_some_and(|l| HINDI_OR_NEAR.contains(&l))
}

impl WhisperCppEngine {
    /// Decode the pieces of one batch of a recording that mixes Hindi and
    /// English: find out which language each piece is in, then decode the
    /// English ones exactly as an English recording, and the Hindi ones as
    /// Hindi with a prompt.
    async fn run_hindi_english(
        &self,
        pieces: &[Vec<f32>],
        rate: u32,
    ) -> Result<Vec<RawTranscript>> {
        let all: Vec<&[f32]> = pieces.iter().map(Vec::as_slice).collect();
        let detect = Decode {
            language: "auto",
            detect_only: true,
            ..Default::default()
        };
        let mut results = self.run_whisper_cli(&all, rate, &detect).await?;
        let (hindi, english): (Vec<usize>, Vec<usize>) =
            (0..all.len()).partition(|&i| is_hindi(results[i].language.as_deref()));
        tracing::debug!(
            hindi = hindi.len(),
            english = english.len(),
            "language of each piece"
        );
        let as_english = Decode {
            language: "en",
            max_context: Some(0),
            ..Default::default()
        };
        let as_hindi = Decode {
            language: "hi",
            max_context: Some(HINDI_ENGLISH_MAX_CONTEXT),
            prompt: Some(HINDI_ENGLISH_PROMPT),
            carry_prompt: true,
            ..Default::default()
        };
        for (which, decode) in [(english, as_english), (hindi, as_hindi)] {
            if which.is_empty() {
                continue;
            }
            let chunks: Vec<&[f32]> = which.iter().map(|&i| all[i]).collect();
            let decoded = self.run_whisper_cli(&chunks, rate, &decode).await?;
            for (i, raw) in which.into_iter().zip(decoded) {
                results[i] = raw;
            }
        }
        for raw in &mut results {
            raw.language = Some(HINDI_ENGLISH.into());
        }
        Ok(results)
    }

    /// One whisper-cli invocation over prepared samples, one file for each of
    /// `pieces`; returns their parsed words, with timestamps relative to the
    /// given samples.
    async fn run_whisper_cli(
        &self,
        pieces: &[&[f32]],
        rate: u32,
        decode: &Decode<'_>,
    ) -> Result<Vec<RawTranscript>> {
        let mut outs = Vec::new();
        let mut wavs = Vec::new();
        for _ in pieces {
            let out =
                std::env::temp_dir().join(format!("flyonthewall-whisper-{}", uuid::Uuid::new_v4()));
            wavs.push(PathBuf::from(format!("{}.wav", out.display())));
            outs.push(out);
        }
        let jsons: Vec<PathBuf> = outs
            .iter()
            .map(|out| PathBuf::from(format!("{}.json", out.display())))
            .collect();
        let args_file = std::env::temp_dir().join(format!(
            "flyonthewall-whisper-{}.args",
            uuid::Uuid::new_v4()
        ));
        let temp = wavs.iter().chain(&jsons).chain([&args_file]);
        let _temp: Vec<_> = temp.cloned().map(crate::TempFile).collect();
        for (wav, samples) in wavs.iter().zip(pieces) {
            fly_audio::mix::write_wav_mono_16(wav, samples, rate)
                .map_err(|e| AsrError::Engine(format!("write chunk wav: {e}")))?;
        }

        // whisper-cli reads argv through the ANSI code page on Windows: a
        // non-ASCII profile folder must reach it as short/relative ASCII.
        let paths: Vec<&Path> = std::iter::once(&self.model)
            .chain(&wavs)
            .chain(&outs)
            .chain([&args_file])
            .map(PathBuf::as_path)
            .collect();
        let sp = fly_sidecar::prepare(&paths).map_err(AsrError::Engine)?;
        let (wav_args, rest) = sp.args[1..].split_at(wavs.len());
        let (out_args, args_file_arg) = rest.split_at(outs.len());
        let mut cmd = tokio::process::Command::new(&self.exe);
        if let Some(dir) = &sp.current_dir {
            cmd.current_dir(dir);
        }
        let mut args = cli_args(&sp.args[0], wav_args, out_args, self.threads, decode);
        if self.force_cpu {
            args.push("-ng".into());
        }
        if let Some(device) = &self.device {
            crate::vulkan::select(&mut cmd, &mut args, device);
        }
        // last: a response file only counts as the one argument there is
        if let Some(lines) = response_file(&args, decode) {
            std::fs::write(&args_file, lines)?;
            cmd.arg(format!("@{}", args_file_arg[0].display()));
        } else {
            cmd.args(args);
        }
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW (no console flash from the sidecar) |
            // BELOW_NORMAL_PRIORITY_CLASS: transcription is background work —
            // audio capture and the user's foreground apps must win the CPU,
            // never the decoder.
            cmd.creation_flags(0x0800_0000 | 0x0000_4000);
        }

        // Never a limit on the CPU: slow is all it can be.
        // All the pieces count: they share the run.
        let samples: usize = pieces.iter().map(|p| p.len()).sum();
        let audio = Duration::from_secs_f64(samples as f64 / f64::from(rate.max(1)));
        let limit = self
            .device
            .as_ref()
            .map(|_| crate::vulkan::run_limit(audio));
        let output = fly_sidecar::output_within(&mut cmd, limit)
            .await
            .map_err(|e| {
                AsrError::Engine(if e.kind() == std::io::ErrorKind::TimedOut {
                    format!("whisper-cli hung on the graphics card: {e}")
                } else {
                    format!("failed to launch whisper-cli: {e}")
                })
            })?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        log_device_lines(&stderr);
        if !output.status.success() {
            return Err(AsrError::Engine(format!(
                "whisper-cli exited with {}: {} {}",
                output.status,
                crate::vulkan::telling_lines(&stderr),
                stderr.chars().take(500).collect::<String>()
            )));
        }
        if let Some(device) = &self.device {
            crate::vulkan::check_used(&stderr, device).map_err(AsrError::Engine)?;
        }

        // bytes, not a string: the file is not always valid UTF-8 (see below)
        jsons
            .iter()
            .map(|json| parse_whisper_json(&std::fs::read(json)?))
            .collect()
    }
}

/// Surface whisper-cli's compute-device lines (Metal/Vulkan/CUDA init,
/// fallbacks) in our logs — the only evidence of which device actually
/// decoded. Debug level: one whisper-cli run per ≤2 min speech batch.
fn log_device_lines(stderr: &str) {
    for line in stderr.lines() {
        let l = line.trim();
        let lower = l.to_ascii_lowercase();
        if ["ggml_vulkan", "ggml_metal", "ggml_cuda"]
            .iter()
            .any(|m| lower.starts_with(m))
            || lower.contains("use gpu")
            || lower.contains("backends")
        {
            tracing::debug!("whisper device: {l}");
        }
    }
}

/// The parts of whisper-cli's `-oj` file we read.
#[derive(serde::Deserialize)]
struct WhisperJson {
    result: Option<WhisperResult>,
    #[serde(default)]
    transcription: Vec<WhisperEntry>,
}

#[derive(serde::Deserialize)]
struct WhisperResult {
    language: Option<String>,
}

#[derive(serde::Deserialize)]
struct WhisperEntry {
    offsets: Option<WhisperOffsets>,
    #[serde(default)]
    text: RawText,
}

#[derive(serde::Deserialize)]
struct WhisperOffsets {
    from: u64,
    to: u64,
}

/// A JSON string kept as bytes: serde_json only hands over a string holding
/// invalid UTF-8 when asked for bytes.
#[derive(Default)]
struct RawText(Vec<u8>);

impl<'de> serde::Deserialize<'de> for RawText {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Bytes;
        impl serde::de::Visitor<'_> for Bytes {
            type Value = RawText;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a string")
            }
            fn visit_bytes<E>(self, b: &[u8]) -> std::result::Result<RawText, E> {
                Ok(RawText(b.to_vec()))
            }
        }
        d.deserialize_bytes(Bytes)
    }
}

/// True when `bytes` stops in the middle of a UTF-8 character (and is valid
/// up to there), so the next entry may hold the rest of it.
fn ends_mid_character(bytes: &[u8]) -> bool {
    matches!(std::str::from_utf8(bytes), Err(e) if e.error_len().is_none())
}

/// Parse whisper-cli's `-oj` output (with `-ml 1 -sow`, each transcription
/// entry is one word).
///
/// Whisper's tokens are byte sequences: in scripts outside its common
/// vocabulary (Devanagari, for one) a character is spread over several
/// tokens, and an entry can end between them, which makes the file invalid
/// UTF-8. When the next entry holds the rest of the character, the two are
/// joined back into one word spanning both time ranges. When nothing does
/// (a decode window that ran out mid-character), the stray bytes are dropped
/// rather than failing the whole recording.
pub fn parse_whisper_json(json: &[u8]) -> Result<RawTranscript> {
    let parsed: WhisperJson =
        serde_json::from_slice(json).map_err(|e| AsrError::Engine(format!("bad JSON: {e}")))?;

    let mut words = Vec::new();
    let mut entries = parsed.transcription.into_iter().peekable();
    while let Some(entry) = entries.next() {
        let RawText(mut bytes) = entry.text;
        let mut offsets = entry.offsets;
        while ends_mid_character(&bytes) {
            let Some(rest) =
                entries.next_if(|n| n.text.0.first().is_some_and(|b| b & 0xC0 == 0x80))
            else {
                break;
            };
            bytes.extend_from_slice(&rest.text.0);
            offsets = match (offsets, rest.offsets) {
                (Some(a), Some(b)) => Some(WhisperOffsets {
                    from: a.from,
                    to: b.to.max(a.to),
                }),
                (a, b) => a.or(b),
            };
        }
        let raw = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).replace('\u{FFFD}', ""),
        };
        if crate::is_non_speech_token(&raw) {
            continue;
        }
        let text = crate::clean_word_text(&raw);
        if text.is_empty() {
            continue;
        }
        if let Some(WhisperOffsets { from, to }) = offsets {
            words.push(Word {
                text,
                start_ms: from,
                end_ms: to,
            });
        }
    }

    Ok(RawTranscript {
        language: parsed.result.and_then(|r| r.language),
        words: crate::drop_non_speech_spans(words),
        segments: vec![],
    })
}

/// Group speech spans into transcription batches: consecutive spans join a
/// batch until its total speech reaches `max_speech_ms`; a single span longer
/// than the cap gets its own batch (contiguous speech is never cut). Also
/// used by the Groq engine to prefer cutting uploads at speech gaps.
pub(crate) fn plan_batches(spans: &[SpeechSpan], max_speech_ms: u64) -> Vec<Vec<SpeechSpan>> {
    let mut batches: Vec<Vec<SpeechSpan>> = Vec::new();
    let mut current: Vec<SpeechSpan> = Vec::new();
    let mut current_ms = 0u64;
    for span in spans {
        let len = span.end_ms.saturating_sub(span.start_ms);
        if !current.is_empty() && current_ms + len > max_speech_ms {
            batches.push(std::mem::take(&mut current));
            current_ms = 0;
        }
        current.push(*span);
        current_ms += len;
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// After-each-batch progress points for a batch plan. The guarantees
/// consumers rely on: `done_ms` strictly increases, `total_ms` is constant,
/// and the final point is exactly `total_ms` — the UI reaches 100% with no
/// rounding drift. Empty for a silent recording (no batches). Extracted from
/// the decode loop so the accounting is testable without a whisper-cli.
pub(crate) fn cumulative_progress(batches: &[Vec<SpeechSpan>]) -> Vec<crate::TranscribeProgress> {
    let total_ms: u64 = batches
        .iter()
        .flatten()
        .map(|s| s.end_ms - s.start_ms)
        .sum();
    let mut done_ms = 0u64;
    batches
        .iter()
        .map(|batch| {
            done_ms += batch.iter().map(|s| s.end_ms - s.start_ms).sum::<u64>();
            crate::TranscribeProgress {
                done_ms,
                total_ms,
                quota_wait_ms: None,
                decoded_now: true,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch::MAX_BATCH_SPEECH_MS;
    use fly_audio::vad::{detect_speech_spans, VadConfig};

    fn span(start_s: u64, end_s: u64) -> SpeechSpan {
        SpeechSpan {
            start_ms: start_s * 1000,
            end_ms: end_s * 1000,
        }
    }

    #[test]
    fn no_spans_no_batches() {
        assert!(plan_batches(&[], 120_000).is_empty());
    }

    #[test]
    fn small_spans_share_one_batch() {
        let spans = vec![span(0, 10), span(20, 35), span(50, 70)];
        let batches = plan_batches(&spans, 120_000);
        assert_eq!(batches, vec![spans]);
    }

    #[test]
    fn batch_splits_before_overflow() {
        let spans = vec![span(0, 60), span(100, 150), span(200, 230)];
        let batches = plan_batches(&spans, 120_000);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0], vec![span(0, 60), span(100, 150)]); // 110s speech
        assert_eq!(batches[1], vec![span(200, 230)]);
    }

    #[test]
    fn oversized_span_gets_its_own_batch() {
        let spans = vec![span(0, 200), span(300, 310)];
        let batches = plan_batches(&spans, 120_000);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0], vec![span(0, 200)]);
        assert_eq!(batches[1], vec![span(300, 310)]);
    }

    /// Multi-batch input: progress must rise strictly, keep a constant
    /// total, and land on exactly 100% (no rounding drift at the end).
    #[test]
    fn progress_is_monotonic_and_ends_at_exactly_total() {
        let spans = vec![span(0, 60), span(100, 150), span(200, 230), span(400, 520)];
        let batches = plan_batches(&spans, 120_000);
        assert!(batches.len() >= 3, "test needs genuinely multi-batch input");
        let points = cumulative_progress(&batches);
        assert_eq!(points.len(), batches.len());
        let total: u64 = spans.iter().map(|s| s.end_ms - s.start_ms).sum();
        let mut prev = 0u64;
        for p in &points {
            assert_eq!(p.total_ms, total);
            assert!(p.done_ms > prev, "done_ms must strictly increase");
            prev = p.done_ms;
        }
        assert_eq!(points.last().unwrap().done_ms, total, "must end at 100%");
    }

    /// A silent recording (VAD finds no speech) plans no batches and yields
    /// no progress points; combined with the engine skipping the initial
    /// event when total is 0, consumers never see a 0/0 fraction.
    #[test]
    fn silent_recording_yields_no_progress_points() {
        assert!(cumulative_progress(&plan_batches(&[], 120_000)).is_empty());
    }

    /// Resume proof: with a checkpoint covering every batch of the plan, the
    /// engine must return the checkpointed words WITHOUT launching
    /// whisper-cli at all (the exe here doesn't exist — any decode attempt
    /// would error). This is the property that saves an 11-hour job from a
    /// post-ASR failure: the retry re-reads finished batches instead of
    /// re-decoding them.
    #[tokio::test]
    async fn completed_checkpoint_batches_resume_without_decoding() {
        let dir = tempfile::tempdir().unwrap();
        // 2s of clear tone at 16 kHz → exactly one speech span / one batch
        let rate = 16_000u32;
        let samples: Vec<f32> = (0..(2 * rate) as usize)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.4)
            .collect();
        let wav = dir.path().join("track.16k.wav");
        fly_audio::mix::write_wav_mono_16(&wav, &samples, rate).unwrap();
        let model = dir.path().join("model.bin");
        std::fs::write(&model, b"fake model").unwrap();

        // the same plan the engine will compute
        let spans = detect_speech_spans(&samples, rate, &VadConfig::default());
        let batches = plan_batches(&spans, MAX_BATCH_SPEECH_MS);
        assert!(!batches.is_empty(), "test wav must contain speech");
        let opts = TranscribeOptions {
            language: Some("en".into()),
            ..Default::default()
        };
        let key = crate::checkpoint::plan_key("whisper.cpp", "model.bin", Some("en"), &batches);
        let mut ckpt = crate::checkpoint::CheckpointFile::open(
            crate::checkpoint::checkpoint_path_for(&wav),
            key,
        );
        for _ in &batches {
            ckpt.push(crate::checkpoint::BatchResult {
                language: Some("en".into()),
                words: vec![Word {
                    text: "resumed".into(),
                    start_ms: 100,
                    end_ms: 300,
                }],
                engine: Some("whisper.cpp".into()),
            });
        }

        let engine = WhisperCppEngine {
            exe: dir.path().join("does-not-exist.exe"),
            model,
            threads: 1,
            force_cpu: true,
            device: None,
            resume: true,
        };
        let raw = engine
            .transcribe(&wav, &opts)
            .await
            .expect("fully-checkpointed run must not decode");
        assert_eq!(raw.words.len(), batches.len());
        assert_eq!(raw.words[0].text, "resumed");
        assert_eq!(raw.language.as_deref(), Some("en"));

        // ...and with resume off, the missing exe surfaces immediately —
        // proof the checkpoint is what rescued the run above.
        let engine = WhisperCppEngine {
            resume: false,
            ..engine
        };
        assert!(engine.transcribe(&wav, &opts).await.is_err());
    }

    /// Cancellation is checked before each batch decode: with cancel already
    /// requested the engine returns Cancelled without launching whisper-cli
    /// at all (the exe here doesn't exist — a decode attempt would surface a
    /// different error).
    #[tokio::test]
    async fn cancel_between_batches_aborts_without_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let rate = 16_000u32;
        let samples: Vec<f32> = (0..(2 * rate) as usize)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.4)
            .collect();
        let wav = dir.path().join("track.16k.wav");
        fly_audio::mix::write_wav_mono_16(&wav, &samples, rate).unwrap();
        let model = dir.path().join("model.bin");
        std::fs::write(&model, b"fake model").unwrap();

        let engine = WhisperCppEngine {
            exe: dir.path().join("does-not-exist.exe"),
            model,
            threads: 1,
            force_cpu: true,
            device: None,
            resume: false,
        };
        let err = engine
            .transcribe_with_progress(&wav, &TranscribeOptions::default(), &|_| {}, &|| true)
            .await
            .unwrap_err();
        assert!(matches!(err, AsrError::Cancelled), "{err:?}");
    }

    fn args_text(wavs: &[&str], outs: &[&str], decode: &Decode<'_>) -> String {
        let paths = |p: &[&str]| p.iter().map(PathBuf::from).collect::<Vec<_>>();
        cli_args(Path::new("m.bin"), &paths(wavs), &paths(outs), 8, decode)
            .iter()
            .map(|a| a.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The command line every language but Hindi + English has always had.
    #[test]
    fn one_language_command_line_is_unchanged() {
        let mut decode = Decode {
            language: "en",
            max_context: Some(0),
            ..Default::default()
        };
        assert_eq!(
            args_text(&["a.wav"], &["a"], &decode),
            "-m m.bin -f a.wav -oj -of a -ml 1 -sow -t 8 -l en -mc 0"
        );
        // live captions: detected, with the last words as the prompt
        assert!(response_file(&[], &decode).is_none());
        decode.language = "auto";
        decode.max_context = None;
        decode.prompt = Some("so far");
        assert_eq!(
            args_text(&["a.wav"], &["a"], &decode),
            "-m m.bin -f a.wav -oj -of a -ml 1 -sow -t 8 -l auto --prompt so far"
        );
    }

    /// Several pieces load the model once, and the prompt reaches each window.
    #[test]
    fn pieces_share_one_command_line() {
        let decode = Decode {
            language: "auto",
            max_context: Some(48),
            prompt: Some("p"),
            carry_prompt: true,
            ..Default::default()
        };
        assert_eq!(
            args_text(&["a.wav", "b.wav"], &["a", "b"], &decode),
            "-m m.bin -f a.wav -f b.wav -oj -of a -of b -ml 1 -sow -t 8 -l auto -mc 48 \
             --carry-initial-prompt --prompt p"
        );
        let detect = Decode {
            language: "auto",
            detect_only: true,
            ..Default::default()
        };
        assert_eq!(
            args_text(&["a.wav", "b.wav"], &["a", "b"], &detect),
            "-m m.bin -f a.wav -f b.wav -oj -of a -of b -ml 1 -sow -t 8 -l auto -dl"
        );
        // as a file on Windows: one argument a line, the prompt intact
        let hindi = Decode {
            prompt: Some(HINDI_ENGLISH_PROMPT),
            ..decode
        };
        let args = cli_args(Path::new("m.bin"), &[], &[], 8, &hindi);
        let file = response_file(&args, &hindi);
        assert_eq!(file.is_some(), cfg!(windows));
        if let Some(file) = file {
            assert!(file.starts_with("-m\nm.bin\n"));
            assert!(file.ends_with(&format!("--prompt\n{HINDI_ENGLISH_PROMPT}\n")));
        }
    }

    /// Urdu is how whisper often hears Hindi; what it can't place is English.
    #[test]
    fn each_piece_is_hindi_or_english() {
        for hindi in ["hi", "ur", "mr"] {
            assert!(is_hindi(Some(hindi)), "{hindi}");
        }
        for english in [Some("en"), Some("cy"), Some("nn"), None] {
            assert!(!is_hindi(english), "{english:?}");
        }
        // `-dl` writes the language and no words
        let found = br#"{"result": {"language": "ur"}, "transcription": []}"#;
        let found = parse_whisper_json(found).unwrap();
        assert!(is_hindi(found.language.as_deref()) && found.words.is_empty());
    }

    #[test]
    fn parses_word_entries_and_skips_blanks() {
        let json = r#"{
            "result": {"language": "en"},
            "transcription": [
                {"offsets": {"from": 0, "to": 150}, "text": ""},
                {"offsets": {"from": 150, "to": 370}, "text": " Good"},
                {"offsets": {"from": 370, "to": 1000}, "text": " morning"},
                {"offsets": {"from": 1000, "to": 2040}, "text": " everyone."}
            ]
        }"#;
        let t = parse_whisper_json(json.as_bytes()).unwrap();
        assert_eq!(t.language.as_deref(), Some("en"));
        assert_eq!(t.words.len(), 3);
        assert_eq!(t.words[0].text, "Good");
        assert_eq!(t.words[0].start_ms, 150);
        assert_eq!(t.words[2].end_ms, 2040);
    }

    /// `-oj` output from (from, to, text bytes) entries, written the way
    /// whisper-cli writes it: raw bytes, no UTF-8 repair.
    fn word_json(entries: &[(u64, u64, &[u8])]) -> Vec<u8> {
        let mut out = br#"{"result": {"language": "hi"}, "transcription": ["#.to_vec();
        for (i, (from, to, text)) in entries.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            out.extend(
                format!(r#"{{"offsets": {{"from": {from}, "to": {to}}}, "text": ""#).bytes(),
            );
            out.extend_from_slice(text);
            out.extend(br#""}"#);
        }
        out.extend(b"]}");
        out
    }

    fn spans(t: &RawTranscript) -> Vec<(&str, u64, u64)> {
        t.words
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms))
            .collect()
    }

    /// "\u{939}\u{948}" is e0 a4 b9 e0 a5 88: cut it after every byte, across
    /// two entries and across six, and the word and its full time range
    /// come back.
    #[test]
    fn characters_split_across_entries_are_rejoined() {
        let word = " \u{939}\u{948}".as_bytes();
        for cut in 2..word.len() {
            if std::str::from_utf8(&word[..cut]).is_ok() {
                continue; // a whole-character cut is two valid entries
            }
            let json = word_json(&[
                (0, 100, b" Print"),
                (100, 200, &word[..cut]),
                (200, 350, &word[cut..]),
                (350, 500, b" Layout"),
            ]);
            assert!(std::str::from_utf8(&json).is_err());
            let t = parse_whisper_json(&json).unwrap();
            assert_eq!(
                spans(&t),
                vec![
                    ("Print", 0, 100),
                    ("\u{939}\u{948}", 100, 350),
                    ("Layout", 350, 500)
                ],
                "cut at byte {cut}"
            );
            assert_eq!(t.language.as_deref(), Some("hi"));
        }

        // one character over three entries
        let json = word_json(&[(0, 10, b" \xe0"), (10, 20, b"\xa4"), (20, 30, b"\xb9")]);
        let t = parse_whisper_json(&json).unwrap();
        assert_eq!(spans(&t), vec![("\u{939}", 0, 30)]);
    }

    /// The shape seen in real output: a 30 s window ends mid-character and
    /// the next window starts afresh, so the rest never arrives. The stray
    /// bytes go, the words around them stay.
    #[test]
    fn unfinished_character_is_dropped_not_fatal() {
        let json = word_json(&[
            (29_000, 30_000, " \u{906}\u{909}\u{91f}".as_bytes()),
            (30_000, 30_000, b" \xe0\xa4"),
            (30_000, 30_200, b""),
            (30_200, 30_410, b" Print"),
            (30_410, 30_900, "\u{0939}\u{0948}".as_bytes()),
            (30_900, 31_000, b" ok\xe0\xa4"),
        ]);
        let t = parse_whisper_json(&json).unwrap();
        assert_eq!(
            spans(&t),
            vec![
                ("\u{906}\u{909}\u{91f}", 29_000, 30_000),
                ("Print", 30_200, 30_410),
                ("\u{939}\u{948}", 30_410, 30_900),
                ("ok", 30_900, 31_000),
            ]
        );
    }

    #[test]
    fn bad_json_is_an_engine_error() {
        assert!(parse_whisper_json(b"not json").is_err());
    }
}
