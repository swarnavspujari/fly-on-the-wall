import { useEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import type {
  Attachment,
  CaptureTarget,
  EnhanceReport,
  Folder,
  ImportFile,
  ImportStaged,
  Meeting,
  MeetingPrivacy,
  ModelProgress,
  Note,
  RecordingStatus,
  ScreenStatus,
  Template,
  Transcript,
} from "../types";
import { languageChoice, languageLabel } from "../languageModel";
import {
  AudioWaveform,
  Calendar,
  Check,
  ChevronDown,
  Copy,
  FileDown,
  Folder as FolderIcon,
  LayoutTemplate,
  List,
  Loader2,
  Lock,
  LockOpen,
  Mic,
  Monitor,
  Paperclip,
  Pause,
  Play,
  Printer,
  Sparkles,
  Square,
  X,
} from "lucide-react";
import { convertFileSrc } from "@tauri-apps/api/core";
import { api } from "../api";
import { PRIVACY_CHANGED_EVENT, isKeptLocal, keepLocalTitle } from "../privacy";
import { templateSections } from "../enhancedTrust";
import { followedImportTitle } from "../importProgress";
import { audioInTrouble } from "../recordingBar";
import { fmtElapsed } from "./RecordingBar";
import { Button, Modal, SectionLabel } from "./ui";
import AttendeeEditor from "./AttendeeEditor";
import DateTimePicker from "./DateTimePicker";
import ImportQueue from "./ImportQueue";
import NotesEditor from "./NotesEditor";
import TranscriptPanel from "./TranscriptPanel";
import { LANGUAGE_NOT_SAVED, LanguageChip, RerunDialog, useMeetingLanguage } from "./LanguageMenu";
import LivePane from "./LivePane";
import EnhancedDoc, { EnhanceNotices } from "./EnhancedDoc";
import { AskComposer, AskSheet, OPEN_ASK_EVENT, useAskChat, useWideWindow } from "./AskPanel";
import type { OpenAskDetail } from "./AskPanel";
import type { AskChatStore } from "../askStore";
import { ALL_SCOPE, namedSpeakers } from "../askScope";

/** The title a new note starts with (App.tsx `newNote`). */
const UNTITLED = "Untitled";

interface Props {
  note: Note;
  /** App's Ask chats, kept per note until the app closes. */
  askStore?: AskChatStore;
  meeting: Meeting | null;
  /** ALL meetings attached to this note, newest first (a note re-recorded
   *  into has several). The transcript view offers a picker when there is
   *  more than one, so earlier recordings stay reachable. */
  meetings: Meeting[];
  onSelectMeeting: (meeting: Meeting) => void;
  transcript: Transcript | null;
  /** LLM-polished variant (null until the cleanup pass has run). */
  cleanedTranscript: Transcript | null;
  pipeStage: string | null;
  pipeDetail: string | null;
  pipelineError: string | null;
  modelProgress: ModelProgress | null;
  /** whisper-cli engine readiness (null until first settings fetch). */
  engine: { installed: boolean; managed: boolean } | null;
  engineInstalling: boolean;
  recStatus: RecordingStatus;
  screenStatus: ScreenStatus;
  /** Staged (untranscribed) media import for this note's meeting, if any —
   * while set and no transcript exists, the import queue replaces the note
   * content and the view switcher is hidden. */
  importStaged: ImportStaged | null;
  folders: Folder[];
  templates: Template[];
  /** Absolute app data dir — lets the audio player stream local recordings. */
  dataDir: string | null;
  onNoteChanged: (note: Note) => void;
  /** Attendee edits (editor Save, "Someone else…") update the open meeting. */
  onMeetingChanged: (meeting: Meeting) => void;
  /** Undo of a re-diarize restored this transcript (cleaned refreshes too). */
  onTranscriptRestored: (transcript: Transcript) => void;
  onMoveNote: (folderId: string | null) => void;
  onStartRecording: () => void;
  onStartScreen: (target: CaptureTarget) => void;
  onStopScreen: () => void;
  onTranscribe: () => void;
  /** Transcribe the open meeting in this language; a run under way starts over. */
  onTranscribeIn?: (language: string) => void;
  /** Show a failure in the app's error notice. */
  onError?: (message: string) => void;
  /** Start transcribing the staged import in the queue's order (file ids). */
  onImportTranscribe: (order: string[]) => void;
  /** Stop the staged import's running transcription (queue back to idle). */
  onImportCancel: () => void;
  onInstallEngine: () => void;
  onOpenSettings: (focus: "engine" | "groq") => void;
  onRelabel: (speakerKey: string, label: string) => void;
  onEditSegment: (segmentId: string, text: string) => void;
  /** An Ask source in a meeting of another note: open that note there. */
  onOpenSourceElsewhere?: (meetingId: string, segmentIds: string[], noteId?: string) => void;
  /** Open the transcript at these lines once this note shows (an Ask source
   *  opened from Home or another note). `nonce` makes each request one. */
  pendingZoom?: { noteId: string; meetingId: string; segmentIds: string[]; nonce: number } | null;
  onPendingZoomDone?: () => void;
}

type View = "notes" | "transcript" | "enhanced";

const NO_HIGHLIGHT: string[] = [];
const VIDEO_RE = /\.(mp4|webm|mov|mkv|m4v)$/i;
const isVideo = (a: Attachment) =>
  (a.mime?.startsWith("video/") ?? false) || VIDEO_RE.test(a.file_name);

/** Rel path inside the data dir → asset-protocol URL the webview can stream. */
const toAssetSrc = (dataDir: string | null, relPath: string): string | null =>
  dataDir
    ? convertFileSrc(
        `${dataDir.replace(/[\\/]+$/, "")}/${relPath.replace(/^[\\/]+/, "")}`.replace(/\\/g, "/"),
      )
    : null;

const CHIP =
  "inline-flex items-center gap-1.5 rounded-full border border-line bg-surface-2 px-2.5 py-1 text-[12.5px] font-medium text-text-2";

function fmtWhen(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "";
  const date = d.toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    ...(d.getFullYear() === new Date().getFullYear() ? {} : { year: "numeric" }),
  });
  const time = d.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
  return `${date} · ${time}`;
}

/* ---- Audio player: embeds the local recording via the asset protocol so it
   plays and scrubs in-app (round violet play/pause, progress-filled waveform,
   mono timecodes). Falls back to opening the OS player if the src is missing.
   A compressed recording (lossless FLAC, no stored mix) rebuilds its
   playback mix on the first Play (`onBuild`), then starts playing. While it
   plays, `onKeepAlive` tells the backend now and then so background
   compression leaves the file alone; `onSourceError` asks again for the
   file when the one loaded went away (compressed while paused). ---- */
const BAR_COUNT = 56;
/** How often a playing recording tells the backend it's still in use (the
    backend leaves a played meeting alone for 30 minutes after each). */
