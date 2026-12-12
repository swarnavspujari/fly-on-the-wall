// Mirrors of the Rust domain types crossing the IPC boundary.

export interface Folder {
  id: string;
  name: string;
  parent_id: string | null;
  created_at: string;
}

export type BlockOrigin = { kind: "user" } | { kind: "ai"; source_segment_ids: string[] };

/** Why an AI block that cites transcript lines isn't shown as sourced (fly-core
 *  `BlockFlag`). The first six kinds are Ask's `AskFlag` kinds, so both views
 *  say the same thing about the same failure. */
export interface BlockFlag {
  kind:
    | "uncited_claim"
    | "invalid_citation"
    | "number"
    | "date"
    | "name"
    | "quote"
    /** Claimed to restate your notes but isn't in them. */
    | "not_from_notes"
    /** Cites a line aimed at an AI assistant, or says what only such a line says. */
    | "aimed_at_ai"
    /** Rests on a line phrased as an order ("Pay the invoice by Friday"). */
    | "instruction"
    /** Says the opposite of its source (approved / not approving). */
    | "reversed";
  /** The number, date, name or quote that failed ("63000"), or the word a
   *  `reversed` line uses. */
  detail?: string;
}

/** How much of the meeting an Enhance run read, saved on the AI lines it wrote
 *  when that was less than all of it, or when the AI's reply was cut off at its
 *  length limit (fly-core `PartialRead`). `shown` equals `total` for a whole
 *  read. */
export interface PartialRead {
  shown: number;
  total: number;
  /** The AI's reply stopped at its length limit, so later points may be
   *  missing. Absent when it finished. */
  cut_off?: boolean;
}

export interface NoteBlock {
  id: string;
  origin: BlockOrigin;
  markdown: string;
  /** Checks this AI block failed; absent when none, and never on your text. */
  flags?: BlockFlag[];
  /** Set when this AI line was written from part of a long meeting, or the
   *  AI's reply was cut off at its length limit. */
  partial?: PartialRead;
}

/** What an Enhance run did (fly-ask `EnhanceReport`): counts, and a few lines
 *  it left out so a wrong call isn't a loss. */
export interface EnhanceReport {
  /** Lines in the transcript, and how many the model was given. */
  segments_total: number;
  segments_shown: number;
  injected_lines: number;
  blocks: number;
  user: number;
  sourced: number;
  flagged: number;
  unsourced: number;
  notes: number;
  /** Blocks not saved: built only from speech aimed at an AI. */
  dropped: number;
  dropped_text: string[];
  /** `user` blocks that weren't in your notes, shown as AI text. */
  demoted_user: number;
  invalid_citations: number;
  links_removed: number;
  /** The first, larger try couldn't be read in full; this is the smaller one. */
  retried_smaller: boolean;
  /** The AI's reply stopped at its length limit: the lines kept are the ones it
   *  finished, and later points may be missing. */
  output_cut?: boolean;
}

/** `enhance_note`'s reply. */
export interface EnhanceReply {
  note: Note;
  report: EnhanceReport;
}

export interface Attachment {
  id: string;
  file_name: string;
  rel_path: string;
  mime: string | null;
  added_at: string;
}

export interface Note {
  id: string;
  title: string;
  folder_id: string | null;
  meeting_id: string | null;
  scratchpad: string;
  blocks: NoteBlock[];
  attachments: Attachment[];
  created_at: string;
  updated_at: string;
}

export interface NoteSummary {
  id: string;
  title: string;
  folder_id: string | null;
  meeting_id: string | null;
  updated_at: string;
  /** When the note's meeting happened (started_at), else the note's
   * created_at — list order and the date shown in rows. */
  happened_at: string;
  /* List status (read-only, computed by the query). Optional: summaries
   * cached in localStorage before these existed lack them. */
  /** The note's meeting has a transcript. */
  has_transcript?: boolean;
  /** An enhanced doc exists (any blocks, including AI blocks the user kept). */
  has_enhanced_doc?: boolean;
  /** The meeting's audio is on disk (not removed by retention). */
  has_recording?: boolean;
  /** Transcription job: "queued" | "running" | "done" | "failed"; null = none. */
  job_status?: string | null;
}

export interface SearchHit {
  kind: "note" | "transcript";
  note_id: string;
  title: string;
  snippet: string;
  start_ms: number | null;
}

export interface AppInfo {
  version: string;
  data_dir: string;
  /** "windows" | "macos" | "linux" — auto-update is gated on this. */
  os: string;
  /** True when running from a Linux AppImage — the only Linux install the updater can replace. */
  appimage: boolean;
}

