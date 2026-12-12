# Speech to text: GPU choice, spoken language, Parakeet, model size

Date: 2026-12-12. Status: discovery, for review. Base: v2.5.2 (`main` 6f6bd188).

## Decisions

| Question | Decision | Confidence |
|---|---|---|
| Which GPU | Pick by name: the dedicated GPU first, then the built-in one, then the CPU. Settings can override | High |
| Hindi + English | New mode: detect the language per piece of at most 28 s, allow only Hindi or English, add a mixed-script prompt. Not `-l hi`, not `-l auto` | Good on one public set; no meeting audio with Hindi tested |
| Parakeet for English | Not changed this release | Existing data only |
| Smaller model files | No new files. The shipped files are already quantized | High for English |

## How this was measured

- Laptop: i7-12700H (20 threads), Intel Iris Xe, RTX 3050 Laptop 4 GB, plugged in, balanced power plan. whisper.cpp v1.9.5 (the app's pinned CPU and Vulkan builds), 8 threads as in the app.
- **The machine was busy.** Other builds kept the CPU at 48-81% before runs, and CPU and GPU share a power budget. All times are pessimistic, the CPU ones most. Compare them with each other, not with other reports.
- English: two 10-minute AMI excerpts (CC BY 4.0), ES2004a headset and TS3003a distant mic, through the app's own engine code (voice detection, 120 s batches, peak normalization).
- Hindi + English: OpenSLR SLR104 test set (MUCS 2021, CC BY-SA 4.0), six clips of 134-145 s from six recordings ("cs1" to "cs6", 14 min). These are software tutorials read by one speaker, not meetings. Plus "mix" (288 s: Hindi-English, English meeting, Hindi-English, English meeting), an English-only clip (150 s) and 90 s of noise and hum.
- WER for Hindi + English counts an English word as right in either script ("लेआउट" = "layout"), by fuzzy matching. "Strict" WER needs the same script as the reference. The references themselves mix scripts, so strict numbers overstate errors.
- The per-piece runs cut audio at quiet points without the app's voice detection. One run per cell unless stated.

## 1. Which GPU

### What was found

Listing. `whisper-cli` has no list option, but it prints its Vulkan devices before it reads the model. Giving it an unreadable model file (100 zero bytes) and any small WAV prints the list and exits with code 3:

```
ggml_vulkan: 0 = Intel(R) Iris(R) Xe Graphics (Intel Corporation) | uma: 1 | ...
ggml_vulkan: 1 = NVIDIA GeForce RTX 3050 Laptop GPU (NVIDIA) | uma: 0 | ...
```

| Method | Time | Gives |
|---|---|---|
| whisper-cli with an unreadable model | **0.8-1.0 s** (4 runs, busy machine) | index, name, dedicated or built-in (`uma: 0` / `1`), exactly as whisper sees them |
| whisper-cli with a real model | 11-38 s | the same |
| DXGI through the `windows` crate (already a dependency) | 0.04 s | name, memory, vendor. Names matched Vulkan's. No Vulkan index |

Device selection:

| Case | Result |
|---|---|
| No `-dev` | device 0, the built-in GPU here |
| `-dev 1` | the RTX 3050 |
| `-dev 2`, `5`, `99` or `-1` | "no GPU found", **runs on the CPU, exit code 0** |
| `GGML_VK_VISIBLE_DEVICES=1` | only the RTX is visible and it becomes device 0; `-dev 1` then means the CPU |
| `GGML_VK_VISIBLE_DEVICES=7` | no Vulkan devices, CPU, exit code 0 |

An out-of-range index means the CPU, not device 0 (checked with `-dev 99`: model in CPU memory, 6.9 s encode, "no GPU found"). The only evidence of the device used is the line `whisper_backend_init_gpu: using Vulkan<n> backend`.

Speed, large-v3-turbo q5_0, 590 s of audio:

| Device | Wall time | Realtime | WER | Peak GPU memory |
|---|---|---|---|---|
| RTX 3050 (dedicated) | 70, 74, 77 s | **8.0x** | 21.9 | 0.9 GB |
| Iris Xe (built-in, used today) | 180, 177 s | 3.3x | 22.3 | shared RAM |
| CPU | 921 s (one run, CPU at 94%) | 0.64x | 25.2 | - |

The first run ever on a device compiles shaders: about 20 s once.

Memory, on the 4 GB card:

| Case | Result |
|---|---|
| Turbo with a local 8B chat model loaded (2.4 GB of it on the GPU) | Finished, 7.9 s vs 7.1 s alone |
| Two large-v3 runs at once (2-3 GB each) | Both finished, exit 0. Windows paged GPU memory |
| Allocation refused on purpose | stderr says `ErrorOutOfDeviceMemory` and `Device memory allocation of size N failed.`, then the process crashes |

So a full card usually means slower, not failed. A real refusal was only seen when forced.

Other users of the GPU: live captions run the CPU build on Windows, and diarization runs on the CPU, so neither is affected. Parakeet's Vulkan build is not shipped and takes the same `-dev`. The speed test uses the same engine with no device, so every stored result on a two-GPU laptop describes the built-in GPU.

### Decision

1. `gpu::list_devices`: the unreadable-model probe, off the UI path at launch, cached. Re-run before each transcription (about 1 s) because an index can change.
2. Automatic order: dedicated GPUs, then built-in ones, then the CPU. With several dedicated GPUs, most memory first (DXGI), then list order.
3. The id is the driver name, with `#2` for a second identical card. Never store an index.
4. Pass `-dev <index>` and remove `GGML_VK_VISIBLE_DEVICES` from the child's environment, for both the probe and the run. An old workaround variable then does no harm.
5. After each batch, read the "using Vulkan" line. If a GPU tier ran without it, treat that as a GPU failure (`init`). Today it is silent.
6. Fallback in Automatic: dedicated GPU, **built-in GPU**, CPU. The built-in one was about 5x faster than the CPU here. A named GPU falls back straight to the CPU. Finished batches are kept, as today.
7. The speed test measures each listed GPU and the CPU on the same sample. A GPU slower than the CPU leaves the chain. Extra cost here: about 20 s, once.

## 2. Spoken language

### Results: WER %, large-v3-turbo q5_0 (strict WER in brackets)

| Clip | `-l en` (today) | `-l hi` | `-l auto` (app, per 120 s batch) | auto per 28 s | 28 s, Hindi/English only | **same + prompt** |
|---|---|---|---|---|---|---|
| mix | 31.6 (34.9) | 67.4 (73.6) | 61.0 (66.4) | 34.1 (44.4) | 28.2 (40.9) | **23.0 (27.4)** |
| cs1 | - | 27.8 (37.5) | 27.8 (37.5) | 59.5 (64.5) | 29.8 (40.8) | 29.5 (40.5) |
| cs2 | 47.9 (58.1) | 24.2 (41.1) | 24.2 (41.1) | 17.0 (29.4) | 17.0 (29.4) | 18.1 (30.9) |
| cs3 | 70.9 (76.4) | 9.1 (19.4) | 9.1 (19.4) | 55.0 (63.1) | 13.9 (35.0) | 10.0 (19.1) |
| cs5 | - | 19.0 (30.3) | 27.5 (38.0) | 40.5 (66.5) | 18.0 (47.2) | 11.3 (17.3) |
| cs1, 2, 3, 5 average | - | 20.0 (32.1) | 22.2 (34.0) | 43.0 (55.9) | 19.7 (38.1) | **17.2 (27.0)** |
| cs4 | - | 18.5 | 18.5 | 18.5 | same as left | not run |
| cs6 (nearly all Hindi) | - | 31.4 | 31.4 | 32.9 | same as left | not run |
| English only | - | **83.3** | 25.2 | 26.1 | same as left | not run |

What happens:

- **`-l hi` destroys English speech.** On stretches of plain English the model loops on invented Hindi words ("कर दो कर दो कर दो…"). It only looks fine when every sentence has Hindi in it.
- **`-l auto` fails the same way**, because the app makes one call per 120 s of speech and whisper detects once per call, from its first 30 s.
- **Detection per 28 s piece got the language of every piece right, except that it often calls Hindi "Urdu"** (up to 4 of 7 pieces), which writes Arabic script. So "Detect automatically" must not be offered as the answer for Hindi. Re-running those pieces as Hindi fixes it.
- **`-l en` translates or drops Hindi**: 35-90% of the Hindi words are lost.

The prompt. The app passes none, and one would be ignored anyway: `-mc 0` discards it. With `-mc 48 --carry-initial-prompt` it applies to every window while almost no decoded text is carried over. The prompt used: "नमस्ते, आज की meeting में हम project का status और next steps discuss करेंगे।" It did not leak into any transcript. Two of five clips did not change (cs1, cs2); the other three improved clearly.

What the transcript looks like: Hindi in Devanagari. English sentences in Latin script. English words inside Hindi sentences come out in either script, sometimes both in one sentence; the prompt moves them towards Latin ("print layout option पर click करें"). Never romanized Hindi.

Other models, same method without the prompt:

| Model | mix | cs3 | cs5 | Time for mix |
|---|---|---|---|---|
| large-v3-turbo q5_0 | 28.2 | 13.9 | 18.0 | 46 s |
| large-v3 q5_0 | 25.1 | 9.7 | 27.1 | not comparable (busy) |
| small q5_1 (Fast, live captions; `-l hi`) | 84.0 | - | - | - (cs2: 51.3) |

Large-v3 is not clearly better. **Small is not usable for Hindi**: Fast quality must switch to turbo for this language, and captions will be poor.

Noise and hum: every setting invents a few words in 90 s ("Thank you.", "झाल"). Hindi is no worse than English. The app's loop guard still applies.

Speed: 37-46 s for the 288 s mix, 6-8x realtime.

Groq accepts `language=hi` and a prompt of up to 224 tokens, per its documentation. It has no two-language mode, and `hi` would break English the same way. Not tested.

### Decision

"Hindi + English" is its own mode, value `hi-en`:

1. Group speech into pieces of at most 28 s (instead of 120 s). Pass the pieces of a batch to one `whisper-cli` call (several `-f`), so the model loads once. Language `auto`, `-mc 48 --carry-initial-prompt --prompt <text>`.
2. Pieces detected as anything but Hindi or English run again as `hi` in a second call.
3. Local only in the first version. With Groq on, these meetings run on this computer, and the stage text says so.
4. Quality "Fast" uses turbo for this language. Parakeet never runs for it.
5. The default stays English. Every other language keeps today's path unchanged.

"Hindi" alone adds nothing over this mode, so leave it out of the menu.

### Fixed now: the Hindi crash

Committed on the branch as `0955917`. whisper-cli can end a word entry in the middle of a character. It happened in about a quarter of the raw runs checked, each time where a decode window ran out, so the missing bytes never come. The reader now takes bytes, joins neighbours that share a character, and drops bytes that nothing completes. Tests cover a cut at every byte, one character over three entries, and the exact shape seen in real output.

## 3. Parakeet for English

No new run; these are the committed AMI results (four meetings, two microphones each).

| | Whisper turbo, Vulkan | Parakeet, CPU | Parakeet, Vulkan (not shipped) |
|---|---|---|---|
| Mean WER | 31.1 | 29.8 | 29.7 |
| Mean WER with speakers | 42.1 | 40.4 | 40.3 |
| Realtime | 10-32x | **5.4-8.7x** | 10-35x |
| Failed gates | - | IS1009a headset (WER 22.4 vs 21.1), speakers on 2 files | same |

**Decision: not changed this release.** The gain is about 1 point, two gates fail, the files predate a fix that should help Parakeet, and it adds a 669 MB download.

Where it looks worth it: computers with no usable GPU. Parakeet ran at 5-9x realtime on this CPU against 0.64x for turbo. The two were measured at different loads, so confirm side by side first. Then offer it as the Automatic engine for English on CPU-only computers, not as a visible engine choice.

## 4. Disk space

The app already ships only quantized files.

| Model | Size | WER headset | WER distant mic | Time (headset) | Peak GPU memory |
|---|---|---|---|---|---|
| **turbo q5_0 (default)** | 574 MB | 21.9 | 48.6 | 77 s | 0.9 GB |
| turbo q8_0 | 874 MB | 22.0 | 49.0 | 67 s | 1.2 GB |
| turbo f16 | 1,625 MB | 22.2 | 48.3 | 113 s | 1.9 GB |
| large-v3 q5_0 (Maximum quality) | 1,081 MB | 23.1 | 51.3 | 128 s | 2.9 GB |
| medium q5_0 | 539 MB | 24.5 | 51.6 | 66 s | 1.3 GB |
| small q5_1 (Fast, captions) | 190 MB | 27.9 | 49.6 | 36 s | 0.6 GB |
| small q8_0 | 264 MB | 24.7 | 52.5 | 44 s | 0.6 GB |

**Decision: no smaller files and no "smaller model" notice.** q5_0 loses nothing against f16.

What fills 2.9 GB is three files the default setup doesn't use: large-v3, medium and Parakeet, 2,289 MB together. "Free up space" already removes them when no setting needs them. After that, turbo and small remain: 764 MB.

Follow-up for the owner: Maximum quality was not better than turbo here (two excerpts), yet it is twice the size and slower. Consider retiring it and medium from the picker. A larger test should come first.

## 5. Plan: small pull requests, in order

| # | Change | Files | Tests |
|---|---|---|---|
| 1 | Hindi reader fix (done). Add: "।" ends a sentence when assigning speakers | `fly-asr/whisper_cpp.rs`, `fly-core/align.rs` | done; one for "।" |
| 2 | Device list and choice: probe and parser, `gpu_device` on the engine (`-dev`, variable removed), "using Vulkan" check, Automatic order, settings migration | `gpu.rs`, `whisper_cpp.rs`, `asr_commands.rs`, small edits in `pipeline.rs` | parser on captured text (one GPU, two, duplicates, none); choice table; migration; a GPU tier that ran on the CPU is a failure |
| 3 | Failure policy: failure classes, no permanent CPU pin, per-device speed test, built-in GPU as second tier | `gpu.rs`, `whisper_cpp.rs`, `pipeline.rs` (`local_tier_specs`) | classify canned stderr; memory failure never pins; two in a row pin; pins expire; chain order |
| 4 | Language mode: `hi-en` in the engine, resume key, Groq and Fast rules; `meetings.language`, job language, manifest field | `fly-asr` (`lib`, `batch`, `whisper_cpp`, `checkpoint`), `fly-storage` (migration, manifest), `scheduler.rs`, `pipeline.rs` | 28 s grouping; Urdu becomes Hindi; resume key differs; old manifests load; NULL follows the setting |
| 5 | Captions use a language only when chosen for the meeting | `live.rs` (a few lines) | explicit, unset, `hi-en` |
| 6 | Settings, note chip, re-run dialog, import line | frontend | per the UX spec |

2 and 4 are independent. 3 needs 2. 5 and 6 need 4. PRs 2 to 5 touch `pipeline.rs`, `scheduler.rs` or `live.rs` lightly, because other work is in progress there.

### Failure policy (PR 3)

| Class | Found by | What happens |
|---|---|---|
| `oom` | `ErrorOutOfDeviceMemory`, or `Device memory allocation of size` | Next tier finishes this run. Never pins |
| `device_lost` | `ErrorDeviceLost` | Next tier. Pins after two runs in a row |
| `init` | no "using Vulkan" line | Next tier. Pins after two runs in a row |
| `other` | any other error | Next tier. Pins after two runs in a row |

A pin belongs to one device and model, and ends after 7 days, on an app update, when the device list or choice changes, or on "Test again". A failed speed test counts as one failure, not a pin. Search the whole stderr for these strings: the app keeps only its first 500 characters today, which would miss them. Also fix `reason.truncate(300)` in `record_runtime_failure`, which panics if it cuts a non-English character.

### Settings and storage

| Key or column | Type | Default | Migration |
|---|---|---|---|
| `asr.gpu_device` | `auto`, `cpu` or a device id | `auto` | `asr.use_gpu=false` becomes `cpu`. Keep writing `asr.use_gpu` for older versions |
| `asr.gpu_devices` | JSON list, cache | none | - |
| `asr.gpu_bench` | JSON map, key `<device id>\|<model id>` | none | the old single record is dropped |
| `asr.gpu_fault` | JSON or none | none | - |
| `asr.language` | `en`, `hi-en`, `auto` or an ISO code | `en` | a stored `hi` stays valid and shows as Hindi + English |
| `meetings.language` | text, nullable | NULL: follows `asr.language` | additive |
| `transcription_jobs.language` | text, nullable | NULL | additive; written to the meeting when the transcript is saved |
| manifest `language` | optional | absent | no version change |

## 6. What the Settings screen receives

`get_asr_settings` gains:

```ts
hardware: {
  choice: "auto" | "cpu" | string;            // saved choice; string = device id
  detection: "pending" | "ready" | "failed";  // pending: first second after launch, no cache yet
  devices: { id: string; name: string; kind: "dedicated" | "built_in"; memory_mb: number | null }[];
  auto_device: string | null;                 // what Automatic uses now; null = CPU
  choice_missing: boolean;                    // the named GPU isn't in the list
  bench: { device_id: string; model_id: string; verdict: "gpu" | "cpu";
           gpu_secs: number | null; cpu_secs: number | null; tested_at: string }[];
  fault: { device_id: string; device_name: string; kind: "oom" | "device_lost" | "init" | "other";
           finished_on: "cpu" | "gpu"; pinned: boolean; at: string } | null;
};
language: { value: string; options: { value: string; label: string }[] };
```

`set_asr_settings` gains `gpu_device: string` and `language: string`. An unknown device id is accepted (the card may come back); an unknown language is an error. `memory_mb` is for ordering only; the spec doesn't show it. `gpu_available: false` (Intel Macs) keeps today's line and no menu. On macOS `devices` is empty and the choices are `auto` and `cpu`.

| Command or event | Shape |
|---|---|
| `retest_gpu()` | clears test results and pins; the test runs before the next transcript |
| `asr:hardware` (event) | the `hardware` object, when detection ends or a fault changes |
| `set_meeting_language(meeting_id, language \| null)` | saves at once; error `"busy"` while that meeting is waiting or transcribing |
| `enqueue_transcription(meeting_id, language?)` | saves the language only once the new transcript is saved |
| `pipeline:progress` detail | "Out of graphics memory. Continuing on {the built-in graphics \| the CPU}, which takes longer."; "Hindi + English is transcribed on this computer" when Groq is on |

Errors: detection failed (`failed`, empty list): show "No graphics card found", transcripts use the CPU. No fault or missing card ever stops a transcript.

### Changes to ask of the UX spec

1. "Detecting" lasts about a second and only before a list is cached.
2. The fault lines say "the CPU finished it". In Automatic it may be the built-in GPU: use `finished_on`.
3. The out-of-memory line will be rare on Windows. Keep it, low priority.
4. "Test again": the helper becomes "Runs before your next transcript."
5. "Hindi + English: Keeps both languages when people switch between them" holds between sentences and speakers. Add: "Hindi is written in Devanagari. English words may appear in either script."
6. "Detect automatically": warn that Hindi may come out as Urdu.
7. For Hindi + English with Fast quality or Groq, say that it uses the Balanced model on this computer.
8. Remove section 5 (smaller speech models).

## 7. Not verified

- Hindi in a real meeting: several speakers, far microphone, phone-quality audio. SLR104 is clean, read speech. Test one consented recording before release.
- The `hi-en` mode inside the app: it was prototyped in a script, without the app's voice detection.
- People switching language within one 28 s piece, where both sides are full sentences. The piece gets one language.
- AMD and Intel Arc GPUs, desktops with two dedicated cards, and the fallback to the built-in GPU after a real failure.
- Hindi through Groq.
- Whether `-mc 48` covers the whole prompt or cuts it. Count the tokens in PR 4.

## 8. Open questions for the owner

1. Hindi + English with Groq on: run it on this computer (proposed), or test Groq first?
2. Retire Maximum quality and medium after a larger test?
3. May Parakeet become the Automatic engine on computers without a GPU, after a side-by-side run?