const PLAYBACK_KEEP_ALIVE_MS = 5 * 60_000;
function AudioPlayer({
  src,
  durationMs,
  onFallback,
  onBuild,
  onKeepAlive,
  onSourceError,
}: {
  src: string | null;
  durationMs: number;
  /** Play it outside the app; rejects with why it can't. */
  onFallback: () => Promise<void>;
  /** Set when the mix must be rebuilt first; resolves to the new src. */
  onBuild?: () => Promise<string | null>;
  onKeepAlive?: () => void;
  onSourceError?: () => void;
}) {
  const audioRef = useRef<HTMLAudioElement>(null);
  const [playing, setPlaying] = useState(false);
  const [building, setBuilding] = useState(false);
  const [failed, setFailed] = useState<string | null>(null);
  const fallBack = () => {
    onFallback().catch((e) => setFailed(`Couldn't play this recording: ${String(e)}`));
  };
  const playWhenReady = useRef(false);
  const lastKeepAlive = useRef(0);
  const [cur, setCur] = useState(0);
  const [dur, setDur] = useState(durationMs / 1000);

  useEffect(() => {
    setDur(durationMs / 1000);
    setCur(0);
    setPlaying(false);
  }, [src, durationMs]);

  const toggle = () => {
    setFailed(null);
    const a = audioRef.current;
    if (!src && onBuild) {
      if (building) return;
      setBuilding(true);
      onBuild()
        .then((s) => {
          if (s) playWhenReady.current = true;
          else fallBack();
        })
        .catch(fallBack)
        .finally(() => setBuilding(false));
      return;
    }
    if (!a || !src) {
      fallBack();
      return;
    }
    if (a.paused) void a.play().catch(fallBack);
    else a.pause();
  };
  const seekToFraction = (frac: number) => {
    const a = audioRef.current;
    const f = Math.max(0, Math.min(1, frac));
    if (a && dur > 0 && Number.isFinite(dur)) a.currentTime = f * dur;
    else setCur(f * dur);
  };
  const pct = dur > 0 ? cur / dur : 0;

  return (
    <>
      <div
        className="mb-4 flex items-center gap-3 rounded-xl border border-line px-3.5 py-2.5"
        style={{ background: "var(--surface-2)" }}
      >
        {src && (
          <audio
            ref={audioRef}
            src={src}
            preload="metadata"
            onPlay={() => setPlaying(true)}
            onPause={() => setPlaying(false)}
            onEnded={() => setPlaying(false)}
            onTimeUpdate={(e) => {
              setCur(e.currentTarget.currentTime);
              const now = Date.now();
              if (
                onKeepAlive &&
                !e.currentTarget.paused &&
                now - lastKeepAlive.current >= PLAYBACK_KEEP_ALIVE_MS
              ) {
                lastKeepAlive.current = now;
                onKeepAlive();
              }
            }}
            onError={() => {
              setPlaying(false);
              onSourceError?.();
            }}
            onLoadedMetadata={(e) => {
              if (Number.isFinite(e.currentTarget.duration)) setDur(e.currentTarget.duration);
            }}
            onCanPlay={(e) => {
              if (!playWhenReady.current) return;
              playWhenReady.current = false;
              void e.currentTarget.play().catch(fallBack);
            }}
          />
        )}
        <Button
          variant="primary"
          size="sm"
          onClick={toggle}
          disabled={building}
          title={building ? "Preparing the recording…" : playing ? "Pause" : "Play recording"}
          aria-label={building ? "Preparing the recording" : playing ? "Pause" : "Play recording"}
          className="!h-[38px] !w-[38px] !rounded-full !p-0"
        >
          {building ? (
            <Loader2 size={16} strokeWidth={2} className="animate-spin" />
          ) : playing ? (
            <Pause size={16} strokeWidth={2} />
          ) : (
            <Play size={16} strokeWidth={2} style={{ marginLeft: 2 }} />
          )}
        </Button>
        <span className="w-10 flex-none font-mono text-[12px]" style={{ color: "var(--text-2)" }}>
          {fmtElapsed(cur * 1000)}
        </span>
        <div
          className="flex flex-1 cursor-pointer items-center gap-[2px]"
          style={{ height: 30 }}
          title="Seek"
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            seekToFraction((e.clientX - r.left) / r.width);
          }}
        >
          {Array.from({ length: BAR_COUNT }).map((_, i) => {
            const h = 5 + (Math.sin(i * 1.7) * 0.5 + 0.5) * 17;
            const on = i / BAR_COUNT <= pct;
            return (
              <span
                key={i}
                className="flex-1 rounded-[2px]"
                style={{
                  height: h,
                  background: on ? "var(--primary)" : "var(--line-strong)",
                  opacity: on ? 1 : 0.45,
                }}
              />
            );
          })}
        </div>
        <span
          className="w-12 flex-none text-right font-mono text-[12px]"
          style={{ color: "var(--text-3)" }}
        >
          {fmtElapsed(dur * 1000)}
        </span>
      </div>
      {failed && (
        <p role="alert" className="-mt-2 mb-4 text-[12.5px]" style={{ color: "var(--text-2)" }}>
          {failed}
        </p>
      )}
    </>
  );
}

function VideoTile({
  att,
  big,
  thumbSrc,
  onOpen,
}: {
  att: Attachment;
  big?: boolean;
  thumbSrc: string | null;
  onOpen: (att: Attachment) => void;
}) {
  const [thumbOk, setThumbOk] = useState(true);
  return (
    <div
      className="flex-none overflow-hidden rounded-xl border border-line"
      style={{ width: big ? "100%" : 200 }}
    >
      <button
        onClick={() => onOpen(att)}
        title={`Play ${att.file_name}`}
        aria-label={`Play ${att.file_name}`}
        className="relative block w-full cursor-pointer border-0 p-0"
        style={{
          paddingTop: "56%",
          // striped placeholder stays underneath as the loading/failure state
          background:
            "repeating-linear-gradient(135deg, rgba(128,124,140,.10) 0 8px, rgba(128,124,140,.2) 8px 16px)",
        }}
      >
        {thumbSrc && thumbOk && (
          <img
            src={thumbSrc}
            alt=""
            className="absolute inset-0 h-full w-full object-cover"
            onError={() => setThumbOk(false)}
          />
        )}
        <span className="absolute inset-0 grid place-items-center">
          <span
            className="grid place-items-center rounded-full"
            style={{
              width: big ? 52 : 40,
              height: big ? 52 : 40,
              background: "rgba(255,255,255,.92)",
              color: "#0D0D12",
              boxShadow: "var(--shadow-md)",
            }}
          >
            <Play size={big ? 20 : 15} strokeWidth={2} style={{ marginLeft: 3 }} />
          </span>
        </span>
      </button>
      <div
        className="overflow-hidden text-ellipsis whitespace-nowrap px-2.5 py-1.5 text-[12px] font-semibold"
        style={{ color: "var(--text)", background: "var(--surface-2)" }}
      >
        {att.file_name}
      </div>
    </div>
  );
}

function VideoStrip({
  videos,
  thumbFor,
  onOpen,
  compact = false,
}: {
  videos: Attachment[];
  thumbFor: (att: Attachment) => string | null;
  onOpen: (att: Attachment) => void;
  /** A single clip shows as a small tile instead of full width (Notes and
   *  Enhanced views, where the note itself comes first). */
  compact?: boolean;
}) {
  const [open, setOpen] = useState(false);
  if (videos.length === 0) return null;
  if (videos.length === 1) {
    return (
      <div className="mb-3.5">
        {/* keyed so per-tile img-error state resets when the note (and video) changes */}
        <VideoTile
          key={videos[0].id}
          att={videos[0]}
          big={!compact}
          thumbSrc={thumbFor(videos[0])}
          onOpen={onOpen}
        />
      </div>
    );
  }
  return (
    <div className="mb-3.5">
      <button
        onClick={() => setOpen((o) => !o)}
        className="inline-flex cursor-pointer items-center gap-2 rounded-full border border-line px-3 py-1.5 text-[12.5px] font-semibold"
        style={{ background: "var(--surface-2)", color: "var(--text)" }}
      >
        <Monitor size={14} strokeWidth={1.75} style={{ color: "var(--text-3)" }} />
        {videos.length} screen recordings
        <ChevronDown
          size={14}
          strokeWidth={1.75}
          style={{ transform: open ? "rotate(180deg)" : "none", transition: "transform .15s" }}
        />
      </button>
      {open && (
        <div className="mt-2.5 flex flex-wrap gap-2.5">
          {videos.map((v) => (
            <VideoTile key={v.id} att={v} thumbSrc={thumbFor(v)} onOpen={onOpen} />
          ))}
        </div>
      )}
    </div>
  );
}

/* ---- Video lightbox: in-app playback for screen recordings via the same
   asset protocol the audio player streams through (range requests → seeking
   works on large MP4s). Modal gives Esc / overlay / × close; the OS player
   stays available as a secondary action and as the fallback when the file
   won't stream (moved/deleted). ---- */
function VideoLightbox({
  att,
  src,
  poster,
  onClose,
}: {
  att: Attachment;
  src: string | null;
  poster: string | null;
  onClose: () => void;
}) {
  const [failed, setFailed] = useState(false);
  return (
    <Modal
      open
      onClose={onClose}
      title={att.file_name}
      width={880}
      footer={
        <Button
          variant="outline"
          size="sm"
          title="Open this recording in your system's video player"
          onClick={() => void api.openAttachment(att.rel_path)}
        >
          Open in system player
        </Button>
      }
    >
      {src && !failed ? (
        <video
          src={src}
          poster={poster ?? undefined}
          controls
          autoPlay
          className="block w-full rounded-lg"
          style={{ maxHeight: "68vh", background: "#000" }}
          onError={() => setFailed(true)}
        />
      ) : (
        <div
          className="rounded-lg border border-line px-4 py-6 text-center text-[13px]"
          style={{ color: "var(--text-2)" }}
        >
          This recording can't be played here — the file may be missing or in a format the app can't
          decode. Try the system player below.
        </div>
      )}
    </Modal>
  );
}