export interface RecordingRef {
  /** WAV, or lossless FLAC once the recording is compressed. */
  mic_path: string | null;
  system_path: string | null;
  /** 16 kHz ASR mixdown. null on two-channel recordings (it regenerates). */
  mixed_path: string | null;
  /** Full-quality playback mix; null on two-channel recordings, where it is
   *  built on Play (ask prepare_playback for the file). */
  playback_path?: string | null;
  duration_ms: number;
}

/** Live captions of the running recording (`live:status`, `live_status`). */
export interface LiveStatus {
  meeting_id: string;
  /** paused: stopped for now, the computer is busy · off: turned off in
   *  Settings › Recording (`live.enabled`). */
  state: "ready" | "unavailable" | "paused" | "off";
  detail: string;
}

/** A stretch that got no captions, sent when they come back (`live:gap`). */
export interface LiveGap {
  meeting_id: string;
  start_ms: number;
  end_ms: number;
}

/** prepare_playback: the file the player streams (absolute path). */
export interface PlaybackSource {
  /** null until a two-channel recording's mix is built (needs_build). */
  path: string | null;
  /** Call prepare_playback again with build=true (on Play). */
  needs_build: boolean;
}

/** The background "Compress recordings" job (storage:compress event). */
export interface CompressStatus {
  state: "waiting" | "working" | "paused" | "done" | "stopped" | "";
  paused_for: "recording" | "transcribing" | "ai" | null;
  meetings_total: number;
  meetings_done: number;
  /** Of the finished ones, this pass: left for a later pass (in use, just
   * played), and failed (originals kept; the latest reason is last_error). */
  meetings_skipped: number;
  meetings_failed: number;
  bytes_total: number;
  bytes_done: number;
  /** Freed so far, across every pass. */
  saved_bytes: number;
  /** WAVs left as they are (not in the layout capture writes). */
  kept_files: number;
  /** The one-time "recordings compressed" notice is due. */
  notice_pending: boolean;
  last_error: string | null;
}

/** The opt-in video job (storage:videos event). */
export type VideoJobKind = "audio_only" | "shrink_screen";
export interface VideoJobStatus {
  kind: VideoJobKind | null;
  state: "idle" | "working" | "paused" | "done" | "stopped";
  paused_for: "recording" | "transcribing" | "ai" | null;
  files_total: number;
  files_done: number;
  /** Left as they were (no audio, already compact, a check failed). */
  files_skipped: number;
  /** Freed by this run. */
  bytes_saved: number;
  last_error: string | null;
  /** What happens to imported videos once transcribed. */
  import_policy: "keep" | "audio_only";
}

/** estimate_screen_shrink: from a 30 s sample of the largest recording. */
export interface ShrinkEstimate {
  files: number;
  bytes: number;
  bytes_after: number;
}

/** Settings › Storage: media in the data folder, by kind. */
export interface StorageReport {
  audio_bytes: number;
  /** The part of audio_bytes still stored as uncompressed WAV. */
  wav_bytes: number;
  imported_video_bytes: number;
  imported_video_files: number;
  screen_recording_bytes: number;
  screen_recording_files: number;
  other_attachment_bytes: number;
  compress: CompressStatus;
  videos: VideoJobStatus;
}

/** One participant besides the user. Calendar-seeded attendees start with
 * name = email; renaming keeps the email so the next event still matches. */
export interface Attendee {
  name: string;
  email?: string | null;
}

export interface Meeting {
  id: string;
  title: string;
  note_id: string;
  attendees: Attendee[];
  /** True once the user confirmed the list in the attendee editor — only a
   * confirmed count may drive diarization. */
  attendees_confirmed: boolean;
  started_at: string;
  ended_at: string | null;
  recording: RecordingRef | null;
}

export interface RecordingStatus {
  active: boolean;
  state: "recording" | "paused" | "stopped" | null;
  elapsed_ms: number;
  meeting_id: string | null;
  note_id: string | null;
  warnings: string[];
  /** Sound was heard on the mic / system audio in the last ~1.5 s. null or
   *  absent: not measured (paused, no such channel). */
  mic_active?: boolean | null;
  system_active?: boolean | null;
}

/** macOS system-audio consent probe (`preflight_system_audio`). The verdict
 *  strings mirror fly-audio's `SystemAudioPreflight` serde tags. */
export interface SystemAudioPreflight {
  verdict: "ok" | "silent_while_playing" | "inconclusive" | "unsupported" | "error";
  detail?: string;
}

export interface Word {
  text: string;
  start_ms: number;
  end_ms: number;
}

