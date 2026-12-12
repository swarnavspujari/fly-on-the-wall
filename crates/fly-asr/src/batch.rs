//! The VAD-batched decode loop shared by the local sidecar engines
//! (whisper.cpp, parakeet): adaptive VAD splits the recording into speech
//! spans (long silence/noise never reaches a decoder), spans are grouped
//! into ≤ [`MAX_BATCH_SPEECH_MS`] batches, each batch is stitched,
//! peak-normalized and handed to the engine's `decode`, and word timestamps
//! are mapped back to the original timeline. Checkpointing, progress and
//! cooperative cancellation live here so every engine gets them identically.
//! Public so the accuracy harness's bench-only engines chunk audio exactly
//! like the shipped ones.

use std::future::Future;
use std::path::Path;

use fly_audio::vad::{detect_speech_spans, map_to_original, stitch_spans, SpeechSpan, VadConfig};
use fly_core::Word;

use crate::whisper_cpp::{
    cumulative_progress, plan_batches, NORMALIZE_MAX_GAIN, NORMALIZE_TARGET_PEAK,
};
use crate::{AsrError, CancelFn, RawTranscript, Result, TranscribeOptions, TranscribeProgressFn};

/// Cap on the speech content of one sidecar invocation. Batching many short
/// spans into one call amortizes model load; the cap keeps single
/// invocations bounded (and inside Parakeet's ~400 s encoder context).
pub const MAX_BATCH_SPEECH_MS: u64 = 120_000;

/// Cap on one piece of a recording whose language is found piece by piece
/// ([`transcribe_in_pieces`]). Whisper detects a language once per file, from
/// its first 30 s, and writes at most about 220 tokens per 30 s window. Hindi
/// takes several tokens a letter: at 28 s, dense speech ran into that limit
/// and the rest of the window was lost.
pub const MAX_PIECE_SPEECH_MS: u64 = 15_000;

/// What one `decode` covers: the pieces of speech that make up one batch.
/// Each piece is stitched, normalized and decoded on its own.
type Batch = Vec<Vec<SpeechSpan>>;

/// Run `decode` over every speech batch of `wav_path`. `decode` gets the
/// normalized batch samples and their rate and returns words timed relative
/// to those samples. `engine_id` + the model's file name key the checkpoint,
/// so a resumed run never mixes batches from a different engine or model.
/// `max_span_ms` additionally cuts any single speech span longer than that
/// at its quietest point (engines whose decoder has a hard context limit);
/// `None` keeps contiguous speech whole, as whisper always has.
#[allow(clippy::too_many_arguments)]
pub async fn transcribe_batched<F, Fut>(
    engine_id: &str,
    model: &Path,
    wav_path: &Path,
    opts: &TranscribeOptions,
    resume: bool,
    max_span_ms: Option<u64>,
    on_progress: TranscribeProgressFn<'_>,
    cancel: CancelFn<'_>,
    decode: F,
) -> Result<RawTranscript>
where
    F: Fn(Vec<f32>, u32) -> Fut,
    Fut: Future<Output = Result<RawTranscript>>,
{
    run_batches(
        engine_id,
        model,
        wav_path,
        opts,
        resume,
        |spans, samples, rate| {
            let spans = match max_span_ms {
                Some(max_ms) => split_long_spans(&spans, samples, rate, max_ms),
                None => spans,
            };
            let batches = plan_batches(&spans, MAX_BATCH_SPEECH_MS);
            let language = opts.language.as_deref();
            let key = crate::checkpoint::plan_key(engine_id, &model_tag(model), language, &batches);
            (batches.into_iter().map(|b| vec![b]).collect(), key)
        },
        on_progress,
        cancel,
        |mut pieces, rate| {
            let raw = decode(pieces.pop().expect("a batch here is one piece"), rate);
            async move { Ok(vec![raw.await?]) }
        },
    )
    .await
}

/// Like [`transcribe_batched`] for an engine that finds the language itself,
/// piece by piece: `decode` gets a batch as pieces of at most
/// [`MAX_PIECE_SPEECH_MS`] and returns one result for each, in order, timed
/// relative to its piece. `plan` names how the engine decodes them: part of
/// the checkpoint key, with the layout of the pieces.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn transcribe_in_pieces<F, Fut>(
    engine_id: &str,
    model: &Path,
    wav_path: &Path,
    opts: &TranscribeOptions,
    resume: bool,
    plan: &str,
    on_progress: TranscribeProgressFn<'_>,
    cancel: CancelFn<'_>,
    decode: F,
) -> Result<RawTranscript>
where
    F: Fn(Vec<Vec<f32>>, u32) -> Fut,
    Fut: Future<Output = Result<Vec<RawTranscript>>>,
{
    run_batches(
        engine_id,
        model,
        wav_path,
        opts,
        resume,
        |spans, samples, rate| {
            let batches = plan_pieces(&spans, samples, rate);
            let key = pieces_key(
                engine_id,
                &model_tag(model),
                opts.language.as_deref(),
                plan,
                &batches,
            );
            (batches, key)
        },
        on_progress,
        cancel,
        decode,
    )
    .await
}