/* ---- Screen-record control: outline Button + capture popover, or the live
   recording chip while capturing. Wired to the existing screen handlers. ---- */
function ScreenControl({
  screenStatus,
  onStartScreen,
  onStopScreen,
}: {
  screenStatus: ScreenStatus;
  onStartScreen: (target: CaptureTarget) => void;
  onStopScreen: () => void;
}) {
  const [menu, setMenu] = useState(false);
  // Non-null while the "Window…" picker is showing (the titles open right
  // now, fetched from the backend when the user asks for window capture).
  const [windowChoices, setWindowChoices] = useState<string[] | null>(null);
  const closeMenu = () => {
    setMenu(false);
    setWindowChoices(null);
  };

  if (screenStatus.active) {
    return (
      <span
        className="inline-flex items-center gap-1.5 rounded-md border px-2.5 py-1.5"
        style={{
          borderColor: "var(--rec)",
          background: "color-mix(in srgb, var(--rec) 12%, transparent)",
        }}
      >
        <span
          className="h-2 w-2 rounded-full"
          style={{ background: "var(--rec)", animation: "fly-pulse-dot 1.2s ease infinite" }}
        />
        <span className="whitespace-nowrap text-xs font-semibold" style={{ color: "var(--rec)" }}>
          Screen · {fmtElapsed(screenStatus.elapsed_ms)}
        </span>
        <button
          onClick={onStopScreen}
          title="Stop screen recording"
          className="flex cursor-pointer border-0 bg-transparent p-0"
          style={{ color: "var(--rec)" }}
        >
          <Square size={11} strokeWidth={2} />
        </button>
      </span>
    );
  }

  const pick = (choice: "full" | "window" | "region") => {
    if (choice === "full") {
      closeMenu();
      onStartScreen({ kind: "full_screen" });
    } else if (choice === "window") {
      // Swap the menu to a picker of the windows open right now — users
      // can't know a window's EXACT title (VM/RDP clients decorate them),
      // and gdigrab needs it exact. On failure show the empty state rather
      // than a menu that silently does nothing.
      void api
        .listCaptureWindows()
        .then(setWindowChoices)
        .catch(() => setWindowChoices([]));
    } else {
      closeMenu();
      const spec = prompt("Region as x,y,width,height:", "0,0,1280,720");
      const parts = spec?.split(",").map((n) => parseInt(n.trim(), 10)) ?? [];
      if (parts.length === 4 && parts.every((n) => Number.isFinite(n))) {
        onStartScreen({
          kind: "region",
          x: parts[0],
          y: parts[1],
          width: parts[2],
          height: parts[3],
        });
      }
    }
  };

  const pickWindow = (title: string) => {
    closeMenu();
    onStartScreen({ kind: "window", title });
  };

  return (
    <span className="relative inline-flex">
      <Button
        variant="outline"
        size="sm"
        onClick={() => setMenu((m) => !m)}
        startIcon={<Monitor size={14} strokeWidth={1.75} />}
        title="Record the screen (attached to this note)"
      >
        Record screen
      </Button>
      {menu && (
        <>
          <span className="fixed inset-0 z-10" onClick={closeMenu} aria-hidden="true" />
          <span
            className="absolute right-0 z-20 min-w-[154px] p-1"
            style={{
              top: "calc(100% + 6px)",
              maxWidth: 360,
              background: "var(--surface)",
              border: "1px solid var(--line)",
              borderRadius: "var(--radius-lg)",
              boxShadow: "var(--shadow-pop)",
            }}
          >
            {windowChoices === null ? (
              <>
                <SectionLabel className="block px-2.5 pb-1 pt-1.5">Capture</SectionLabel>
                {(
                  [
                    ["full", "Full screen"],
                    ["window", "Window…"],
                    ["region", "Region…"],
                  ] as const
                ).map(([v, l]) => (
                  <button
                    key={v}
                    onClick={() => pick(v)}
                    className="block w-full cursor-pointer border-0 bg-transparent px-2.5 py-1.5 text-left text-[13px] text-text hover:bg-surface-3"
                    style={{ borderRadius: "var(--radius-sm)" }}
                  >
                    {l}
                  </button>
                ))}
              </>
            ) : (
              <>
                <SectionLabel className="block px-2.5 pb-1 pt-1.5">Pick a window</SectionLabel>
                <span className="block overflow-y-auto" style={{ maxHeight: 280 }}>
                  {windowChoices.map((title) => (
                    <button
                      key={title}
                      onClick={() => pickWindow(title)}
                      title={title}
                      className="block w-full cursor-pointer truncate border-0 bg-transparent px-2.5 py-1.5 text-left text-[13px] text-text hover:bg-surface-3"
                      style={{ borderRadius: "var(--radius-sm)" }}
                    >
                      {title}
                    </button>
                  ))}
                </span>
                {windowChoices.length === 0 && (
                  <span
                    className="block px-2.5 py-1.5 text-text-3"
                    style={{ fontSize: 12, lineHeight: 1.5 }}
                  >
                    No windows found — window capture is Windows-only for now.
                  </span>
                )}
                <button
                  onClick={() => setWindowChoices(null)}
                  className="block w-full cursor-pointer border-0 bg-transparent px-2.5 py-1.5 text-left text-[12px] text-text-3 hover:bg-surface-3"
                  style={{ borderRadius: "var(--radius-sm)" }}
                >
                  ‹ Back
                </button>
              </>
            )}
          </span>
        </>
      )}
    </span>
  );
}

/* ---- Title context row: passive context chips + a real "Show in folder"
   action Button set off by a divider. ---- */