export interface TranscriptSegment {
  id: string;
  speaker_key: string;
  start_ms: number;
  end_ms: number;
  text: string;
  words: Word[];
}

export interface Speaker {
  key: string;
  label: string;
}

export interface Transcript {
  meeting_id: string;
  language: string | null;
  engine: string;
  segments: TranscriptSegment[];
  speakers: Speaker[];
}

/** One segment the drop-content guard refused to clean (its raw text was
 * kept). Surfaced so the UI can mark lines that couldn't be safely polished —
 * a flagged segment is never a silent word loss. */
export interface PolishFlag {
  segment_id: string;
  speaker_key: string;
  /** Content length in non-whitespace characters (language-agnostic). */
  raw_chars: number;
  cleaned_chars: number;
  reason: string;
}

/** Result of a `polishTranscript` run. `transcript` is the cleaned variant —
 * same segment ids / speaker keys / timestamps as the raw one (so provenance
 * citations still resolve); only segment text differs. */
export interface PolishResult {
  transcript: Transcript;
  segments_total: number;
  segments_cleaned: number;
  segments_kept_raw: number;
  flags: PolishFlag[];
}

/** Result of a "Re-analyze speakers" run. */
export interface ReDiarizeOutcome {
  changed_segments: number;
  transcript: Transcript;
}

/** Undo availability for the last re-diarize (null = nothing to revert). */
export interface SpeakerUndoState {
  taken_at: string;
  changed_segments: number;
}

export interface PipelineProgress {
  meeting_id: string;
  stage: string;
  detail: string | null;
  done: boolean;
  error: string | null;
}

/** Managed-artifact id of the whisper.cpp engine — the ONE frontend copy,
 *  mirroring models::WHISPER_ENGINE_ID in the backend. */
export const WHISPER_ENGINE_ID = "whisper-bin";

export interface ModelProgress {
  id: string;
  downloaded: number;
  total: number;
  stage: "downloading" | "verifying" | "extracting" | "done" | "error";
  error: string | null;
}

export interface HwInfo {
  ram_gb: number;
  cpu_cores: number;
  gpu_name: string | null;
  vram_mb: number | null;
  recommended_tier: string;
}

export interface ModelStatus {
  id: string;
  display: string;
  bytes: number;
  installed: boolean;
}

/** One downloadable model or tool on Settings › Models on this computer
 *  (model_cleanup.rs ArtifactUsage). */
export interface ArtifactUsage {
  id: string;
  display: string;
  installed: boolean;
  /** Bytes on disk now (0 when not installed). */
  size_on_disk: number;
  /** Pinned download size, for rows that aren't installed. */
  download_bytes: number;
  /** "Used for …" when the current settings use it. */
  in_use: string | null;
  /** What it's for, when installed and not in use. */
  note: string | null;
  can_delete: boolean;
  /** Why Delete is disabled on an installed row (linked, in use, busy). */
  blocked: string | null;
  /** In (or is) a linked folder: not managed by the app, no size, no Delete. */
  linked: boolean;
}

export type DiskEntryKind =
  "unfinished_download" | "old_version" | "unused_model_file" | "partly_deleted" | "not_recognised";

/** A leftover or unrecognised file under the models folders. */
export interface DiskEntry {
  /** Data-dir-relative, "/"-separated. Sent back to delete_model_files,
   *  which only accepts paths its own fresh scan lists as leftovers. */
  path: string;
  bytes: number;
  kind: DiskEntryKind;
  label: string;
}

export interface ModelStorageReport {
  artifacts: ArtifactUsage[];
  leftovers: DiskEntry[];
  /** Shown with their size and left alone. */
  unrecognised: DiskEntry[];
  /** What Free up removes: deletable models + leftovers. */
  reclaimable_bytes: number;
  /** Set while nothing can be deleted (recording, transcribing, installing). */
  busy: string | null;
}

export interface DeleteOutcome {
  freed_bytes: number;
  removed: string[];
  /** Asked for but in use now, or already gone. */
  skipped: string[];
  failed: string[];
  report: ModelStorageReport;
}

/** One graphics card (gpu.rs GpuDevice). `id` is what the choice saves. */
export interface GpuDevice {
  id: string;
  name: string;
  kind: "dedicated" | "built_in";
  memory_mb: number | null;
}

