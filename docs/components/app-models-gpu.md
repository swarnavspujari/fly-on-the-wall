# Artifacts, GPU selection and hardware detection (`app-models-gpu`)

> Layer: backend feature (src-tauri). Described at main `82b7edf` (v2.4.0).
> In flight: model cleanup ("Free up space", `model_cleanup.rs`, v2.5) adds `model_storage_report` and `delete_model_files`, described below. #86 (merged) added `ENGINE_MODELS` (Parakeet TDT 0.6B v3 weights from huggingface.co, SHA-256 pinned) outside `registry()`, plus `engine_artifact`, `ensure_engine_model`, `PARAKEET_CLI_NAME`, `parakeet_cli_beside`, and split `ensure_with` into `ensure_artifact`. By design, `download_model` and `artifact()` never resolve the new ids. The Parakeet weights (`ggml-org/parakeet-GGUF` on huggingface.co, pinned by commit and SHA-256) are downloaded only when the pipeline enables Parakeet.

## Purpose
`models.rs` is the artifact manager: every sidecar binary (whisper.cpp, the Vulkan whisper build, sherpa-onnx, ffmpeg, Ollama) and every model weight (whisper ggml files, pyannote, CAM++) is downloaded on first use into `<data_dir>`, streamed with progress, accepted only if its SHA-256 matches a pin in source, and extracted in-process with path, link and size checks. `gpu.rs` decides which graphics card, if any, post-meeting transcription runs on with the pinned Vulkan build (Windows): the one the user named, or the first that a one-time speed test found faster than the CPU. `hw.rs` detects RAM, cores and GPU to recommend an ASR tier. `model_cleanup.rs` reports what each downloaded artifact takes on disk and whether the saved settings use it, and deletes the unused ones plus download leftovers (Settings › Models on this computer).

The default **local LLM** (Ollama) is a separate rule from the ASR tier here: it follows installed memory, not `hw.rs`'s `recommended_tier`, and lives in `local_models.rs` ([app-ollama](app-ollama.md), [LOCAL-MODEL-DEFAULT](../LOCAL-MODEL-DEFAULT.md)): 15 GB or more → `qwen3.5:9b`, 11–15 GB → `llama3.1`, below → `qwen3.5:4b`, never switching an existing install.