/// Cut speech into pieces of at most [`MAX_PIECE_SPEECH_MS`], at pauses where
/// there are any, and group them into batches of the usual size.
fn plan_pieces(spans: &[SpeechSpan], samples: &[f32], rate: u32) -> Vec<Batch> {
    let spans = split_long_spans(spans, samples, rate, MAX_PIECE_SPEECH_MS);
    let mut batches: Vec<Batch> = Vec::new();
    let mut in_last = 0;
    for piece in plan_batches(&spans, MAX_PIECE_SPEECH_MS) {
        let ms = speech_ms(&piece);
        match batches.last_mut() {
            Some(last) if in_last + ms <= MAX_BATCH_SPEECH_MS => last.push(piece),
            _ => {
                batches.push(vec![piece]);
                in_last = 0;
            }
        }
        in_last += ms;
    }
    batches
}

/// [`crate::checkpoint::plan_key`] over the pieces, plus how they are grouped
/// (a checkpoint holds one entry per batch) and decoded (`plan`).
fn pieces_key(
    engine_id: &str,
    model_tag: &str,
    language: Option<&str>,
    plan: &str,
    batches: &[Batch],
) -> String {
    let pieces: Vec<Vec<SpeechSpan>> = batches.iter().flatten().cloned().collect();
    let groups: Vec<String> = batches.iter().map(|b| b.len().to_string()).collect();
    format!(
        "{}|{}|{plan}",
        crate::checkpoint::plan_key(engine_id, model_tag, language, &pieces),
        groups.join("+")
    )
}

fn speech_ms(spans: &[SpeechSpan]) -> u64 {
    spans.iter().map(|s| s.end_ms - s.start_ms).sum()
}