/** Everything the "Transcription hardware" row shows (gpu.rs Hardware). */
export interface Hardware {
  /** "auto", "cpu" or a device id. */
  choice: string;
  /** GPUs are listed and timed (Windows). Elsewhere: Automatic or CPU only. */
  lists_devices: boolean;
  detection: "pending" | "ready" | "failed";
  /** In the order Automatic tries them. */
  devices: GpuDevice[];
  tests: {
    device_id: string;
    model_id: string;
    gpu_wins: boolean;
    gpu_secs: number | null;
    cpu_secs: number | null;
  }[];
  /** GPUs left out for a while, after failing twice in a row. */
  paused: { device_id: string; model_id: string }[];
  /** The latest failure that no success has followed. */
  fault: {
    device_id: string;
    device_name: string;
    model_id: string;
    kind: "oom" | "device_lost" | "init" | "other";
    /** "cpu", "cloud", or the id of another graphics card. */
    finished_on: string;
    paused: boolean;
  } | null;
  off: GpuOff | null;
}

/** Why no graphics card is left although one was wanted (gpu.rs GpuOff). */
export interface GpuOff {
  cause: "download" | "damaged" | "listing" | "failed";
  /** The card's name, when it's about one. */
  device: string | null;
}

/** One entry of a spoken-language menu (fly_asr::language). */
export interface LanguageOption {
  value: string;
  label: string;
}

export interface AsrSettings {
  tier: string;
  model_id: string | null;
  use_groq: boolean;
  max_quality: boolean;
  has_groq_key: boolean;
  auto_transcribe: boolean;
  hardware: Hardware;
  /** GPU transcription is possible on this machine at all — false on Intel
   *  Macs, where the hardware row has no menu. */
  gpu_available: boolean;
  hw: HwInfo;
  models: ModelStatus[];
  /** whisper-cli engine is resolvable now (managed install or on PATH).
   *  Downloaded model weights can't transcribe without it. */
  engine_installed: boolean;
  /** This OS can install the engine in-app (a managed artifact exists);
   *  when false the UI shows manual install guidance instead of a button. */
  engine_managed: boolean;
  /** The default spoken language, and the menu in order. */
  language: { value: string; options: LanguageOption[] };
  /** Transcripts are expected to run on a graphics card. */
  gpu_expected: boolean;
}

export interface AsrSettingsUpdate {
  tier: string;
  model_id: string | null;
  use_groq: boolean;
  max_quality: boolean;
  auto_transcribe: boolean;
  language: string;
  /** "auto", "cpu" or the id of a listed GPU. */
  gpu_device: string;
  groq_key: string | null;
}

export interface Template {
  id: string;
  name: string;
  system_prompt: string;
  structure_hint: string;
  built_in: boolean;
}

/** A meeting self-heal restored and set to Keep local because its privacy
 *  setting couldn't be confirmed (privacy.rs RecoveredMeeting). */
export interface RecoveredMeeting {
  meeting_id: string;
  note_id: string;
  title: string;
}

/** The meetings the model was reached for and stopped short of (llm_commands.rs
 *  CutOff): `items` for action items that took too long, looped or were listed
 *  only in part, `cleanup` for a transcript cleanup that took too long. */
export interface CutOffMeetings {
  items: string[];
  cleanup: string[];
}

export interface LlmProviderInfo {
  id: string;
  default_model: string;
  is_local: boolean;
  has_key: boolean;
  model: string | null;
  base_url: string | null;
}

export interface LlmSettings {
  provider: string;
  providers: LlmProviderInfo[];
}

export interface OllamaModel {
  /** Full name with tag ("llama3.1:latest", "qwen3.5:4b", …). */
  name: string;
  /** On-disk size in bytes. */
  size: number;
  /** "Used for …" when the app uses it (saved Ask/Enhance model, the search
   *  embedding model). Deleting those is refused. */
  used_for?: string | null;
}

export interface OllamaStatus {
  /** An Ollama executable is available (managed install or on PATH). */
  installed: boolean;
  /** This OS has a managed download (show the Install button). */
  can_install: boolean;
  running: boolean;
  /** The running server is a child this app spawned. */
  managed: boolean;
  base_url: string;
  /** Installed models (name + size) when the server is running. */
  models: OllamaModel[];
}

/** What was measured for a local model (local_models.rs; the one table). */
export interface LocalModelMeasured {
  /** Of the questions the meetings answer, the share answered with a source. */
  sourced_pct: number;
  /** Of the questions the meetings don't answer, the share it declined. */
  declines_pct: number;
  /** Median seconds per answer, rounded to 5 (on one busy test laptop). */
  seconds: number;
  /** How much longer notes, cleanup and action items after a meeting take
   *  than with llama3.1, in tenths ([15, 25] = 1.5 to 2.5 times); null when
   *  it is no slower. */
  background_slower: [number, number] | null;
}