## Files it owns
- `src-tauri/src/models.rs` — artifact registry and pins (`TOOLS` per OS, `MODELS`), `ensure*`, `tool_installed`, `find_on_path`, `best_installed_asr_model`, download / verify / mirror fallback, staged install, pruning, `sweep_stale_downloads`, in-process zip / tar extraction; 34 tests.
- `src-tauri/src/gpu.rs` — the saved choice (`Choice`, `choice`, `set_choice`), speed tests, failures and pauses, `Hardware` (what Settings shows), `retest`, the macOS pin (`GpuBench`, `stored`), `is_apple_silicon` (macOS). `gpu/rules.rs`: pure rules (device list and ids, Automatic order, taking over an older version's result) and the unit tests. `gpu/vulkan.rs` (Windows): `refresh_devices`, `plan`, the speed test; 3 tests.
- `src-tauri/src/hw.rs` — `HwInfo`, `detect` (sysinfo + `nvidia-smi` + PowerShell/WMI), `hw.cache`, `default_model_for_tier`. No tests.
- `src-tauri/src/model_cleanup.rs` — "Free up space": `Usage` (in-use rules from settings and activity), `build_report`, the leftover scan, `remove_contained` (renames folders aside first), `sweep_partly_deleted` (launch), `delete_requested`, the `model_storage_report` / `delete_model_files` commands; 18 tests.
- `src-tauri/src/asr_commands.rs:401-417` — the `download_model` command only (the rest of that file belongs to [app-pipeline](app-pipeline.md)).

## Surface area
### Public API
**models.rs** (callers: `pipeline.rs`, `live.rs`, `scheduler.rs`, `import_commands.rs`, `screen_commands.rs`, `asr_commands.rs`, `ollama.rs`, `lib.rs`)
- Types: `Artifact { id, display, url, sha256, bytes, kind, dest_rel, probe_rel }`, `ArtifactKind::{File, Archive}`, `ModelProgress { id, downloaded, total, stage, error }`, `ProgressSink`, `DownloadEffort::{Full, SingleAttempt}` (`models.rs:12-34`, `388-395`, `596-604`).
- Registry: `registry()`, `artifact(id)` (`models.rs:270-276`); `WHISPER_ENGINE_ID = "whisper-bin"`, `WHISPER_CLI_NAMES` (`models.rs:281-282`).
- Resolution: `ensure(progress, data_dir, id)`, `ensure_with(…, effort)` (`models.rs:608-767`); `ensure_tool` / `ensure_tool_with` — installed managed copy → PATH → managed download → "`<name>` is not installed — `<guidance>`" (`models.rs:338-381`); `installed_path` (probe file exists) (`models.rs:383-386`); `tool_installed` (`models.rs:300-307`); `find_on_path` (also `/opt/homebrew/bin`, `/usr/local/bin` on macOS) (`models.rs:314-333`).
- `best_installed_asr_model(data_dir, wanted)` — largest installed whisper model at or below the wanted one, else the smallest larger one (`models.rs:405-422`; used by `pipeline.rs:403`).
- `sweep_stale_downloads(data_dir, max_age)` — called once per launch with 1 h (`startup.rs:210-220`) (`models.rs:432-466`).
- Markers shared with `scheduler.rs:80-81` and `frontend/src/pipelineNotice.ts:36`: `ENGINE_MISSING_MARKER = "is not installed"`, `DOWNLOAD_FAILED_MARKER = "download failed for"` (`models.rs:292-293`).
- `NO_HF_MIRROR_ENV = "FLYONTHEWALL_NO_HF_MIRROR"` (`models.rs:472`).

**gpu.rs** (callers: `pipeline.rs:235`, `pipeline.rs:672`, `pipeline.rs:1242-1272`, `pipeline.rs:1314`, `asr_commands.rs:306-311`, `asr_commands.rs:372-381`)
- Setting keys `DEVICE_KEY`, `USE_GPU_KEY`, `DEVICES_KEY`, `TESTS_KEY`, `FAILURES_KEY`, `BENCH_KEY`; `VULKAN_TOOL_ID = "whisper-bin-vulkan"`; `PIN_AFTER` (2 runs), `PIN_FOR` (7 days).
- `choice`, `set_choice`, `enabled`, `retest`, `devices`, `hardware`, `record_runtime_failure(key, error, finished_on_gpu)`, `record_success(key)`, `stored`.
- `is_apple_silicon()` — `sysctlbyname("hw.optional.arm64")`, any failure = Intel = CPU (`gpu.rs:92-120`, macOS only).
- `off_notice`, `dismiss_off_notice`, `blames_gpu(error)`; `GpuEngine`: whisper on one GPU of a plan, looked up again by id after a failure (Windows).
- `refresh_devices(state)` → the GPUs, in the order Automatic tries them; `plan(state, on_model, notify, PlanRequest)` → `Plan { tiers: Vec<GpuTier { exe, device, key }>, failed, failures }`, best first, no tiers = CPU (Windows only).

**hw.rs** (callers: `startup.rs:205`, `asr_commands.rs:257-268`, `pipeline.rs:229-230`, `pipeline.rs:327`, `pipeline.rs:387`)
- `HwInfo { ram_gb, cpu_cores, gpu_name, vram_mb, recommended_tier }`, `CACHE_KEY = "hw.cache"`, `cached`, `detect_and_cache`, `detect`, `default_model_for_tier(tier, max_quality)` (`hw.rs:12-140`).
- Tier rule: VRAM ≥ 8,192 MB or (RAM ≥ 16 GB and ≥ 12 cores) → `best`; RAM ≤ 8.5 GB → `light`; else `balanced` (`hw.rs:60-66`). `light` → `ggml-small-q5_1`, others → `ggml-large-v3-turbo-q5_0`, max quality → `ggml-large-v3-q5_0` (`hw.rs:130-140`).

### Tauri commands
| Command | Arguments | Returns | Called from (UI) |
|---|---|---|---|
| `download_model` | `id: String` (any `registry()` id) | `Result<String, String>` — installed probe path | `ui-app-shell` (`App.tsx:744`, engine install from the notice), `ui-settings` (`SettingsModal.tsx:545` model downloads, `SettingsModal.tsx:597` Ollama runtime install), via `api.downloadModel` (`api.ts:161`) |
| `model_storage_report` | none | `Result<ModelStorageReport, String>`: `artifacts[]` (`id`, `display`, `installed`, `size_on_disk`, `download_bytes`, `in_use` "Used for …", `note`, `can_delete`, `blocked`), `leftovers[]` and `unrecognised[]` (`path`, `bytes`, `kind`, `label`), `reclaimable_bytes`, `busy` | `ui-settings` (`ModelsOnComputer.tsx`, on open and whenever the saved transcript settings reload), via `api.modelStorageReport` |
| `delete_model_files` | `ids: Vec<String>`, `paths: Vec<String>` | `Result<DeleteOutcome, String>`: `freed_bytes`, `removed[]`, `skipped[]` (in use now or gone), `failed[]`, `report`. Refused while recording, transcribing or installing | `ui-settings` (`ModelsOnComputer.tsx`: per-row Delete sends one id; Free up sends what its confirm listed), via `api.deleteModelFiles` |

`download_model` has no gate beyond the id being in the registry (`asr_commands.rs:403-417`): the webview can start any pinned download, including the 1.6 GB Ollama runtime. devMock mirrors it (`devMock.ts:1381-1387`) but returns `""` instead of a path and emits no `model:progress`.

**What "in use" means** (`model_cleanup.rs` `use_phrases`, from the same settings and code paths that use the files):
- whisper model: the one the pipeline asks for (`asr.model_id`, else `hw::default_model_for_tier(tier, asr.max_quality)`; tier `cloud` = backing up Groq), and while that one isn't on disk, the stand-in `best_installed_asr_model` would pick; Whisper small while `live.enabled` isn't `"false"` (live captions, `live::LIVE_MODEL`). Queued and scheduled (re-)transcriptions read the same settings when they start, so they need nothing more.
- whisper.cpp CPU engine, sherpa-onnx, pyannote, CAM++: always (the CPU engine anchors every chain; diarization runs on every transcription).
- Vulkan build: unless the hardware choice is CPU only (`asr.use_gpu` is `"false"`). Parakeet weights: while `asr.engine` (or `FLYONTHEWALL_ASR_ENGINE`) says `parakeet`; listed only once downloaded.
- ffmpeg: while a screen recording runs or a staged import hasn't transcribed (`Storage::staged_imports_waiting`); and while `video_store::needs_ffmpeg` says the video storage job needs it (a job or estimate runs, or imported videos keep only their audio) (`Usage::video_job`, set in `read_usage`). Otherwise it's deletable and downloads again on the next screen recording, import or video poster.
- The Ollama runtime isn't listed (it lives under Ask and Enhance); `models/ollama` is never scanned.

**Leftovers** (deletable, known patterns only): `<name>.deleting-<ms>` folders an earlier delete moved aside but couldn't finish; `<id>.download.<pid>.<n>` temps at the data-dir root (not this process's while younger than 1 h); `<dest>.partial` staging folders; anything but the current entry in a versioned tool folder (`bin/whisper*/`, `bin/sherpa/`, `bin/ffmpeg/`, the same rule as the launch prune); an install root whose probe is missing; `models/asr/ggml-*.bin` and `models/diarize/*.onnx` / `sherpa-onnx-pyannote-segmentation-*` that no current entry uses. Everything else under `bin/` and `models/` is **Not recognised**: listed with its size, never deleted.