function MetaRow({
  note,
  meeting,
  hasTranscript,
  folders,
  templates,
  templateId,
  setTemplateId,
  onMoveNote,
  onMeetingChanged,
  onTranscriptRestored,
  onShowInFolder,
  onOpenAttachment,
  onRemoveAttachment,
  privacy,
  onToggleKeepLocal,
  languageChip,
}: {
  note: Note;
  meeting: Meeting | null;
  privacy: MeetingPrivacy | null;
  onToggleKeepLocal: () => void;
  languageChip: ReactNode;
  hasTranscript: boolean;
  folders: Folder[];
  templates: Template[];
  templateId: string;
  setTemplateId: (id: string) => void;
  onMoveNote: (folderId: string | null) => void;
  onMeetingChanged: (meeting: Meeting) => void;
  onTranscriptRestored: (transcript: Transcript) => void;
  onShowInFolder: () => void;
  onOpenAttachment: (relPath: string) => void;
  onRemoveAttachment: (attachmentId: string) => void;
}) {
  const [opening, setOpening] = useState(false);
  // Meeting date editor (the date chip opens it on meeting notes).
  const [editingWhen, setEditingWhen] = useState(false);
  const [whenSaving, setWhenSaving] = useState(false);
  const [whenError, setWhenError] = useState<string | null>(null);
  const tplName =
    templates.find((t) => t.id === templateId)?.name ?? templates[0]?.name ?? "Template";
  const folderName = note.folder_id
    ? (folders.find((f) => f.id === note.folder_id)?.name ?? "Unfiled")
    : "Unfiled";
  const rec = meeting?.recording ?? null;
  const mins = rec ? Math.max(1, Math.round(rec.duration_ms / 60000)) : 0;
  const fileAtts = note.attachments.filter((a) => !isVideo(a));
  const when = fmtWhen(meeting?.started_at ?? note.created_at);

  return (
    <div className="flex flex-wrap items-center gap-2">
      {when && meeting ? (
        <button
          className={`${CHIP} cursor-pointer hover:bg-surface-3`}
          title="Edit meeting date & time"
          onClick={() => {
            setWhenError(null);
            setEditingWhen(true);
          }}
        >
          <Calendar size={13} strokeWidth={1.75} style={{ color: "var(--text-3)" }} /> {when}
        </button>
      ) : when ? (
        <span className={CHIP}>
          <Calendar size={13} strokeWidth={1.75} style={{ color: "var(--text-3)" }} /> {when}
        </span>
      ) : null}
      {editingWhen && meeting && (
        <DateTimePicker
          value={meeting.started_at}
          saving={whenSaving}
          error={whenError}
          onCancel={() => setEditingWhen(false)}
          onSave={(iso) => {
            setWhenSaving(true);
            setWhenError(null);
            api
              .updateMeetingStartedAt(meeting.id, iso)
              .then((updated) => {
                onMeetingChanged(updated);
                setEditingWhen(false);
              })
              .catch((e) => setWhenError(String(e)))
              .finally(() => setWhenSaving(false));
          }}
        />
      )}

      {languageChip}

      {/* template chip — a styled native select */}
      <span
        className={`${CHIP} relative cursor-pointer !p-0 hover:bg-surface-3`}
        title="Note template"
      >
        <span className="pointer-events-none inline-flex items-center gap-1.5 py-1 pl-2.5 pr-7">
          <LayoutTemplate size={13} strokeWidth={1.75} style={{ color: "var(--text-3)" }} />{" "}
          {tplName}
        </span>
        <ChevronDown
          size={12}
          strokeWidth={1.75}
          className="pointer-events-none absolute right-2 top-1/2 -translate-y-1/2"
          style={{ color: "var(--text-3)" }}
        />
        <select
          value={templateId}
          onChange={(e) => setTemplateId(e.target.value)}
          aria-label="Note template"
          className="absolute inset-0 h-full w-full cursor-pointer border-0 opacity-0"
        >
          {templates.map((t) => (
            <option key={t.id} value={t.id}>
              {t.name}
            </option>
          ))}
        </select>
      </span>

      {/* folder chip — a styled native select that files this note */}
      <span
        className={`${CHIP} relative cursor-pointer !p-0 hover:bg-surface-3`}
        title="Move to folder"
      >
        <span className="pointer-events-none inline-flex items-center gap-1.5 py-1 pl-2.5 pr-7">
          <FolderIcon size={13} strokeWidth={1.75} style={{ color: "var(--text-3)" }} />{" "}
          {folderName}
        </span>
        <ChevronDown
          size={12}
          strokeWidth={1.75}
          className="pointer-events-none absolute right-2 top-1/2 -translate-y-1/2"
          style={{ color: "var(--text-3)" }}
        />
        <select
          value={note.folder_id ?? ""}
          onChange={(e) => onMoveNote(e.target.value === "" ? null : e.target.value)}
          aria-label="Move to folder"
          className="absolute inset-0 h-full w-full cursor-pointer border-0 opacity-0"
        >
          <option value="">Unfiled</option>
          {folders.map((f) => (
            <option key={f.id} value={f.id}>
              {f.name}
            </option>
          ))}
        </select>
      </span>

      {meeting && (
        <AttendeeEditor
          meeting={meeting}
          hasTranscript={hasTranscript}
          onMeetingChanged={onMeetingChanged}
          onTranscriptRestored={onTranscriptRestored}
        />
      )}

      {meeting && (
        <button
          className={`${CHIP} ${privacy?.keep_local_from_folder ? "cursor-default" : "cursor-pointer hover:bg-surface-3"}`}
          style={
            isKeptLocal(privacy)
              ? { background: "var(--primary-soft)", color: "var(--primary-soft-text)" }
              : undefined
          }
          role="switch"
          aria-checked={isKeptLocal(privacy)}
          aria-label="Keep local (no cloud processing)"
          title={keepLocalTitle(privacy)}
          disabled={!privacy || privacy.keep_local_from_folder}
          onClick={onToggleKeepLocal}
        >
          {isKeptLocal(privacy) ? (
            <Lock size={13} strokeWidth={1.75} />
          ) : (
            <LockOpen size={13} strokeWidth={1.75} style={{ color: "var(--text-3)" }} />
          )}{" "}
          {privacy?.keep_local_from_folder
            ? "Kept local (folder)"
            : isKeptLocal(privacy)
              ? "Kept local"
              : "Keep local"}
        </button>
      )}

      {rec &&
        (privacy?.audio_deleted_at ? (
          <span
            className={CHIP}
            title="Your retention setting deleted this recording's audio. The transcript and notes are kept."
          >
            <Mic size={13} strokeWidth={1.75} style={{ color: "var(--text-3)" }} /> Audio deleted
            per retention
          </span>
        ) : (
          <span className={CHIP}>
            <Mic size={13} strokeWidth={1.75} style={{ color: "var(--rec)" }} /> Recorded · {mins}{" "}
            min
          </span>
        ))}

      {fileAtts.map((a) => (
        <span
          key={a.id}
          className={`${CHIP} group cursor-pointer border-dashed hover:bg-surface-3`}
        >
          <button
            className="inline-flex cursor-pointer items-center gap-1.5 border-0 bg-transparent p-0 text-inherit"
            title="Open"
            onClick={() => onOpenAttachment(a.rel_path)}
          >
            <Paperclip size={13} strokeWidth={1.75} style={{ color: "var(--text-3)" }} />{" "}
            {a.file_name}
          </button>
          <button
            title="Remove attachment"
            onClick={() => onRemoveAttachment(a.id)}
            className="ml-0.5 hidden cursor-pointer rounded p-0.5 text-text-3 hover:text-rec group-hover:inline-flex"
          >
            <X size={11} strokeWidth={2} />
          </button>
        </span>
      ))}

      {/* Secondary action — a real Button (not a chip): reveals this note's local folder */}
      <span
        className="mx-1 h-[18px] w-px flex-none"
        style={{ background: "var(--line)" }}
        aria-hidden="true"
      />
      <Button
        variant="outline"
        size="sm"
        title="Show in folder — open this note's folder on this machine (audio, transcript & files stay local)"
        onClick={() => {
          setOpening(true);
          onShowInFolder();
          window.setTimeout(() => setOpening(false), 1300);
        }}
        startIcon={
          <FolderIcon size={14} strokeWidth={1.75} style={{ color: "var(--primary-text)" }} />
        }
      >
        {opening ? "Opening…" : "Show in folder"}
      </Button>
    </div>
  );
}

/* ---- Floating Granola-style view switcher ---- */
function SwitchSeg({
  active,
  onClick,
  icon,
  label,
  busy,
}: {
  active: boolean;
  onClick: () => void;
  icon: ReactNode;
  label: string;
  busy?: boolean;
}) {
  return (
    <button
      onClick={onClick}
      title={label}
      className={`inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-full border-0 px-[15px] py-2 text-[12.5px] font-semibold transition-colors ${
        active ? "bg-primary text-on-primary" : "bg-transparent text-text-2 hover:bg-surface-3"
      }`}
    >
      {icon}
      {label}
      {busy && (
        <span
          className="ml-0.5 h-1.5 w-1.5 rounded-full bg-current"
          style={{ animation: "fly-pulse-dot 1.2s ease infinite" }}
        />
      )}
    </button>
  );
}

function ViewSwitcher({
  view,
  setView,
  hasMeeting,
  enhanced,
  transcriptBusy,
  onEnhance,
  enhancing,
  children,
}: {
  view: View;
  setView: (v: View) => void;
  hasMeeting: boolean;
  enhanced: boolean;
  transcriptBusy: boolean;
  onEnhance: () => void;
  enhancing: boolean;
  /** The Ask composer (and its answer sheet, anchored above this dock). */
  children?: ReactNode;
}) {
  return (
    // The dock's empty space lets clicks through to the note under it; only
    // its controls (and the answer sheet anchored to it) take them.
    <div className="print:hidden pointer-events-none absolute bottom-5 left-1/2 z-[8] flex w-[min(760px,calc(100%-24px))] -translate-x-1/2 flex-wrap items-center justify-center gap-2.5 [&>*]:pointer-events-auto">
      <div
        className="flex items-center gap-[3px] rounded-full border border-line bg-surface p-1"
        style={{ boxShadow: "var(--shadow-lg)" }}
      >
        {hasMeeting && (
          <SwitchSeg
            active={view === "transcript"}
            onClick={() => setView("transcript")}
            icon={<AudioWaveform size={16} strokeWidth={1.75} />}
            label="Transcript"
            busy={transcriptBusy}
          />
        )}
        <SwitchSeg
          active={view === "notes"}
          onClick={() => setView("notes")}
          icon={<List size={16} strokeWidth={1.75} />}
          label="Notes"
        />
        {enhanced && (
          <SwitchSeg
            active={view === "enhanced"}
            onClick={() => setView("enhanced")}
            icon={<Sparkles size={16} strokeWidth={1.75} />}
            label="Enhanced"
          />
        )}
      </div>
      {view === "notes" && (
        <button
          onClick={onEnhance}
          disabled={enhancing}
          title={enhanced ? "Re-enhance with AI" : "Enhance with AI"}
          className="inline-flex items-center gap-1.5 whitespace-nowrap rounded-full border px-4 py-2.5 text-[12.5px] font-semibold"
          style={{
            background: "var(--primary-soft)",
            color: "var(--primary-soft-text)",
            borderColor: "var(--primary-border)",
            boxShadow: "var(--shadow-lg)",
            cursor: enhancing ? "default" : "pointer",
            opacity: enhancing ? 0.7 : 1,
          }}
        >
          <Sparkles size={16} strokeWidth={1.75} />
          {enhancing ? "Enhancing…" : enhanced ? "Re-enhance" : "Enhance"}
        </button>
      )}
      {children}
    </div>
  );
}