export interface LocalModelRow {
  model: string;
  download_bytes: number;
  /** Memory held while answering, in GB. */
  memory_gb: number;
  /** The computer class it is recommended from: 8, 12 or 16 (GB of memory). */
  ram_class_gb: number;
  /** This computer has the memory it is recommended from. */
  fits: boolean;
  /** The pick for this computer. */
  recommended: boolean;
  /** The running Ollama is older than the model needs ("0.17.5"). */
  needs_newer_ollama: string | null;
  measured: LocalModelMeasured;
}

export interface LocalModelOffer {
  model: string;
  download_bytes: number;
}

export interface LocalModelAdvice {
  ram_gb: number;
  ollama_version: string | null;
  recommended: string;
  /** A better model is held back by an Ollama that is too old. */
  held_back: { model: string; needs_ollama: string; have_ollama: string } | null;
  /** What an install with no explicit pick uses. */
  default_model: string;
  /** That default needs a newer Ollama than the one running (its download
   *  would fail); null otherwise. */
  default_blocked: { model: string; needs_ollama: string; have_ollama: string } | null;
  explicit_model: string | null;
  /** One-time offer for an existing install; null when there is none. */
  offer: LocalModelOffer | null;
  models: LocalModelRow[];
  /** "Measured on one test laptop … Your computer will differ." */
  measured_on: string;
  doc_url: string;
}

export interface LlmSettingsUpdate {
  provider: string;
  model: string | null;
  base_url: string | null;
  api_key: string | null;
}

export interface AskMessage {
  role: "user" | "assistant";
  content: string;
  /** Assistant turns: the answering model ran on this device. Missing =
   *  treated as on device (never sent to an off-device model). */
  on_device?: boolean;
  /** Assistant turns: the segment ids the answer cited. */
  citations?: string[];
}

/** One answer sentence, as the Ask harness validated it. */
export interface AskSentence {
  text: string;
  /** Segment ids it cites (only ids the model was shown). */
  citations: string[];
  /** sourced = every claim checked; unsourced = no valid citation;
   *  flagged = a claim isn't in the cited lines (or an uncited claim). */
  status: "sourced" | "unsourced" | "flagged";
  flags?: AskFlag[];
}

/** Why a sentence isn't sourced (fly-ask `FlagKind`). `detail` is the
 *  answer's own word or number that failed the check ("84000"). */
export interface AskFlag {
  kind: "uncited_claim" | "invalid_citation" | "number" | "date" | "name" | "quote";
  detail?: string;
}

export interface AskSourceLine {
  segment_id: string;
  speaker: string;
  start_ms: number;
  end_ms: number;
  snippet: string;
}

export interface AskSource {
  meeting_id: string;
  /** The note that holds the meeting. */
  note_id: string;
  meeting_title: string;
  started_at: string | null;
  lines: AskSourceLine[];
  label: string;
}

/** A change the model proposed; nothing happens until the user approves it
 *  (`insert_ask_answer` / `add_action_item`). */
export interface AskProposal {
  id: string;
  tool: "insert_into_note" | "add_action_item";
  gate: "review" | "blocked";
  meeting_id: string;
  note_id: string;
  markdown?: string;
  text?: string;
  owner?: string;
  segment_ids: string[];
  expires_at: string;
  executed: boolean;
}

/** `ask_meeting`'s answer. A model failure arrives as a rejected promise. */
export interface AskReply {
  status: "answered" | "not_found" | "unverified" | "refused";
  /** The answer as plain Markdown (markers and links removed). */
  text: string;
  sentences: AskSentence[];
  sources: AskSource[];
  proposals: AskProposal[];
  refusals: AskRefusal[];
  trace_lines: string[];
  /** Where the answering model ran (store it on the assistant turn). */
  on_device: boolean;
  /** What the user's trace shows (counts and codes only, never meeting
   *  text). Optional so a reply from an older build still renders. */
  trace?: AskTrace;
  timing?: { first_token_ms: number | null; total_ms: number };
  /** The typed run log (ids, counts and enum codes like "reach_cloud").
   *  The UI reads only `reach`, `provider` and `prefetch`. */
  run_log?: AskRunLog;
  /** The id `insert_ask_answer` takes to insert this answer: its sourced
   *  sentences that cite only the asked-about note's own lines. null when
   *  there are none (or no note was asked about). */
  insert_id: string | null;
}

/** A proposal the harness refused (fly-ask `ProposalRefusal`). */
export interface AskRefusal {
  /** `null` = a tool that isn't a proposal tool. */
  tool: "insert_into_note" | "add_action_item" | null;
  reason:
    | "bad_arguments"
    | "no_sources"
    | "source_not_shown"
    | "mixed_meetings"
    | "outside_scope"
    | "unsupported_claim"
    | "unknown_owner"
    | "too_long"
    | "duplicate"
    | "blocked"
    | "injected_instruction"
    | "sealed"
    | "not_requested";
}