### Events
| Event | Emits / listens | Payload | Counterpart |
|---|---|---|---|
| `model:progress` | Emitted by `download_model` (`asr_commands.rs:408-413`); the same `ModelProgress` sink is passed by pipeline, scheduler, live, import, screen, embeddings and Ollama code | `{ id, downloaded, total, stage: "downloading" \| "verifying" \| "extracting" \| "done" \| "error", error }` (throttled to one per 200 ms while downloading, `models.rs:560-569`) | `App.tsx:450` (`setModelProgress`), shown in Settings |
| `pipeline:progress` (details) | `gpu::plan`'s `notify` narrates the speed test ("one-time GPU speed test…", "GPU 12 s vs CPU 30 s — …"), a GPU that failed it, and a chosen GPU that isn't there | string detail | Owned by [app-pipeline](app-pipeline.md) |
| `asr:hardware` | `startup.rs`, when the launch listing of GPUs is done (Windows) | none | `SettingsModal.tsx` re-reads `get_asr_settings` |

### Settings keys
| Key (or prefix) | Read / write | Webview-settable? (`is_webview_setting_key`) | Meaning |
|---|---|---|---|
| `hw.cache` | R/W (`hw.rs:24-41`; also `asr_commands.rs:267`) | No | JSON `HwInfo` from the last detection; refreshed in the background each launch |
| `asr.gpu_device` | R/W (`gpu::choice`, `set_choice`) | No | `"auto"` (default), `"cpu"`, or a GPU's id: its driver name, plus `#2` for a second one of the same name |
| `asr.use_gpu` | R/W, same functions | No | Before `asr.gpu_device`; `"false"` = CPU only. Still written for older versions, and wins when the two disagree |
| `asr.gpu_devices` | R/W (`gpu/vulkan.rs`) | No | The last GPU list, JSON |
| `asr.gpu_tests` | R/W; cleared by `retest_gpu` | No | JSON map `<gpu id>\|<model id>` → speed test |
| `asr.gpu_failures` | R/W; cleared by `retest_gpu` and by a new choice | No | JSON map, same keys → latest failure, how many in a row, pause, what finished the recording (a GPU's id, `cpu` or `cloud`) |
| `asr.gpu_off` | R/W (`rules::set_off`); cleared when a GPU is used again, by `retest_gpu` and by a new choice | No | JSON `GpuOff { cause, device, seen }`: why no GPU is left although one was wanted (`download`, `damaged`, `listing`, `failed`). The same reason again keeps `seen` |
| `asr.gpu_repaired` | R/W (`rules::claim_repair`); cleared likewise | No | When the incomplete Vulkan build was last downloaded again (Unix ms) |
| `asr.gpu_bench` | R/W | No | The macOS pin per model. On Windows only read once, from an older version: kept when there is one GPU, dropped otherwise |
| env `FLYONTHEWALL_NO_HF_MIRROR` | R (`models::hf_mirror_disabled`) | n/a | Any value but empty / `"0"` disables the hf-mirror.com fallback |

### Database
| Table | Columns | Read / write |
|---|---|---|
| `settings` | key, value (`hw.cache`, `asr.use_gpu`, `asr.gpu_*`) | R/W |

### Files and directories written
- `<data_dir>/<id>.download.<pid>.<n>` — per-attempt temp download (`models.rs:625-630`); removed on failure, renamed (file) or deleted after extraction (archive); stale ones (untouched ≥ 1 h) swept at launch (`models.rs:440-465`).
- `<data_dir>/bin/<tool>/…` — tool installs: `bin/whisper/v1.9.5`, `bin/whisper-vulkan/v1.9.5`, `bin/sherpa`, `bin/ffmpeg`, `bin/ollama` (`models.rs:47-202`). Staged in `<dest>.partial`, then promoted entry by entry, probe-holding entry last (`models.rs:784-874`).
- **Deleted on request** (`delete_model_files`): an unused artifact's install root (the file; `bin/<tool>/<version>`; the extracted folder inside `models/diarize`) and listed leftovers, through `remove_contained` only. A folder is first renamed aside to `<name>.deleting-<ms>` in one step: if a file in it is in use (Windows) the rename fails and nothing is touched; otherwise the install path is gone at once, so a half-finished removal can't leave a probe that reads as installed. What the removal can't finish is swept at launch (`startup.rs`).
- Superseded installs under `bin/<whisper|whisper-vulkan|ffmpeg|sherpa>/` are **deleted** after a successful install and at each launch sweep (never following links) (`models.rs:880-935`).
- `<data_dir>/models/asr/ggml-*.bin`, `<data_dir>/models/diarize/{sherpa-onnx-pyannote-segmentation-3-0/, campplus.onnx}` (`models.rs:206-267`).
- `%TEMP%/flyonthewall-gpu-bench-<pid>.wav` (Windows) — up to 60 s of speech cut from the meeting being transcribed, deleted after the speed test. It is outside `<data_dir>`: a crash mid-test leaves meeting audio in the system temp folder, where "Delete all my data" and audio retention don't look (inferred).
- `%TEMP%/flyonthewall-gpu-list-<pid>-<time>.bin` (Windows) — 64 zero bytes, deleted after listing the GPUs.

### Network egress
All downloads are HTTPS GET, 8 s connect / 30 s read timeouts, no overall timeout (`models.rs:668-672`). Acceptance is the SHA-256 pin, never the host. GitHub and Hugging Face redirect to their CDNs (inferred).

| Host | When | Gate (consent / keep-local / user action) |
|---|---|---|
| `github.com/ggml-org/whisper.cpp` (release `b5454`) | Windows CPU whisper engine, first transcription or engine install | None beyond starting a transcription / clicking Install |
| `github.com/swarnavspujari/fly-on-the-wall` (`tools-whisper-v1.9.5`, `tools-whisper-vulkan-v1.9.5`) | macOS whisper engine; Windows Vulkan build on the first post-meeting transcription with `asr.use_gpu` on (default) | `asr.use_gpu` (Windows Vulkan); none for the macOS engine |
| `github.com/k2-fsa/sherpa-onnx` | sherpa CLI (all OS) and the pyannote / CAM++ models, first diarization | Transcription |
| `github.com/BtbN/FFmpeg-Builds` | ffmpeg (Windows, Linux), first screen recording or media import | User action |
| `github.com/ollama/ollama` | Ollama runtime (Windows 1.6 GB v0.40.13, macOS 129 MB v0.31.2) | User clicks Install in Settings (`download_model("ollama-bin")`) |
| `huggingface.co/ggerganov/whisper.cpp` | Whisper weights (small, medium, large-v3-turbo, large-v3) | Transcription, or Settings download |
| `hf-mirror.com` (community proxy, not affiliated) | Only after both huggingface.co attempts fail (`models.rs:482-494`; docs/MODELS.md "Download sources") | Opt-out via `FLYONTHEWALL_NO_HF_MIRROR` |

Keep-local doesn't apply: nothing about the user's meetings is sent. Downloads go out under the user's IP whenever the artifact is missing.

### External processes
| Process | When | Notes |
|---|---|---|
| `nvidia-smi --query-gpu=name,memory.total --format=csv,noheader,nounits` | `hw::detect`: each launch in the background (`startup.rs:198-209`), or on the first `get_asr_settings` before the cache exists | Resolved from PATH; spawned **without** `CREATE_NO_WINDOW` (`hw.rs:78-83`), unlike the PowerShell call, so it may flash a console window on Windows (inferred) |
| `powershell -NoProfile -Command "(Get-CimInstance Win32_VideoController …)"` | Windows, when nvidia-smi finds nothing | `CREATE_NO_WINDOW` (`hw.rs:106-115`) |
| `whisper-cli` (Vulkan build) with an unreadable model | `gpu::refresh_devices`: each launch in the background, before each transcription, and in a run before the next GPU takes over from a failed one. Not with "CPU only", where the names come from DXGI | Prints ggml's device list and stops, in about a second. Killed after 20 s, on a cancel or when a recording starts; never started during one. `GGML_VK_VISIBLE_DEVICES` is removed |
| `whisper-cli` (Vulkan build per GPU, then CPU build) | the speed test on the 60 s sample, once per (GPU, model) | Through `GpuEngine` / `WhisperCppEngine` with `resume: false`. Stopped by a cancel or a recording, and then nothing is kept. GPUs run twice when there are several (the first run compiles shaders) |
| none for extraction | Archives are extracted in-process (zip, tar.bz2, tgz, tar.xz) | Deliberately no bsdtar (`models.rs:955-990`) |

The installed binaries are spawned by their callers ([app-pipeline](app-pipeline.md), [app-screen-recording](app-screen-recording.md), [app-import](app-import.md), [app-ollama](app-ollama.md)).

### Secrets and keychain entries
None.

## Dependencies
- **Inbound:** [app-pipeline](app-pipeline.md) (engine/model resolution, tier → model, GPU plan and runtime-failure pin), `live.rs` (single-attempt engine/model for live captions), [app-import](app-import.md) and [app-screen-recording](app-screen-recording.md) (ffmpeg), `scheduler.rs` (permanent-failure markers), [app-ollama](app-ollama.md) (`ollama-bin` artifact, PATH lookup, progress type), `lib.rs` (startup hardware warm-up and download sweep), [ui-settings](ui-settings.md) and [ui-app-shell](ui-app-shell.md) via `download_model`.
- **Outbound:** reqwest, sha2, hex, zip, tar, bzip2, flate2, xz2, futures-util, tokio; `fly_storage::safe_path::is_plain_name` (entry-name rules); [fly-asr](fly-asr.md) and [fly-audio](fly-audio.md) (benchmark run, VAD, resample, WAV I/O); sysinfo; [fly-storage](fly-storage.md) settings.

## Invariants
- **Nothing is bundled; everything downloaded is SHA-256 pinned.** docs/MODELS.md ("Model registry"), DECISIONS.md 2026-07-01 ("Checksums pinned from upstream metadata"), docs/SECURITY_AUDIT_2026-10.md "Verified good practices". Enforced at `models.rs:583-590`; the digest is computed over the network stream, and each attempt has its own temp file so a verified stream can't be swapped for interleaved bytes (`models.rs:616-630`).
- **A wrong or compromised mirror can only fail the checksum.** docs/MODELS.md "Download sources"; a mismatch skips straight to the next source (`models.rs:499-509`, `models.rs:693-697`).
- **Archives can't write outside their destination.** Zip: raw names must be plain relative components, symlinks rejected, only the exec bit honored, bytes written capped (`models.rs:1003-1082`). Tar: hard links rejected, symlinks must be descending plain names, `unpack_in` must accept every entry (`models.rs:1084-1151`). Extraction is capped at max(10 × archive size, 1 GiB) (`models.rs:937-949`). docs/SECURITY_AUDIT_2026-10.md Round 3 ("zip 9.0.5 … hardened").
- **An install is all-or-nothing.** The probe file never exists before everything it needs (`models.rs:777-874`).
- **Model cleanup deletes only what its own fresh scan lists, never anything in use, and never outside `bin/` and `models/`.** A request's ids and paths are matched against a report built at delete time; a path from the webview is never used as a path. `remove_contained` requires plain-name components under `bin/` or `models/` (or a single download-temp name at the root), refuses `models/ollama`, refuses when the target or any folder on the way is a link, junction or other reparse point (such installs show as "Linked folder, not managed by the app.", with no size and outside Free up), and never follows links. Unknown files are reported, never deleted. Nothing is deleted while a recording, transcription or archive install runs (the delete holds the install lock).
- **Pruning stays inside `bin/<tool>` and never follows links** (`models.rs:895-935`). Ollama is never pruned (its archive root is `bin/ollama`, `models.rs:876-880`).
- **CPU is canon; Automatic uses a GPU only when measured faster on this machine, per GPU and model.** DECISIONS.md 2026-07-08 and 2026-12-12; docs/MODELS.md "GPU transcription". A GPU the user named skips the test. The fastest goes first. A failed CPU run or a recording during the test stores nothing.
- **A GPU is a name, never an index,** and a GPU run counts only if whisper says it ran on that GPU (`fly_asr::vulkan::check_used`): an index that doesn't exist makes whisper use the CPU and exit 0.
- **A failed GPU hands over, and is paused only after two runs in a row.** Running out of memory never counts. A pause ends after 7 days, an app update, a change of GPUs, a new choice or "Test again".
- **Listing GPUs never runs during a recording, blocks startup or the UI, or hangs.**
- **A hung GPU never holds up the queue.** A listing that times out means no GPU for this run. A GPU run is killed after 2 minutes plus 5 times its audio (`fly_asr::vulkan::run_limit`) and counts as failed. Time asleep or lowered for a recording doesn't count, and CPU runs have no limit.
- **An empty list beside a graphics card Windows knows is a failure,** not "no GPU": old results stay. If a DLL of the Vulkan build is missing (antivirus), the build is downloaded again, once in 7 days.
- **"CPU only" never starts the Vulkan build:** it is the way out of a driver that crashes.
- **No silent CPU:** when something is wrong and no GPU is left, the corner notice says so once per reason ([ui-notices](ui-notices.md)) and Settings as long as it lasts.
- **Intel Macs never use Metal** (silent corruption seen on the Intel smoke test) (`gpu.rs:84-120`, `pipeline.rs:1272`).
- **Detection never sits on a command path.** `hw::detect` runs in the background at launch and is cached (`hw.rs:1-7`, `startup.rs:198-209`); `get_asr_settings` runs it off the IPC thread only on the very first launch (`asr_commands.rs:249-270`).
- **Tool releases on this repo stay prerelease** so `/releases/latest` keeps pointing at the app (`.github/workflows/build-whisper-sidecar.yml:16-17`); see [app-updater](app-updater.md).
- **Markers are shared, not copied.** `ENGINE_MISSING_MARKER` / `DOWNLOAD_FAILED_MARKER` are matched by `scheduler.rs:80-81`; the frontend matches the same phrase (`pipelineNotice.ts:36`) (`models.rs:284-293`).

## Tests
| Kind | File | Tests | Covers |
|---|---|---|---|
| unit | `src-tauri/src/models.rs` | 33 (30 on Windows; 3 are `cfg(unix)`) | In-process extraction for each format; zip/tar path, symlink, hard-link, absolute-path rejection; size caps; exec-bit only; staged install, broken-install repair, failed-extract cleanup; prune plans, prune-without-current, link safety; temp-name uniqueness; mirror list and opt-out; checksum-mismatch retry predicate; best-installed fallback; stale-temp sweep; `tool_installed` |
| ignored e2e/harness | `src-tauri/src/models.rs` `pinned_tool_archives_download_verify_and_extract` | 1 | Every pinned tool archive for this OS (except Ollama) downloads, matches its pin and extracts |
| unit (in [app-pipeline](app-pipeline.md)) | `src-tauri/src/pipeline.rs` `pinned_cpu_verdict_tracks_the_model_it_was_recorded_for` | 1 | `gpu::record_runtime_failure` + `gpu::stored` pin is per model |
| ignored e2e/harness | `src-tauri/tests/pipeline_e2e.rs` `gpu_failure_falls_back_to_cpu`, `automatic_transcribes_on_the_first_gpu`, `a_missing_vulkan_dll_is_repaired_once`, `a_hung_gpu_does_not_hold_up_the_queue` | 4 | Windows: a planted broken Vulkan exe → CPU fallback and a recorded failure; on a computer with two GPUs, Automatic lists, tests and uses the dedicated one; `ggml-vulkan.dll` removed → repaired, removed again → CPU and a notice; a whisper-cli that hangs while listing, in the speed test and in the run → CPU. Need real artifacts in `<data_dir>` |
| ignored e2e/harness | `src-tauri/tests/clean_machine_extract_e2e.rs` | 1 | Lazy download + in-process `.tar.bz2` extraction on a clean data dir |
| unit | `src-tauri/src/model_cleanup.rs` | 18 | In-use per tier (Fast, Balanced, Best, Maximum quality, Model pick, Groq, live off); the stand-in kept while the wanted model is missing; engines, diarization, Vulkan by GPU switch, Parakeet by setting and env, ffmpeg by screen recording or waiting import; busy blocks everything; refusing in-use and unknown ids; crafted paths refused; a junction/symlink inside `models/` never followed (scan and delete); leftovers by known pattern while unknown files, the DB, recordings and `models/ollama` stay; old tool versions and half installs; reclaimable total; linked installs (a linked file, a linked `models/asr`) not managed and not counted; a folder with a held file (Windows) deletes nothing, otherwise no `.deleting-` stays; partly deleted folders are leftovers and swept at launch; an empty saved tier matches the pipeline; the video-job ffmpeg rule, end to end through `AppState` with `video_store::needs_ffmpeg` true; temp-name parsing |
| unit | `src-tauri/src/gpu/rules.rs`, `src-tauri/src/gpu/vulkan.rs`; parsing and classifying in `crates/fly-asr/src/vulkan.rs` | 23 + 6 + 10 | device list, ids and order; the choice and its migration; an older result with one or two GPUs; pause, expiry, reset; Settings states; listing against a fake CLI (no GPU, crash, hang, recording); the fastest first; a broken list, one repair, one notice per reason; a GPU found again after a failure; CPU only without the Vulkan build |
| unit | `src-tauri/src/hw.rs` | 0 | — |

**Known gaps:**
- **The checksum gate itself never runs in CI.** No test feeds `download_and_verify` bytes that don't match (for example from a local HTTP listener) and asserts rejection plus temp cleanup. `checksum_mismatch_advances_to_next_source` tests only the retry predicate on a hand-written string. Inverting `digest != a.sha256` would pass CI. Risk: supply-chain integrity rests on one untested comparison.
- **Pins are cross-checked against nothing.** No test asserts each `sha256` is 64 lowercase hex chars, that `bytes` is non-zero, or that `probe_rel` starts with `dest_rel`. A pin changed to an attacker's hash (with a matching hosted file) is caught only by code review; the ignored network E2E would pass.
- **The speed test's decision and `hw.rs` have no unit tests:** `gpu_secs < cpu_secs`, the second try, `detect_nvidia` CSV parsing and the tier thresholds. Only the ignored e2e runs a real speed test.
- **`download_model` has no test**, and devMock never emits `model:progress`, so the progress UI is only exercised by hand.
- An installed file is never re-verified: `installed_path` checks only that the probe exists (`models.rs:383-386`), so a truncated or corrupted weight file stays "installed".
- `candidate_urls_mirror_only_for_hf` reads `FLYONTHEWALL_NO_HF_MIRROR` from the real environment, so it fails on a machine that sets it.

## Changing it safely
- **Bumping a pin:** re-hash the hosted asset independently (DECISIONS.md 2026-07-01), update `url`, `sha256`, `bytes`, and version the `dest_rel` / `probe_rel` dir for engines (an unversioned path leaves existing installs on the old build, `models.rs:42-46`). Then run `cargo test -p fly-app --lib pinned_tool_archives -- --ignored` on each OS you changed. Update docs/MODELS.md tables.
- **Tools hosted on this repo** (`tools-whisper*`) must be published as **prereleases** or the updater breaks ([app-updater](app-updater.md)).
- **New archive formats** go through `extract_archive` (`models.rs:961-990`) with the same caps and path rules; never shell out to tar/bsdtar.
- **New tool with a versioned layout:** add it to `PRUNABLE_TOOLS` only if its probe is `bin/<tool>/<version>/…`; `prune_plans_only_versioned_tool_layouts` checks every real pin.
- **Error wording:** the two markers are matched by `scheduler.rs` and `pipelineNotice.ts`; change all three together.
- **Speed tests, failures and the GPU list are persisted JSON**; renaming fields silently resets them (unparsable JSON reads as empty). devMock's `fotwMockGpu` mirrors `Hardware`.
- **Spawning new console tools on Windows:** set `CREATE_NO_WINDOW` (as `hw.rs:113` does and `hw.rs:78` doesn't).
- **New artifact or a new consumer of one:** add its in-use rule to `model_cleanup::use_phrases` (and a test), or Free up will offer to delete it. A new on-disk layout under `bin/` or `models/` shows as "Not recognised" until `Scanner::classify` knows its leftover pattern.
- `ENGINE_MODELS` (from #86) is a second, separate registry. Keep `download_model` and `best_installed_asr_model` blind to it. Engine weights are fetched only through `ensure_engine_model`, when the pipeline enables Parakeet.