export default function Editor({
  note,
  askStore,
  meeting,
  meetings,
  onSelectMeeting,
  transcript,
  cleanedTranscript,
  pipeStage,
  pipeDetail,
  pipelineError,
  modelProgress,
  engine,
  engineInstalling,
  recStatus,
  screenStatus,
  importStaged,
  folders,
  templates,
  dataDir,
  onNoteChanged,
  onMeetingChanged,
  onTranscriptRestored,
  onMoveNote,
  onStartRecording,
  onStartScreen,
  onStopScreen,
  onTranscribe,
  onTranscribeIn,
  onError,
  onImportTranscribe,
  onImportCancel,
  onInstallEngine,
  onOpenSettings,
  onRelabel,
  onEditSegment,
  onOpenSourceElsewhere,
  pendingZoom = null,
  onPendingZoomDone,
}: Props) {
  const [title, setTitle] = useState(note.title);
  // A note opened with the "Untitled" it was created with shows that as the
  // placeholder, so typing replaces it. Cleared by the first edit, so text
  // the user types that happens to read "Untitled" stays on screen.
  const [untitledPristine, setUntitledPristine] = useState(note.title === UNTITLED);
  const [scratchpad, setScratchpad] = useState(note.scratchpad);
  // Bumped when the editable content must reload (note switch / external insert);
  // NOT bumped on the user's own typing, so the caret never jumps.
  const [notesRev, setNotesRev] = useState(0);
  const [saveState, setSaveState] = useState<"saved" | "saving">("saved");
  const [view, setView] = useState<View>(() => (note.blocks.length > 0 ? "enhanced" : "notes"));
  const [templateId, setTemplateId] = useState("tpl-general");
  const [enhancing, setEnhancing] = useState(false);
  const [enhanceError, setEnhanceError] = useState<string | null>(null);
  const [enhanceReport, setEnhanceReport] = useState<EnhanceReport | null>(null);
  const [askOpen, setAskOpen] = useState(false);
  // Whether the Ask sheet is pinned beside the note (wide windows only;
  // remembered). The chat itself is set up below, once hasMeeting is known.
  const askInputRef = useRef<HTMLTextAreaElement>(null);
  const wideWindow = useWideWindow();
  const [askPinPref, setAskPinPref] = useState(false);
  useEffect(() => {
    api
      .getAppSetting("ui.ask.pinned")
      .then((v) => setAskPinPref(v === "true"))
      .catch(() => {});
  }, []);
  const askPinned = askPinPref && wideWindow;
  const toggleAskPin = () => {
    const next = !askPinPref;
    setAskPinPref(next);
    void api.setAppSetting("ui.ask.pinned", String(next)).catch(() => {});
  };
  const [zoomIds, setZoomIds] = useState<string[]>([]);
  // The recording a zoom points into: highlights wait for its transcript, so
  // the transcript view scrolls to them once it's shown.
  const [zoomMeetingId, setZoomMeetingId] = useState<string | null>(null);
  // Poster rel paths keyed by attachment id — doubles as a session cache when
  // switching between notes. Requested ids are tracked so each video is asked
  // for at most once per session.
  const [videoThumbs, setVideoThumbs] = useState<Record<string, string>>({});
  const thumbReqs = useRef<Set<string>>(new Set());
  const [lightboxAtt, setLightboxAtt] = useState<Attachment | null>(null);
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const [exportState, setExportState] = useState<"idle" | "saved" | "failed">("idle");
  const saveTimer = useRef<number | null>(null);
  const noteIdRef = useRef(note.id);

  // Privacy state of the shown meeting (Keep local, retention). Re-read when
  // the note moves folders or a keep-local change is announced elsewhere.
  const [privacy, setPrivacy] = useState<MeetingPrivacy | null>(null);
  const privacyMeetingId = meeting?.id ?? null;
  useEffect(() => {
    if (!privacyMeetingId) {
      setPrivacy(null);
      return;
    }
    let live = true;
    const load = () =>
      api
        .getMeetingPrivacy(privacyMeetingId)
        .then((p) => live && setPrivacy(p))
        .catch(() => {});
    void load();
    window.addEventListener(PRIVACY_CHANGED_EVENT, load);
    return () => {
      live = false;
      window.removeEventListener(PRIVACY_CHANGED_EVENT, load);
    };
  }, [privacyMeetingId, note.folder_id]);
  const toggleKeepLocal = () => {
    if (!privacy || privacy.keep_local_from_folder) return;
    const before = privacy;
    const next = !privacy.keep_local;
    setPrivacy({ ...privacy, keep_local: next });
    api
      .setNoteKeepLocal(note.id, next)
      .then(() => window.dispatchEvent(new Event(PRIVACY_CHANGED_EVENT)))
      .catch(() => setPrivacy(before));
  };
  const audioDeleted = !!privacy?.audio_deleted_at;

  // Spoken language of the shown meeting. Read again when its transcript
  // changes or a run starts or ends: a run shows its own, and sets it.
  const running = pipeStage != null;
  const language = useMeetingLanguage(meeting?.id ?? null, transcript, running);
  // Recording into a note that has one keeps its earlier transcript on screen:
  // only this meeting's own counts.
  const transcribed =
    transcript != null &&
    transcript.meeting_id === meeting?.id &&
    !(recStatus.active && recStatus.meeting_id === meeting.id);
  const choice = languageChoice({
    hasTranscript: transcribed,
    stage: pipeStage,
    audioDeleted,
  });
  // The language the last re-run was asked for. If it fails, the chip is back
  // to the old transcript's, so the failure and the next try name this one.
  const [asked, setAsked] = useState<{ meetingId: string; language: string } | null>(null);
  useEffect(() => {
    if (!running && !pipelineError) setAsked(null);
  }, [running, pipelineError]);
  const failedIn =
    pipelineError && transcribed && asked?.meetingId === meeting?.id
      ? (asked?.language ?? null)
      : null;
  const languageMenuRef = useRef<HTMLSelectElement>(null);
  // The re-run dialog, for the meeting it was opened on.
  const [rerun, setRerun] = useState<{ meetingId: string; language: string } | null>(null);
  const askRerun = (value?: string) => {
    if (!meeting || !language) return;
    const initial = value ?? failedIn ?? language.saved ?? language.info.fallback;
    setRerun({ meetingId: meeting.id, language: initial });
  };
  const pickLanguage = (value: string) => {
    if (!language) return;
    if (choice === "save") {
      void language.save(value).catch(() => onError?.(LANGUAGE_NOT_SAVED));
    } else {
      askRerun(value);
    }
  };

  const enhanced = note.blocks.length > 0;
  const isRecordingThisNote = recStatus.active && recStatus.note_id === note.id;
  const hasMeeting = meeting != null || (isRecordingThisNote && recStatus.meeting_id != null);
  // Ask chat for this note (ephemeral; resets on note switch).
  const ask = useAskChat(note.id, { hasMeeting, store: askStore });
  // Names @ suggests: this meeting's attendees and named speakers.
  const askPeople = useMemo(
    () =>
      namedSpeakers([
        ...(meeting?.attendees ?? []).map((a) => a.name.trim() || a.email || ""),
        ...(transcript?.speakers ?? []).map((s) => s.label),
      ]),
    [meeting?.attendees, transcript?.speakers],
  );
  // Ask from anywhere (the sidebar entry, Ctrl/Cmd+J): this note's Ask.
  const { setScope: setAskScope } = ask;
  useEffect(() => {
    const onOpenAsk = (e: Event) => {
      const detail = (e as CustomEvent<OpenAskDetail>).detail ?? {};
      if (detail.scope === "all") setAskScope(ALL_SCOPE);
      setAskOpen(true);
      askInputRef.current?.focus();
    };
    window.addEventListener(OPEN_ASK_EVENT, onOpenAsk);
    return () => window.removeEventListener(OPEN_ASK_EVENT, onOpenAsk);
  }, [setAskScope]);

  // Swap editor contents when a different note is opened.
  useEffect(() => {
    if (noteIdRef.current !== note.id) {
      noteIdRef.current = note.id;
      setTitle(note.title);
      setUntitledPristine(note.title === UNTITLED);
      setScratchpad(note.scratchpad);
      setNotesRev((r) => r + 1);
      setSaveState("saved");
      setView(note.blocks.length > 0 ? "enhanced" : "notes");
      setEnhanceError(null);
      setEnhanceReport(null);
      setAskOpen(false);
      setZoomIds([]);
      setLightboxAtt(null);
    }
  }, [note]);

  // Lazily create missing poster frames (ffmpeg sidecar, native side) when a
  // note's videos are first shown; failures just keep the CSS placeholder.
  useEffect(() => {
    for (const v of note.attachments.filter(isVideo)) {
      if (thumbReqs.current.has(v.id)) continue;
      thumbReqs.current.add(v.id);
      api
        .ensureVideoThumbnail(v.rel_path)
        .then((rel) => {
          if (rel) setVideoThumbs((m) => ({ ...m, [v.id]: rel }));
        })
        .catch(() => {});
    }
  }, [note.attachments]);

  // Keep the active view valid for this note.
  useEffect(() => {
    if (view === "transcript" && !hasMeeting) setView("notes");
    if (view === "enhanced" && !enhanced) setView("notes");
  }, [note.id, hasMeeting, enhanced, view]);

  // External scratchpad changes (the note re-read with new notes text).
  // (Ask's Insert adds AI blocks, not scratchpad text.)
  useEffect(() => {
    if (noteIdRef.current === note.id && note.scratchpad !== scratchpad && saveState === "saved") {
      setScratchpad(note.scratchpad);
      setNotesRev((r) => r + 1);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [note.scratchpad]);

  // An imported note is titled after its first file. Until it's renamed,
  // the title follows the queue's first file as files are removed or moved.
  const followImportTitle = (before: ImportFile[], after: ImportFile[]) => {
    // Only before the files are joined into the meeting's recording: after
    // that, the staged list's paths point into the meeting folder.
    if (meeting?.recording) return;
    const to = followedImportTitle(title, before, after);
    if (to == null) return;
    setTitle(to);
    scheduleSave(to, scratchpad);
  };

  const scheduleSave = (nextTitle: string, nextScratchpad: string) => {
    setSaveState("saving");
    if (saveTimer.current !== null) window.clearTimeout(saveTimer.current);
    saveTimer.current = window.setTimeout(() => {
      void (async () => {
        try {
          let updated = note;
          if (nextTitle.trim() && nextTitle !== note.title) {
            updated = await api.updateNoteTitle(note.id, nextTitle);
          }
          if (nextScratchpad !== note.scratchpad) {
            updated = await api.updateNoteScratchpad(note.id, nextScratchpad);
          }
          onNoteChanged(updated);
          setSaveState("saved");
        } catch (e) {
          console.error("save failed", e);
        }
      })();
    }, 600);
  };

  const attach = async () => {
    const updated = await api.attachFile(note.id);
    if (updated) onNoteChanged(updated);
  };

  const removeAttachment = async (attachmentId: string) => {
    const updated = await api.removeAttachment(note.id, attachmentId);
    onNoteChanged(updated);
  };

  const enhance = async () => {
    setEnhancing(true);
    setEnhanceError(null);
    setEnhanceReport(null);
    try {
      const reply = await api.enhanceNote(note.id, templateId);
      onNoteChanged(reply.note);
      setEnhanceReport(reply.report);
      setView("enhanced");
    } catch (e) {
      setEnhanceError(String(e));
    } finally {
      setEnhancing(false);
    }
  };

  const onNotesChange = (md: string) => {
    setScratchpad(md);
    scheduleSave(title, md);
  };

  // Copy the whole note as plain markdown (the same flattened document that
  // lives in the notes/ folder on disk). The clipboard write happens on the
  // native side (webview clipboard APIs are patchy); feedback is inline on
  // the button.
  const copyTimer = useRef<number | null>(null);
  const copyMarkdown = async () => {
    try {
      await api.copyNoteMarkdown(note.id);
      setCopyState("copied");
    } catch (e) {
      console.error("copy markdown failed", e);
      setCopyState("failed");
    }
    if (copyTimer.current !== null) window.clearTimeout(copyTimer.current);
    copyTimer.current = window.setTimeout(() => setCopyState("idle"), 1800);
  };

  // Save-as copy of the note's markdown mirror (native save dialog).
  const exportTimer = useRef<number | null>(null);
  const exportMarkdown = async () => {
    let next: "idle" | "saved" | "failed";
    try {
      const path = await api.exportNote(note.id);
      if (path == null) return; // user cancelled the dialog — no feedback
      next = "saved";
    } catch (e) {
      console.error("export markdown failed", e);
      next = "failed";
    }
    setExportState(next);
    if (exportTimer.current !== null) window.clearTimeout(exportTimer.current);
    exportTimer.current = window.setTimeout(() => setExportState("idle"), 1800);
  };

  const zoom = (segmentIds: string[], meetingId?: string) => {
    setZoomIds(segmentIds);
    setZoomMeetingId(meetingId ?? null);
    // A source in an earlier recording of this note opens that recording.
    const target = meetingId ? meetings.find((m) => m.id === meetingId) : undefined;
    if (target && target.id !== meeting?.id) onSelectMeeting(target);
    if (hasMeeting) setView("transcript");
  };
  const highlightIds =
    zoomMeetingId && transcript?.meeting_id !== zoomMeetingId ? NO_HIGHLIGHT : zoomIds;

  // An Ask source: this note's own recordings open here; another note's
  // meeting opens that note (App), at the same lines.
  const ownsMeeting = (id: string) => meeting?.id === id || meetings.some((m) => m.id === id);
  const openAskSource = ({
    meetingId,
    noteId,
    segmentIds,
  }: {
    meetingId: string;
    noteId?: string;
    segmentIds: string[];
  }) => {
    // A floating sheet would cover the line it opens; a pinned one doesn't.
    // (The chat stays: reopening the sheet shows it.)
    if (!askPinned) setAskOpen(false);
    if (ownsMeeting(meetingId) || noteId === note.id) zoom(segmentIds, meetingId);
    else onOpenSourceElsewhere?.(meetingId, segmentIds, noteId);
  };
  // A source opened from elsewhere lands here once this note (and the
  // recording it points into) is loaded.
  const zoomRef = useRef(zoom);
  useEffect(() => {
    zoomRef.current = zoom;
  });
  const doneZoom = useRef<number | null>(null);
  const pendingKnown =
    !!pendingZoom &&
    (meeting?.id === pendingZoom.meetingId || meetings.some((m) => m.id === pendingZoom.meetingId));
  useEffect(() => {
    if (!pendingZoom || pendingZoom.noteId !== note.id || !pendingKnown) return;
    if (doneZoom.current === pendingZoom.nonce) return;
    doneZoom.current = pendingZoom.nonce;
    zoomRef.current(pendingZoom.segmentIds, pendingZoom.meetingId);
    onPendingZoomDone?.();
  }, [pendingZoom, pendingKnown, note.id, onPendingZoomDone]);

  // "Someone else…" in the transcript speaker dropdown: add the person to the
  // attendee list AND assign them to the speaker in one step. The attendee
  // update marks the list user-confirmed (they're telling us who was there).
  const assignNewAttendee = async (speakerKey: string, name: string) => {
    if (!meeting) return;
    onRelabel(speakerKey, name);
    const already = meeting.attendees.some(
      (a) => (a.name.trim() || a.email || "").toLowerCase() === name.toLowerCase(),
    );
    if (!already && name.toLowerCase() !== "you") {
      try {
        const updated = await api.updateMeetingAttendees(meeting.id, [
          ...meeting.attendees,
          { name },
        ]);
        onMeetingChanged(updated);
      } catch (e) {
        console.error("adding attendee failed", e);
      }
    }
  };

  const rec = meeting?.recording ?? null;
  // full-quality playback mix first; older recordings fall back to the
  // 16 kHz ASR mixdown, then raw channels
  const audioPath =
    rec?.playback_path || rec?.mixed_path || rec?.mic_path || rec?.system_path || null;
  // The backend picks the file to stream (prepare_playback): the stored mix,
  // or, for a compressed recording, a mix rebuilt from its lossless sources
  // on the first Play. Absolute path -> asset URL for the <audio> element.
  const meetingId = meeting?.id ?? null;
  const [playback, setPlayback] = useState<{
    meetingId: string;
    path: string | null;
    needsBuild: boolean;
  } | null>(null);
  const recKey = rec
    ? `${rec.mic_path}|${rec.system_path}|${rec.mixed_path}|${rec.playback_path ?? ""}`
    : "";
  useEffect(() => {
    setPlayback(null);
    if (!meetingId || !recKey) return;
    let live = true;
    api
      .preparePlayback(meetingId, false)
      .then((p) => {
        if (live && p) setPlayback({ meetingId, path: p.path, needsBuild: p.needs_build });
      })
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [meetingId, recKey]);
  const shown = playback && playback.meetingId === meetingId ? playback : null;
  const audioSrc = shown?.path ? convertFileSrc(shown.path) : null;
  const buildPlayback =
    shown?.needsBuild && meetingId
      ? async () => {
          const p = await api.preparePlayback(meetingId, true);
          if (!p?.path) return null;
          setPlayback({ meetingId, path: p.path, needsBuild: false });
          return convertFileSrc(p.path);
        }
      : undefined;
  // Playing: keep background compression off this meeting's files.
  const keepPlaybackAlive = meetingId
    ? () => void api.preparePlayback(meetingId, false).catch(() => {})
    : undefined;
  // The loaded file went away (compressed while the note was open): ask
  // again, once per file, so Play rebuilds from what's stored now.
  const erroredPath = useRef<string | null>(null);
  const reloadPlayback =
    meetingId && shown?.path
      ? () => {
          const failedPath = shown.path;
          if (erroredPath.current === failedPath) return;
          erroredPath.current = failedPath;
          api
            .preparePlayback(meetingId, false)
            .then((p) => {
              if (p && p.path !== failedPath) {
                setPlayback({ meetingId, path: p.path, needsBuild: p.needs_build });
              }
            })
            .catch(() => {});
        }
      : undefined;
  const videos = note.attachments.filter(isVideo);
  const playOutside = () =>
    meetingId ? api.openPlayback(meetingId) : Promise.reject(new Error("no recording"));
  const openAttachmentRel = (relPath: string) => void api.openAttachment(relPath);
  const videoThumbSrc = (att: Attachment) =>
    videoThumbs[att.id] ? toAssetSrc(dataDir, videoThumbs[att.id]) : null;
  const openVideo = (att: Attachment) => {
    // No data dir → no asset URL possible; keep the old system-player path.
    if (!dataDir) {
      void api.openAttachment(att.rel_path);
      return;
    }
    setLightboxAtt(att);
  };
  const showInFolder = () => {
    const p = rec?.mixed_path || rec?.mic_path || note.attachments[0]?.rel_path || null;
    if (p) void api.revealAttachment(p);
    else void api.revealDataDir();
  };

  // Import-staged note: the queue replaces every view until the transcript
  // lands, then the note renders (and behaves) like any recorded note.
  const pendingImport = importStaged != null && transcript == null;
  const showTranscript = !pendingImport && view === "transcript" && hasMeeting;
  const showEnhanced = !pendingImport && view === "enhanced" && enhanced;
  const showNotes = !pendingImport && !showTranscript && !showEnhanced;
  // Screen clips show in every view: full width in Transcript, small tiles
  // above the notes in Notes and Enhanced.
  const clipStrip = (compact: boolean) =>
    videos.length > 0 ? (
      <VideoStrip videos={videos} thumbFor={videoThumbSrc} onOpen={openVideo} compact={compact} />
    ) : null;
  const template = templates.find((t) => t.id === templateId) ?? templates[0];

  return (
    <div className="flex h-full min-w-0 flex-1">
      <div className="relative flex min-w-0 flex-1 flex-col bg-surface">
        {/* controls bar */}
        <div className="print:hidden flex flex-wrap items-center justify-end gap-2 border-b border-line px-6 py-2.5">
          {!recStatus.active && !pendingImport && (
            <Button
              variant="record"
              size="sm"
              onClick={onStartRecording}
              title="Record this meeting (mic + system audio)"
              startIcon={<span className="h-2 w-2 rounded-full bg-white" />}
            >
              Record
            </Button>
          )}
          {!pendingImport && (
            <ScreenControl
              screenStatus={screenStatus}
              onStartScreen={onStartScreen}
              onStopScreen={onStopScreen}
            />
          )}
          <span className="h-5 w-px" style={{ background: "var(--line)" }} />
          <Button
            variant="ghost"
            size="sm"
            title="Attach file"
            onClick={() => void attach()}
            className="!px-2"
          >
            <Paperclip size={15} strokeWidth={1.75} />
          </Button>
          <Button
            variant="ghost"
            size="sm"
            title="Copy this note as Markdown"
            onClick={() => void copyMarkdown()}
            className="!px-2"
            style={
              copyState === "copied"
                ? { color: "var(--success-text)" }
                : copyState === "failed"
                  ? { color: "var(--error-text)" }
                  : undefined
            }
          >
            {copyState === "copied" ? (
              <>
                <Check size={15} strokeWidth={2} /> Copied
              </>
            ) : copyState === "failed" ? (
              <>
                <Copy size={15} strokeWidth={1.75} /> Copy failed
              </>
            ) : (
              <Copy size={15} strokeWidth={1.75} />
            )}
          </Button>
          <Button
            variant="ghost"
            size="sm"
            title="Save this note as a Markdown file"
            onClick={() => void exportMarkdown()}
            className="!px-2"
            style={
              exportState === "saved"
                ? { color: "var(--success-text)" }
                : exportState === "failed"
                  ? { color: "var(--error-text)" }
                  : undefined
            }
          >
            {exportState === "saved" ? (
              <>
                <Check size={15} strokeWidth={2} /> Saved
              </>
            ) : exportState === "failed" ? (
              <>
                <FileDown size={15} strokeWidth={1.75} /> Save failed
              </>
            ) : (
              <FileDown size={15} strokeWidth={1.75} />
            )}
          </Button>
          <Button
            variant="ghost"
            size="sm"
            title="Print or save as PDF (only the note content prints)"
            onClick={() => window.print()}
            className="!px-2"
          >
            <Printer size={15} strokeWidth={1.75} />
          </Button>
          <span className="ml-0.5 w-14 text-right text-xs" style={{ color: "var(--text-3)" }}>
            {saveState === "saving" ? "saving…" : "saved"}
          </span>
        </div>

        {/* title + meta (fixed context above the toggled content) */}
        <div className="px-6 pb-3.5 pt-5">
          <div className="mx-auto max-w-[var(--content-max)]">
            <input
              value={untitledPristine && title === UNTITLED ? "" : title}
              onChange={(e) => {
                setUntitledPristine(false);
                setTitle(e.target.value);
                scheduleSave(e.target.value, scratchpad);
              }}
              placeholder="Untitled"
              className="mb-3 w-full bg-transparent font-display text-[28px] font-bold tracking-[-0.02em] text-text outline-none placeholder:text-text-3"
            />
            <MetaRow
              note={note}
              meeting={meeting}
              hasTranscript={transcript != null}
              folders={folders}
              templates={templates}
              templateId={templateId}
              setTemplateId={setTemplateId}
              onMoveNote={onMoveNote}
              onMeetingChanged={onMeetingChanged}
              onTranscriptRestored={onTranscriptRestored}
              onShowInFolder={showInFolder}
              onOpenAttachment={openAttachmentRel}
              onRemoveAttachment={(id) => void removeAttachment(id)}
              privacy={privacy}
              onToggleKeepLocal={toggleKeepLocal}
              languageChip={
                language &&
                !pendingImport && (
                  <LanguageChip
                    className={CHIP}
                    info={language.info}
                    saved={language.saved}
                    hasTranscript={transcribed}
                    choice={choice}
                    onPick={pickLanguage}
                    menuRef={languageMenuRef}
                  />
                )
              }
            />
          </div>
        </div>

        {/* single content region — one view at a time (extra bottom room for
            the dock, which wraps to two rows on narrow windows) */}
        <div className="min-h-0 flex-1 overflow-y-auto pb-6">
          <div
            className={`mx-auto max-w-[var(--content-max)] px-6 ${showNotes ? "" : "pb-28 pt-5"}`}
          >
            {enhanceError && (
              <div
                className="mt-4 mb-4 rounded-xl border border-line px-4 py-3 text-[13px]"
                style={{ background: "var(--error-soft)", color: "var(--error-text)" }}
              >
                {enhanceError}
              </div>
            )}

            {/* Import queue — replaces the note content until transcription completes */}
            {pendingImport && importStaged && (
              <ImportQueue
                staged={importStaged}
                pipeStage={pipeStage}
                pipeDetail={pipeDetail}
                pipelineError={pipelineError}
                onTranscribe={onImportTranscribe}
                onRetry={onTranscribe}
                onCancel={onImportCancel}
                onFilesChange={followImportTitle}
                onError={onError}
              />
            )}

            {/* Transcript view — live pane stays mounted while recording so it keeps
                listening; it's only shown when the Transcript view is active. */}
            {isRecordingThisNote && recStatus.meeting_id && (
              <div style={{ display: showTranscript ? "block" : "none" }}>
                <LivePane
                  meetingId={recStatus.meeting_id}
                  language={language && (language.saved ?? language.info.fallback)}
                  audioTrouble={audioInTrouble(recStatus.warnings)}
                />
              </div>
            )}
            {showTranscript && !isRecordingThisNote && meeting && (
              <div>
                {meetings.length > 1 && (
                  <div className="mb-3.5 flex flex-wrap items-center gap-1.5">
                    <span
                      className="text-[10.5px] font-semibold uppercase"
                      style={{ letterSpacing: ".07em", color: "var(--text-3)" }}
                    >
                      Recordings
                    </span>
                    {meetings.map((m, i) => {
                      const active = m.id === meeting.id;
                      return (
                        <button
                          key={m.id}
                          onClick={() => !active && onSelectMeeting(m)}
                          title={
                            active
                              ? "Currently shown"
                              : "Show this recording's transcript and audio"
                          }
                          className={`inline-flex cursor-pointer items-center gap-1.5 rounded-full border px-2.5 py-1 text-[12px] font-semibold ${
                            active
                              ? "border-transparent bg-primary text-on-primary"
                              : "border-line bg-surface-2 text-text-2 hover:bg-surface-3"
                          }`}
                        >
                          <Mic size={11} strokeWidth={1.75} />
                          {fmtWhen(m.started_at)}
                          {i === 0 ? " · latest" : ""}
                        </button>
                      );
                    })}
                  </div>
                )}
                {audioDeleted && (
                  <p className="mb-3 text-[12.5px] text-text-3">
                    Audio deleted on{" "}
                    {new Date(privacy?.audio_deleted_at ?? "").toLocaleDateString()} by your
                    retention setting (Settings → Privacy). The transcript and notes are kept.
                  </p>
                )}
                {audioPath && !audioDeleted && (
                  <AudioPlayer
                    src={audioSrc}
                    durationMs={rec?.duration_ms ?? 0}
                    onFallback={playOutside}
                    onBuild={buildPlayback}
                    onKeepAlive={keepPlaybackAlive}
                    onSourceError={reloadPlayback}
                  />
                )}
                {clipStrip(false)}
                <TranscriptPanel
                  meeting={meeting}
                  transcript={transcript}
                  cleaned={cleanedTranscript}
                  stage={pipeStage}
                  stageDetail={pipeDetail}
                  modelProgress={modelProgress}
                  pipelineError={pipelineError}
                  engine={engine}
                  engineInstalling={engineInstalling}
                  highlightIds={highlightIds}
                  onTranscribe={onTranscribe}
                  failedIn={failedIn && language && languageLabel(language.info.options, failedIn)}
                  onRerun={() => askRerun()}
                  onInstallEngine={onInstallEngine}
                  onOpenSettings={onOpenSettings}
                  onRelabel={onRelabel}
                  onAssignNewAttendee={(key, name) => void assignNewAttendee(key, name)}
                  onEditSegment={onEditSegment}
                />
              </div>
            )}

            {/* Enhanced view */}
            {showEnhanced && (
              <>
                {clipStrip(true)}
                {enhanceReport && (
                  <EnhanceNotices report={enhanceReport} onDismiss={() => setEnhanceReport(null)} />
                )}
                <EnhancedDoc
                  note={note}
                  onNoteChanged={onNoteChanged}
                  onZoom={zoom}
                  transcript={transcript}
                  meetings={meetings}
                  enhancing={enhancing}
                />
              </>
            )}
          </div>

          {/* Notes view — full-width (format bar spans, editable is centered);
              stays mounted via a display toggle so content/caret survive view switches. */}
          <div style={{ display: showNotes ? "block" : "none" }}>
            <NotesEditor
              markdown={scratchpad}
              revision={notesRev}
              onChange={onNotesChange}
              placeholder={
                hasMeeting
                  ? "Write what matters to you. Enhance keeps your words and fills in the rest from the transcript."
                  : "Write your notes. Enhance keeps your words and sorts them into sections."
              }
              sections={template ? templateSections(template.structure_hint) : []}
              header={showNotes ? clipStrip(true) : null}
            />
          </div>
        </div>

        {/* floating view switcher (Granola-style) — hidden while an import is staged */}
        {!pendingImport && (
          <ViewSwitcher
            view={view}
            setView={setView}
            hasMeeting={hasMeeting}
            enhanced={enhanced}
            transcriptBusy={!!pipeStage || isRecordingThisNote}
            onEnhance={() => void enhance()}
            enhancing={enhancing}
          >
            <AskComposer
              chat={ask}
              inputRef={askInputRef}
              open={askOpen}
              onOpen={() => setAskOpen(true)}
              placeholder={hasMeeting ? "Ask about this meeting" : "Ask about this note"}
              people={askPeople}
            />
            {askOpen && !askPinned && (
              <AskSheet
                chat={ask}
                inputRef={askInputRef}
                hasMeeting={hasMeeting}
                keptLocal={isKeptLocal(privacy)}
                pinned={false}
                canPin={wideWindow}
                onTogglePin={toggleAskPin}
                onClose={() => setAskOpen(false)}
                insertNoteId={note.id}
                onNoteChanged={onNoteChanged}
                onOpenSource={openAskSource}
                onShowInserted={() => setView("enhanced")}
              />
            )}
          </ViewSwitcher>
        )}
      </div>

      {/* Pinned Ask sheet: a column beside the note on wide windows */}
      {askOpen && askPinned && !pendingImport && (
        <div className="print:hidden relative flex-none" style={{ width: "var(--ask-pinned-w)" }}>
          <AskSheet
            chat={ask}
            inputRef={askInputRef}
            hasMeeting={hasMeeting}
            keptLocal={isKeptLocal(privacy)}
            pinned
            canPin={wideWindow}
            onTogglePin={toggleAskPin}
            onClose={() => setAskOpen(false)}
            insertNoteId={note.id}
            onNoteChanged={onNoteChanged}
            onOpenSource={openAskSource}
            onShowInserted={() => setView("enhanced")}
          />
        </div>
      )}

      {rerun && language && rerun.meetingId === meeting?.id && (
        <RerunDialog
          info={language.info}
          initial={rerun.language}
          restart={choice === "restart"}
          replacesTranscript={transcribed}
          onClose={() => setRerun(null)}
          onConfirm={(value) => {
            setRerun(null);
            setAsked({ meetingId: rerun.meetingId, language: value });
            onTranscribeIn?.(value);
            // "Re-run transcription" is gone while it runs: don't lose focus
            requestAnimationFrame(() => {
              if (document.activeElement === document.body) languageMenuRef.current?.focus();
            });
          }}
        />
      )}

      {lightboxAtt && (
        <VideoLightbox
          att={lightboxAtt}
          src={toAssetSrc(dataDir, lightboxAtt.rel_path)}
          poster={videoThumbSrc(lightboxAtt)}
          onClose={() => setLightboxAtt(null)}
        />
      )}
    </div>
  );
}