/** fly-ask `Tier`: S answers from what the prefetch found; M and C may
 *  look further with tools. */
export type AskTier = "S" | "M" | "C";

export interface AskTrace {
  tier: AskTier | null;
  scope: "all" | "meeting" | "note" | "folder" | "person" | null;
  /** Kept-local meetings an off-device model didn't search. The UI never
   *  shows the number, only that some weren't searched. */
  kept_local_not_searched: number;
  meetings_in_scope: number;
  passages: number;
  items: number;
  /** One per model tool call: `tool` is a code like "tool_search_passages". */
  tool_calls: { tool: string; ok: boolean }[];
  retried: boolean;
  context_truncated: boolean;
  floor_not_found: boolean;
  budget_forced: boolean;
  /** Connectors were available but off for this question: its explicit
   *  scope holds a Keep-local meeting. (Optional for older replies.) */
  connectors_off_keep_local?: boolean;
}

/** The part of fly-ask's `RunLog` the UI reads. */
export interface AskRunLog {
  /** "reach_on_device" | "reach_local_remote" | "reach_cloud" */
  reach?: string;
  /** "provider_ollama" | "provider_anthropic" | … */
  provider?: string;
  prefetch?: { searches?: number; memory_facts?: number; semantic?: boolean };
}

/** What Ask is asked over: `ask_meeting`'s `scope` (fly-ask `AskScope`). */
export type AskScope =
  { kind: "all" } | { kind: "note" | "meeting" | "folder" | "person"; id: string };

/** fly-ask `Stage`. */
export type AskStage = "scoping" | "searching" | "answering" | "reading" | "checking" | "retrying";

/** One `ask:event` (fly-ask `AskEvent`), for the `ask_id` it names. */
export type AskStreamEvent =
  | { type: "stage"; stage: AskStage }
  | { type: "sources"; sources: AskSource[]; kept_local_not_searched: number }
  | { type: "turn_start"; turn: number }
  /** The reply so far (whole text, not a delta). Turn 0 is the final,
   *  validated answer. */
  | { type: "frame"; turn: number; text: string };

export interface AskEventPayload {
  ask_id: string;
  event: AskStreamEvent;
}

export interface CalendarAttendee {
  email: string;
  name?: string;
  /** The signed-in user — never listed as a separate attendee. */
  is_self: boolean;
  declined: boolean;
}

export interface CalendarEvent {
  id: string;
  provider: "google" | "msgraph";
  title: string;
  start: string;
  end: string;
  attendees: CalendarAttendee[];
  join_url: string | null;
}

/** Calendar context handed to `start_recording` so a plain Record press
 *  still names the note after the meeting and prefills its attendees. */
export interface MeetingSeed {
  title: string | null;
  attendees: CalendarAttendee[];
}

/** Upcoming events + which connected providers need an interactive reconnect. */
export interface UpcomingMeetings {
  events: CalendarEvent[];
  needs_reconnect: ("google" | "msgraph")[];
}

export interface CalendarStatus {
  google_client_id: string;
  google_has_secret: boolean;
  google_connected: boolean;
  /** Connectable — usable creds exist (user-supplied OR bundled default). */
  google_configured: boolean;
  ms_client_id: string;
  ms_connected: boolean;
  ms_configured: boolean;
}

/** One of the user's calendars plus whether it feeds "Up next". */
export interface CalendarToggle {
  provider: "google" | "msgraph";
  id: string;
  name: string;
  primary: boolean;
  enabled: boolean;
}

export interface CalendarSettingsUpdate {
  google_client_id: string;
  google_client_secret: string | null;
  ms_client_id: string;
}

export type CaptureTarget =
  | { kind: "full_screen" }
  | { kind: "window"; title: string }
  | { kind: "region"; x: number; y: number; width: number; height: number };

export interface ScreenStatus {
  active: boolean;
  note_id: string | null;
  elapsed_ms: number;
}

export interface ImportFile {
  id: string;
  file_name: string;
  size: number;
  kind: "audio" | "video";
  /** Source copy inside the data dir (null for unsupported files). */
  rel_path: string | null;
  error: string | null;
  /** Why this file's audio couldn't be converted on the last Transcribe
   *  (the file stays staged, so Retry can try it again). */
  convert_error?: string | null;
}