fn model_tag(model: &Path) -> String {
    model
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The decode loop itself. `plan` turns the recording's speech spans into
/// batches and the key their checkpoint is kept under.
#[allow(clippy::too_many_arguments)]
async fn run_batches<F, Fut>(
    engine_id: &str,
    model: &Path,
    wav_path: &Path,
    opts: &TranscribeOptions,
    resume: bool,
    plan: impl FnOnce(Vec<SpeechSpan>, &[f32], u32) -> (Vec<Batch>, String),
    on_progress: TranscribeProgressFn<'_>,
    cancel: CancelFn<'_>,
    decode: F,
) -> Result<RawTranscript>
where
    F: Fn(Vec<Vec<f32>>, u32) -> Fut,
    Fut: Future<Output = Result<Vec<RawTranscript>>>,
{
    if !model.exists() {
        return Err(AsrError::ModelMissing(model.display().to_string()));
    }
    if !wav_path.exists() {
        return Err(AsrError::BadAudio(wav_path.display().to_string()));
    }

    let (samples, rate) = fly_audio::mix::read_wav_mono(wav_path)
        .map_err(|e| AsrError::BadAudio(format!("{}: {e}", wav_path.display())))?;
    let spans = detect_speech_spans(&samples, rate, &VadConfig::default());
    let (batches, key) = plan(spans, &samples, rate);
    let progress = cumulative_progress(&batches.iter().map(|b| b.concat()).collect::<Vec<_>>());
    let total_speech_ms = progress.last().map_or(0, |p| p.total_ms);
    tracing::debug!(
        engine = engine_id,
        file = %wav_path.file_name().unwrap_or_default().to_string_lossy(),
        spans = batches.iter().flatten().flatten().count(),
        speech_ms = total_speech_ms,
        total_ms = samples.len() as u64 * 1000 / rate.max(1) as u64,
        "vad segmentation"
    );

    let mut words = Vec::new();
    let mut language = None;
    let mut ckpt = resume.then(|| {
        crate::checkpoint::CheckpointFile::open(
            crate::checkpoint::checkpoint_path_for(wav_path),
            key,
        )
    });
    let resumed = ckpt.as_ref().map(|c| c.resumed()).unwrap_or_default();
    if !resumed.is_empty() {
        tracing::info!(
            engine = engine_id,
            resumed = resumed.len(),
            total = batches.len(),
            "resuming transcription from ASR checkpoint"
        );
    }
    // Initial 0% so the UI shows progress before the first — possibly
    // minutes-long — batch completes. A silent recording (no speech)
    // emits nothing: there is no work to report a fraction of.
    if total_speech_ms > 0 {
        on_progress(crate::TranscribeProgress {
            done_ms: 0,
            total_ms: total_speech_ms,
            quota_wait_ms: None,
            decoded_now: false,
        });
    }
    for (i, (batch, progress)) in batches.iter().zip(progress).enumerate() {
        if let Some(done) = resumed.get(i) {
            language = language.or_else(|| done.language.clone());
            words.extend(done.words.iter().cloned());
            on_progress(crate::TranscribeProgress {
                decoded_now: false,
                ..progress
            });
            continue;
        }
        // between batches is the cheap place to abort: everything decoded
        // so far is already checkpointed
        if cancel() {
            return Err(AsrError::Cancelled);
        }
        let mut chunks = Vec::with_capacity(batch.len());
        let mut maps = Vec::with_capacity(batch.len());
        for piece in batch {
            let (mut chunk, map) = stitch_spans(&samples, rate, piece)
                .map_err(|e| AsrError::BadAudio(e.to_string()))?;
            fly_audio::mix::normalize_peak(&mut chunk, NORMALIZE_TARGET_PEAK, NORMALIZE_MAX_GAIN);
            chunks.push(chunk);
            maps.push(map);
        }
        let mut batch_language = None;
        let mut mapped: Vec<Word> = Vec::new();
        for (raw, map) in decode(chunks, rate).await?.into_iter().zip(&maps) {
            batch_language = batch_language.or(raw.language);
            mapped.extend(raw.words.into_iter().map(|mut w| {
                w.start_ms = map_to_original(w.start_ms, map);
                w.end_ms = map_to_original(w.end_ms, map);
                w
            }));
        }
        if let Some(c) = ckpt.as_mut() {
            c.push(crate::checkpoint::BatchResult {
                language: batch_language.clone(),
                words: mapped.clone(),
                engine: Some(engine_id.to_string()),
            });
        }
        language = language.or(batch_language);
        words.extend(mapped);
        on_progress(progress);
    }

    Ok(RawTranscript {
        language: language.or_else(|| opts.language.clone()),
        words,
        segments: vec![],
    })
}

/// Analysis frame for picking a cut point inside an over-long span.
const CUT_FRAME_MS: u64 = 20;
/// Shortest piece a split may leave behind.
const MIN_PIECE_MS: u64 = 1_000;

/// Cut every span longer than `max_ms` into pieces of at most `max_ms`,
/// each cut placed at the lowest-energy 20 ms frame in the last quarter of
/// the allowed length — inside a breath or pause wherever the speech has
/// one, so a cut rarely lands mid-word. Shorter spans pass through as-is.
pub fn split_long_spans(
    spans: &[SpeechSpan],
    samples: &[f32],
    rate: u32,
    max_ms: u64,
) -> Vec<SpeechSpan> {
    let per_ms = rate as u64 / 1000;
    let energy = |from_ms: u64| -> f64 {
        let a = ((from_ms * per_ms) as usize).min(samples.len());
        let b = (((from_ms + CUT_FRAME_MS) * per_ms) as usize).min(samples.len());
        samples[a..b]
            .iter()
            .map(|x| (*x as f64) * (*x as f64))
            .sum()
    };
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        let mut start = span.start_ms;
        while span.end_ms - start > max_ms {
            let lo = start + max_ms * 3 / 4;
            // never leave a sliver: the piece after the cut keeps at least
            // MIN_PIECE_MS (a ~15 ms tail would otherwise reach the engine
            // on its own)
            let hi = (start + max_ms - CUT_FRAME_MS).min(span.end_ms.saturating_sub(MIN_PIECE_MS));
            let hi = hi.max(lo);
            let mut best = (hi, f64::INFINITY);
            let mut at = lo;
            while at <= hi {
                let e = energy(at);
                if e < best.1 {
                    best = (at, e);
                }
                at += CUT_FRAME_MS;
            }
            let cut = best.0 + CUT_FRAME_MS / 2;
            out.push(SpeechSpan {
                start_ms: start,
                end_ms: cut,
            });
            start = cut;
        }
        out.push(SpeechSpan {
            start_ms: start,
            end_ms: span.end_ms,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start_ms: u64, end_ms: u64) -> SpeechSpan {
        SpeechSpan { start_ms, end_ms }
    }

    #[test]
    fn short_spans_are_untouched() {
        let spans = vec![span(0, 5_000), span(9_000, 19_000)];
        assert_eq!(split_long_spans(&spans, &[], 16_000, 10_000), spans);
    }

    /// A 25 s span with a quiet dip at 8.5 s is cut there (inside the last
    /// quarter of the 10 s cap), and every piece respects the cap and the
    /// pieces tile the original span exactly.
    #[test]
    fn long_span_is_cut_at_the_quiet_point() {
        let rate = 16_000u32;
        let mut samples = vec![0.5f32; 25 * rate as usize];
        let dip = (8_500 * 16) as usize;
        samples[dip..dip + 320].fill(0.0);
        let pieces = split_long_spans(&[span(0, 25_000)], &samples, rate, 10_000);
        assert_eq!(pieces[0], span(0, 8_510));
        assert!(pieces.iter().all(|p| p.end_ms - p.start_ms <= 10_000));
        assert_eq!(pieces.first().unwrap().start_ms, 0);
        assert_eq!(pieces.last().unwrap().end_ms, 25_000);
        assert!(pieces.windows(2).all(|w| w[0].end_ms == w[1].start_ms));
    }

    /// A span just over the cap (cap + 15 ms) splits into two real pieces,
    /// not a full piece plus a 15 ms sliver.
    #[test]
    fn no_sliver_tail() {
        let rate = 16_000u32;
        let samples = vec![0.5f32; 11 * rate as usize];
        let pieces = split_long_spans(&[span(0, 10_015)], &samples, rate, 10_000);
        assert_eq!(pieces.len(), 2);
        assert!(pieces
            .iter()
            .all(|p| p.end_ms - p.start_ms >= MIN_PIECE_MS - CUT_FRAME_MS));
        assert!(pieces.iter().all(|p| p.end_ms - p.start_ms <= 10_000));
    }

    /// Every piece fits whisper's detection window, the pieces hold all the
    /// speech in order, and batches stay within the usual size.
    #[test]
    fn pieces_are_short_and_cover_all_the_speech() {
        let samples = vec![0.5f32; 16 * 200_000];
        let spans = [
            span(0, 8_000),
            span(12_000, 18_000),
            span(30_000, 34_000),
            span(40_000, 190_000),
        ];
        let batches = plan_pieces(&spans, &samples, 16_000);
        assert!(batches.len() > 1 && batches[0].len() > 1);
        for batch in &batches {
            assert!(batch.iter().map(|p| speech_ms(p)).sum::<u64>() <= MAX_BATCH_SPEECH_MS);
            assert!(batch.iter().all(|p| speech_ms(p) <= MAX_PIECE_SPEECH_MS));
        }
        // the cut is at the pause that fits, not in the middle of speech
        assert_eq!(batches[0][0], spans[..2]);
        assert_eq!(batches[0][1][0], spans[2]);
        let flat: Vec<_> = batches.iter().flatten().flatten().collect();
        assert_eq!(
            flat.iter().map(|s| s.end_ms - s.start_ms).sum::<u64>(),
            168_000
        );
        assert!(flat.windows(2).all(|w| w[0].end_ms <= w[1].start_ms));
        assert!(plan_pieces(&[], &samples, 16_000).is_empty());
    }

    #[test]
    fn piece_keys_track_language_layout_grouping_and_plan() {
        let (a, b) = (vec![span(0, 10_000)], vec![span(20_000, 30_000)]);
        let key = |language, plan, batches: &[Batch]| {
            pieces_key("whisper.cpp", "m", Some(language), plan, batches)
        };
        let together = [vec![a.clone(), b.clone()]];
        let base = key("hi-en", "1", &together);
        assert_eq!(base, key("hi-en", "1", &together));
        let apart = [vec![a.clone()], vec![b.clone()]];
        let one_piece = [vec![[a.clone(), b].concat()]];
        for other in [
            key("en", "1", &together),
            key("hi-en", "2", &together),
            key("hi-en", "1", &apart),
            key("hi-en", "1", &one_piece),
            key("hi-en", "1", &[vec![a]]),
        ] {
            assert_ne!(base, other);
        }
    }

    /// 70 s of tone in two blocks: each piece's words land at the piece's
    /// place in the recording, in order, and a second run takes them from the
    /// checkpoint without decoding.
    #[tokio::test]
    async fn words_of_each_piece_land_on_the_recordings_timeline() {
        let rate = 16_000u32;
        let mut samples = vec![0.0f32; 74 * rate as usize];
        for (from, to) in [(2, 32), (34, 72)] {
            for (i, s) in samples[from * rate as usize..to * rate as usize]
                .iter_mut()
                .enumerate()
            {
                *s = (i as f32 * 0.17).sin() * 0.4;
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("t.wav");
        fly_audio::mix::write_wav_mono_16(&wav, &samples, rate).unwrap();
        let model = dir.path().join("m.bin");
        std::fs::write(&model, b"m").unwrap();
        let opts = TranscribeOptions {
            language: Some("hi-en".into()),
            ..Default::default()
        };
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let decode = |pieces: Vec<Vec<f32>>, rate: u32| {
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                Ok(pieces
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let ms = p.len() as u64 * 1000 / rate as u64;
                        assert!(ms <= MAX_PIECE_SPEECH_MS);
                        let word = |text: String, start_ms, end_ms| Word {
                            text,
                            start_ms,
                            end_ms,
                        };
                        RawTranscript {
                            language: Some("hi-en".into()),
                            words: vec![
                                word(format!("first{i}"), 0, 200),
                                // whisper's last word can run past the audio
                                word(format!("last{i}"), ms - 200, ms + 500),
                            ],
                            segments: vec![],
                        }
                    })
                    .collect())
            }
        };
        let run = || {
            transcribe_in_pieces(
                "whisper.cpp",
                &model,
                &wav,
                &opts,
                true,
                "1",
                &|_| {},
                &|| false,
                decode,
            )
        };
        let raw = run().await.unwrap();
        assert_eq!(raw.language.as_deref(), Some("hi-en"));
        assert!(raw.words.len() >= 6, "{:?}", raw.words);
        assert!(raw.words.iter().all(|w| w.start_ms <= w.end_ms));
        assert!(raw.words.windows(2).all(|w| w[0].end_ms <= w[1].start_ms));
        assert!(raw.words[0].start_ms >= 1_000 && raw.words.last().unwrap().end_ms > 70_000);
        let decoded = runs.load(std::sync::atomic::Ordering::SeqCst);
        let again = run().await.unwrap();
        assert_eq!(again.words.len(), raw.words.len());
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), decoded);
    }

    /// The graphics card gives up (or a recording pauses the run) after a
    /// batch: the engine that takes over, or the same one later, starts at the
    /// next batch.
    #[tokio::test]
    async fn finished_batches_of_pieces_survive_a_failure_and_a_pause() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let rate = 16_000u32;
        let mut samples = vec![0.0f32; 310 * rate as usize];
        for (i, s) in samples[rate as usize * 2..].iter_mut().enumerate() {
            *s = (i as f32 * 0.17).sin() * 0.4;
        }
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("t.wav");
        fly_audio::mix::write_wav_mono_16(&wav, &samples, rate).unwrap();
        let model = dir.path().join("m.bin");
        std::fs::write(&model, b"m").unwrap();
        let opts = TranscribeOptions {
            language: Some("hi-en".into()),
            ..Default::default()
        };
        // decodes until `works` batches are done, then fails
        let run = |works: usize, stop_after: usize| {
            let (wav, model, opts) = (&wav, &model, &opts);
            async move {
                let done = AtomicUsize::new(0);
                let result = transcribe_in_pieces(
                    "whisper.cpp",
                    model,
                    wav,
                    opts,
                    true,
                    "1",
                    &|_| {},
                    &|| done.load(SeqCst) >= stop_after,
                    |pieces, _| {
                        let ok = done.load(SeqCst) < works;
                        done.fetch_add(usize::from(ok), SeqCst);
                        async move {
                            if !ok {
                                return Err(AsrError::Engine("device lost".into()));
                            }
                            let silent = RawTranscript {
                                language: None,
                                words: vec![],
                                segments: vec![],
                            };
                            Ok(vec![silent; pieces.len()])
                        }
                    },
                )
                .await;
                (result.map(|_| ()), done.into_inner())
            }
        };
        let (failed, done) = run(1, 99).await;
        assert!(matches!(failed, Err(AsrError::Engine(_))));
        assert_eq!(done, 1);
        let (paused, done) = run(99, 1).await;
        assert!(matches!(paused, Err(AsrError::Cancelled)));
        assert_eq!(done, 1);
        let (finished, done) = run(99, 99).await;
        assert!(finished.is_ok());
        assert_eq!(done, 1, "only the batch that was left");
    }
}