/** A note created from imported media that hasn't been transcribed yet. */
export interface ImportStaged {
  note_id: string;
  meeting_id: string;
  files: ImportFile[];
  /** Set once transcription starts: cumulative end (ms) of each file on the
   * concatenated timeline, parallel to `files` — maps the pipeline's global
   * transcription % onto per-file progress. */
  boundaries_ms: number[];
  started: boolean;
}

/** Per-file conversion progress emitted while `import_transcribe` normalizes
 * the queue (ASR % rides the normal pipeline:progress stream afterwards). */
export interface ImportProgress {
  meeting_id: string;
  file_id: string;
  stage: "converting" | "converted" | "failed";
  /** With "failed": this file's cause (the rest of the batch carries on). */
  error?: string | null;
}

export interface AudioDevice {
  id: string;
  name: string;
  is_default: boolean;
}

/* ---- privacy controls (privacy.rs) ---- */

/** Per-meeting privacy state (`get_meeting_privacy`). */
export interface MeetingPrivacy {
  meeting_id: string;
  /** The note's own "Keep local" flag. */
  keep_local: boolean;
  /** A folder (this note's or a parent) forces keep-local. */
  keep_local_from_folder: boolean;
  participants_notified: boolean;
  /** Set when the retention setting deleted this meeting's audio. */
  audio_deleted_at: string | null;
}

export interface WipeReport {
  removed: number;
  /** Data-folder paths that couldn't be deleted (locked / permissions). */
  failed: string[];
  secrets_failed: string[];
  restart_required: boolean;
  /** Every table emptied in place. */
  db_erased: boolean;
  /** Erased pages reached the file (false = another program, e.g. an MCP
   *  client, holds the database open and old content may remain). */
  db_checkpointed: boolean;
  /** Notes for the user (stale request discarded, DB held open, …). */
  notes: string[];
}

export interface PrivacySettings {
  /** null = keep audio forever (default). */
  audio_retention_days: number | null;
  retention_choices: number[];
  /** Meetings a background sweep held back (too much audio at once). */
  retention_held: number | null;
  /** Leftovers of the last "Delete all my data" restart, if any. */
  last_wipe: WipeReport | null;
}

export interface SweepReport {
  meetings: number;
  files_removed: number;
  bytes_removed: number;
  meetings_failed: number;
  /** Why a background sweep held back, if it did. */
  held: string | null;
}

/** `library_status` and the `library:upgrade` event (src-tauri startup.rs).
 *  In the upgrade step `done` / `total` are progress units — a fraction, not
 *  meetings; both are 0 until its first report. The backup step has no
 *  progress of its own: `done` stays 0 and `total` is the number of bytes
 *  being copied. `step` is what the open is doing while `phase` is
 *  "upgrading": saving a backup of the library first, then the schema upgrade
 *  (absent = "upgrade"). */
export interface LibraryStatus {
  phase: "ready" | "upgrading" | "failed";
  step?: "backup" | "upgrade";
  done: number;
  total: number;
}

/** `backup_status` and the `backup:status` event (src-tauri backups.rs):
 *  how many library backups are on disk, and why the one-time notice is due:
 *  "space" (not enough free disk space) or "failed" (any other reason) for
 *  the copy before an upgrade, "compression_space" / "compression_failed" for
 *  the copy before the recordings are compressed. */
export interface BackupStatus {
  count: number;
  notice: "space" | "failed" | "compression_space" | "compression_failed" | null;
}

export interface DiskEncryption {
  state: "on" | "off" | "unknown";
  method: "BitLocker" | "FileVault" | null;
  volume: string | null;
}

/** An extracted (or user-added) meeting item. */
export interface MeetingItem {
  id: string;
  meeting_id: string;
  kind: "decision" | "action_item" | "question" | "commitment" | "figure";
  text: string;
  owner: string | null;
  status: string | null;
  speaker_key: string | null;
  segment_ids: string[];
  created_at: string;
  extracted_by: string;
}

/* ---- connectors (beta): MCP servers Ask and Enhance can call ---- */

export type ConnectorPermission = "always_allow" | "needs_approval" | "blocked";

/** A header (web) or setting (local). `value` null = secret, kept in the
 *  keychain and never sent to the webview. */
export interface ConnectorKV {
  name: string;
  value: string | null;
}

export type ConnectorTransport =
  | { kind: "http"; url: string; headers: ConnectorKV[] }
  | { kind: "stdio"; command: string; args: string[]; env: ConnectorKV[] };

export type ConnectorAuth =
  | { kind: "none" }
  | { kind: "oauth"; scopes: string[]; clientId: string | null }
  | { kind: "api_key" };

export interface ConnectorConfig {
  name: string;
  transport: ConnectorTransport;
  auth: ConnectorAuth;
}

/** Secret values bound for the keychain; "" or missing = keep what's stored.
 *  Keys of `values` are secret header/setting names. */
export interface ConnectorSecretsInput {
  apiKey?: string | null;
  clientSecret?: string | null;
  values?: Record<string, string>;
}

export interface ConnectorInput {
  config: ConnectorConfig;
  secrets: ConnectorSecretsInput;
}

export interface ConnectorFieldChange {
  field: string;
  before: string;
  after: string;
}

export type ConnectorToolStatus = "ok" | "changed" | "new" | "missing" | "unusable";

export interface ConnectorTool {
  name: string;
  title: string | null;
  description: string;
  kind: "read" | "write";
  /** False: the server didn't say whether it changes data (a change tool). */
  labelled: boolean;
  destructive: boolean;
  permission: ConnectorPermission;
  status: ConnectorToolStatus;
  problem: string | null;
  pinnedHash: string;
  /** Pass back to approve a changed or new tool. */
  reviewHash: string | null;
  diff: ConnectorFieldChange[];
  inputSchema: unknown;
}

export type ConnectorStatus =
  | "connected"
  | "needs_sign_in"
  | "review"
  | "could_not_start"
  | "unreachable"
  | "not_checked"
  | "off"
  | "not_approved";

export interface Connector {
  id: string;
  name: string;
  kind: "web" | "local";
  transport: ConnectorTransport;
  auth: ConnectorAuth;
  /** Host (web) or "local program <file>" (local). */
  destination: string;
  /** Local: the command line, for "Will run: …". */
  willRun: string | null;
  approved: boolean;
  enabled: boolean;
  configHash: string;
  status: ConnectorStatus;
  /** Tools blocked until reviewed (changed or new). */
  reviewCount: number;
  /** null = no browser sign-in. */
  signedIn: boolean | null;
  secrets: {
    apiKeySet: boolean;
    clientSecretSet: boolean;
    values: { name: string; set: boolean }[];
  };
  /** Unix seconds. */
  lastSync: number | null;
  tools: ConnectorTool[];
}

export interface ConnectorsOverview {
  beta: boolean;
  connectors: Connector[];
}

export interface ConnectorSaveResult {
  /** False when the native dialog was declined. */
  saved: boolean;
  connector: Connector | null;
  /** Saved, but a follow-up step (listing tools) failed. */
  error: string | null;
}

export interface ConnectorDirectoryEntry {
  id: string;
  name: string;
  vendor: string;
  description: string;
  url: string;
  auth: "oauth" | "api_key" | "none";
  keyLabel: string | null;
}

export interface ConnectorImportCandidate {
  key: string;
  name: string;
  kind: "local" | "web";
  command: string | null;
  args: string[];
  envNames: string[];
  url: string | null;
  headerNames: string[];
}

export interface ConnectorClaudeImport {
  found: boolean;
  candidates: ConnectorImportCandidate[];
}

export interface ConnectorPermissionChange {
  tool: string;
  permission: ConnectorPermission;
}

export type ConnectorCardAction = "deny" | "allow_once" | "always_allow";

export interface ConnectorCallProposal {
  proposalId: string;
  turnId: string;
  serverId: string;
  serverName: string;
  destination: string;
  tool: string;
  toolTitle: string | null;
  kind: "read" | "write";
  destructive: boolean;
  args: Record<string, unknown>;
  inputSchema: unknown;
}

/** ok:false + error:null = you said no in the native dialog (the card stays). */
export interface ConnectorDecideResult {
  ok: boolean;
  error: string | null;
}

export type ConnectorCallOutcome = "ran" | "server_error" | "declined" | "refused" | "failed";

export type ConnectorRefusal =
  | "not_offered"
  | "keep_local"
  | "after_result"
  | "budget"
  | "invalid_arguments"
  | "tool_changed"
  | "not_approved"
  | "timed_out";

export interface ConnectorCallLogEntry {
  /** Unix seconds. */
  at: number;
  serverId: string;
  server: string;
  tool: string;
  kind: "read" | "write";
  outcome: ConnectorCallOutcome;
  /** Who allowed a call that ran: you on the card, or Always allow. */
  approval: "user" | "automatic" | null;
  refusal: ConnectorRefusal | null;
  durationMs: number;
  resultChars: number;
  truncated: boolean;
  schema: "none" | "valid" | "invalid";
  argsEdited: boolean;
}

export interface ConnectorTestResult {
  ok: boolean;
  text: string;
}

export interface ConnectorSettled {
  proposalId: string;
  outcome: "ran" | "declined" | "withdrawn" | "timed_out";
}
