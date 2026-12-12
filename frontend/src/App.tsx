import { useCallback, useEffect, useMemo, useReducer, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { PanelLeft } from "lucide-react";
import { api } from "./api";
import { LANGUAGE_CHANGED } from "./languageModel";
import { pickInProgressEvent, seedFromEvent } from "./calendarMatch";
import { WHISPER_ENGINE_ID } from "./types";
import type { SettingsFocus } from "./settingsModel";
import type {
  AppInfo,
  CalendarEvent,
  CalendarStatus,
  LlmSettings,
  Folder,
  ImportStaged,
  Meeting,
  ModelProgress,
  Note,
  CaptureTarget,
  NoteSummary,
  PipelineProgress,
  RecordingStatus,
  ScreenStatus,
  SearchHit,
  Template,
  Transcript,
} from "./types";
import { readNotesCache, writeNotesCache } from "./notesCache";
import { useTheme } from "./theme";
import { privacySummary, runStateOf, type LiveNoteState } from "./homeModel";
import { useNoteDeletion } from "./noteDeletion";
import Sidebar, { type Selection } from "./components/Sidebar";
import NoteList from "./components/NoteList";
import Editor from "./components/Editor";
import RecordingBar from "./components/RecordingBar";
import SettingsModal from "./components/SettingsModal";
import FirstRunNotice from "./components/FirstRunNotice";
import AppNotices from "./components/AppNotices";
import { ConnectorCallStack } from "./components/ConnectorCallCard";
import {
  failureFrom,
  failuresReducer,
  isBackgroundFailure,
  shouldAddFailure,
  type PipelineFailure,
} from "./pipelineFailures";
import RestartRequired from "./components/RestartRequired";
import Home from "./components/Home";
import GlobalAsk from "./components/GlobalAsk";
import { openAsk, useAskChat } from "./components/AskPanel";
import { useInlineAskTurns } from "./components/AskConnectors";
import { AskChatStore } from "./askStore";
import UndoToast from "./components/UndoToast";
import { useUpdater } from "./updater";

/** Window width (px) under which the sidebars collapse into a menu button. */
const NARROW_BREAKPOINT = 880;

const IDLE_STATUS: RecordingStatus = {
  active: false,
  state: null,
  elapsed_ms: 0,
  meeting_id: null,
  note_id: null,
  warnings: [],
};

export default function App() {
  // Theme: defaults to "system" and follows the OS (see src/theme.ts).
  const { resolved } = useTheme();
  const [info, setInfo] = useState<AppInfo | null>(null);
  // macOS launch preflight found system-audio capture TCC-denied (stale grant).
  const [tapDenied, setTapDenied] = useState(false);
  const [folders, setFolders] = useState<Folder[]>([]);
  const [selection, setSelection] = useState<Selection>({ view: "all" });
  // paint the last-known list instantly; reconciled by the first fetch
  const [notes, setNotes] = useState<NoteSummary[]>(readNotesCache);
  const [openNote, setOpenNote] = useState<Note | null>(null);
  const [openMeeting, setOpenMeeting] = useState<Meeting | null>(null);
  // ALL meetings attached to the open note, newest first. Re-recording into a
  // note adds a meeting; earlier ones stay reachable through this list.
  const [noteMeetings, setNoteMeetings] = useState<Meeting[]>([]);
  const [transcript, setTranscript] = useState<Transcript | null>(null);
  // The LLM-polished variant (same segment ids/speakers/timestamps as the raw
  // transcript, cleaner text). Null until the cleanup pass has run.
  const [cleanedTranscript, setCleanedTranscript] = useState<Transcript | null>(null);
  const [pipeStage, setPipeStage] = useState<string | null>(null);
  const [pipeDetail, setPipeDetail] = useState<string | null>(null);
  const [pipelineError, setPipelineError] = useState<string | null>(null);
  // Transcriptions that failed while their note wasn't open, held in the
  // notice stack until a retry starts, the run succeeds or is cancelled, or
  // the user dismisses it (pipelineFailures.ts). The open note's own
  // failures stay inline.
  const [pipelineFailures, dispatchFailures] = useReducer(failuresReducer, [] as PipelineFailure[]);
  // Per-meeting event count: an async note lookup only adds its failure if
  // nothing newer happened to that meeting meanwhile.
  const failureSeqRef = useRef(new Map<string, number>());
  // Staged (untranscribed) media import for the open note's meeting — while
  // set, the editor shows the import queue instead of the note content.
  const [importStaged, setImportStaged] = useState<ImportStaged | null>(null);
  const [modelProgress, setModelProgress] = useState<ModelProgress | null>(null);
  // Transcription-engine (whisper-cli) readiness — distinct from model
  // weights. `null` until the first settings fetch resolves.
  const [engine, setEngine] = useState<{ installed: boolean; managed: boolean } | null>(null);
  const [installingEngine, setInstallingEngine] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchHits, setSearchHits] = useState<SearchHit[]>([]);
  const [recStatus, setRecStatus] = useState<RecordingStatus>(IDLE_STATUS);
  const [screenStatus, setScreenStatus] = useState<ScreenStatus>({
    active: false,
    note_id: null,
    elapsed_ms: 0,
  });
  // Human label of the current screen capture ("Full screen" / "Window" /
  // "Region"), shown in the recording bar's screen pill.
  const [screenSource, setScreenSource] = useState<string | null>(null);
  const [autoTranscribe, setAutoTranscribe] = useState(true);
  const [templates, setTemplates] = useState<Template[]>([]);
  const [upcoming, setUpcoming] = useState<CalendarEvent[]>([]);
  // Connected providers whose stored token stopped working (expired/revoked)
  // — the sidebar shows a persistent Reconnect button for each.
  const [calendarNeedsReconnect, setCalendarNeedsReconnect] = useState<("google" | "msgraph")[]>(
    [],
  );
  // Which calendars are connected (Up next's "connect a calendar" prompt);
  // null until the first fetch.
  const [calendarStatus, setCalendarStatus] = useState<CalendarStatus | null>(null);
  // Providers whose sign-in window is open (connect or reconnect). Nothing
  // is disabled by it: an abandoned sign-in can take minutes to time out.
  const [calendarBusy, setCalendarBusy] = useState<ReadonlySet<string>>(() => new Set());
  const refreshCalendarStatus = useCallback(() => {
    api.getCalendarSettings().then(setCalendarStatus).catch(console.error);
  }, []);
  // Saved AI provider + transcription target, for the sidebar privacy pill.
  const [llmSettings, setLlmSettings] = useState<LlmSettings | null>(null);
  const [asrPrivacy, setAsrPrivacy] = useState<{ tier: string; use_groq: boolean } | null>(null);
  const refreshLlmSettings = useCallback(() => {
    api.getLlmSettings().then(setLlmSettings).catch(console.error);
  }, []);
  // Meetings with a transcription running or queued (any note), from
  // pipeline events, for the list's chips.
  const [liveRuns, setLiveRuns] = useState<ReadonlyMap<string, "running" | "queued">>(
    () => new Map(),
  );
  const liveRunsRef = useRef(new Map<string, "running" | "queued">());
  const refreshUpcoming = useCallback(() => {
    api
      .upcomingMeetings()
      .then((u) => {
        setUpcoming(u.events);
        setCalendarNeedsReconnect(u.needs_reconnect);
      })
      .catch(console.error);
  }, []);
  const [showSettings, setShowSettings] = useState(false);
  // When Settings is opened from the transcribe error, deep-link to the engine
  // row; null for a normal open.
  const [settingsFocus, setSettingsFocus] = useState<SettingsFocus | null>(null);
  const [showFirstRun, setShowFirstRun] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Run the interactive OAuth flow: a first connect from Up next, or a
  // provider whose token expired. Then refresh "Up next" and the connection
  // status so the prompt / Reconnect row clears on success.
  const connectCalendar = useCallback(
    (provider: "google" | "msgraph") => {
      setCalendarBusy((s) => new Set(s).add(provider));
      void api
        .connectCalendar(provider)
        .then(() => {
          refreshUpcoming();
          refreshCalendarStatus();
        })
        .catch((e) => setError(String(e)))
        .finally(() =>
          setCalendarBusy((s) => {
            const next = new Set(s);
            next.delete(provider);
            return next;
          }),
        );
    },
    [refreshUpcoming, refreshCalendarStatus],
  );
  // Notepad mode: below this width both sidebars fold into a menu button and
  // only the note itself stays visible, so the app works docked in a corner.
  const [narrow, setNarrow] = useState(
    () => typeof window !== "undefined" && window.innerWidth < NARROW_BREAKPOINT,
  );
  const [drawerOpen, setDrawerOpen] = useState(false);

  // Auto-update (Windows-only). Recording is sacred: while anything records,
  // the banner is unmounted and Settings disables install/restart.
  const recordingActive = recStatus.active || screenStatus.active;
  const updater = useUpdater(info?.os ?? null, recordingActive, info?.appimage ?? false);

  const openMeetingIdRef = useRef<string | null>(null);
  useEffect(() => {
    openMeetingIdRef.current = openMeeting?.id ?? null;
  }, [openMeeting]);
  // For the pipeline-done handler: which note is open, and whether it was an
  // import (its meeting must be refetched once the transcript lands).
  const openNoteIdRef = useRef<string | null>(null);
  useEffect(() => {
    openNoteIdRef.current = openNote?.id ?? null;
  }, [openNote]);
  const importStagedRef = useRef<ImportStaged | null>(null);
  useEffect(() => {
    importStagedRef.current = importStaged;
  }, [importStaged]);
  // The listed notes, so a failure for a note that isn't open can name it.
  const notesRef = useRef<NoteSummary[]>(notes);
  useEffect(() => {
    notesRef.current = notes;
  }, [notes]);

  const refreshFolders = useCallback(async () => {
    setFolders(await api.listFolders());
  }, []);

  // Re-read whisper-cli readiness (managed install or on PATH). Called after an
  // in-app install and whenever Settings closes, so a manual `brew install`
  // outside the app is reflected too. ONE fetch-and-set for every AsrSettings
  // field the app mirrors — a new field added here updates every caller.
  const refreshAsrState = useCallback(() => {
    api
      .getAsrSettings()
      .then((s) => {
        setAutoTranscribe(s.auto_transcribe);
        setEngine({ installed: s.engine_installed, managed: s.engine_managed });
        setAsrPrivacy({ tier: s.tier, use_groq: s.use_groq });
      })
      .catch(console.error);
  }, []);

  const firstNotesLogged = useRef(false);
  // A slow fetch for a previous selection must not overwrite a newer one.
  const notesSeq = useRef(0);
  const refreshNotes = useCallback(async () => {
    const seq = ++notesSeq.current;
    const fresh = await (selection.view === "all"
      ? api.listRecentNotes(200)
      : api.listNotesInFolder(selection.view === "unfiled" ? null : selection.id));
    if (notesSeq.current !== seq) return;
    setNotes(fresh);
    if (selection.view === "all") writeNotesCache(fresh);
    if (!firstNotesLogged.current) {
      firstNotesLogged.current = true;
      console.info(`[startup] fresh notes list at ${Math.round(performance.now())} ms`);
    }
  }, [selection]);

  // For event listeners registered once: always the current selection's fetch.
  const refreshNotesRef = useRef(refreshNotes);
  useEffect(() => {
    refreshNotesRef.current = refreshNotes;
  }, [refreshNotes]);

  // Notes first: this effect stays ahead of the others so the notes query
  // is the first invoke the backend sees on launch.
  useEffect(() => {
    refreshNotes().catch((e) => setError(String(e)));
  }, [refreshNotes]);

  useEffect(() => {
    api
      .appInfo()
      .then(setInfo)
      .catch((e) => setError(String(e)));
    refreshFolders().catch((e) => setError(String(e)));
    refreshAsrState();
    refreshLlmSettings();
    refreshCalendarStatus();
    api.listTemplates().then(setTemplates).catch(console.error);
    api
      .getAppSetting("consent.recording_notice_accepted")
      .then((v) => setShowFirstRun(v !== "true"))
      .catch(console.error);
  }, [refreshFolders, refreshAsrState, refreshLlmSettings, refreshCalendarStatus]);

  // macOS consent probe: a short throwaway system-audio tap at launch, so a
  // TCC denial (incl. the stale-grant case where the Settings toggle already
  // shows the app allowed but the grant belongs to an older signed build)
  // surfaces before a meeting instead of five seconds into one. Gated on
  // the recording consent having been accepted — the probe can trigger the
  // macOS permission prompt, which must not precede the consent notice.
  useEffect(() => {
    if (info?.os !== "macos") return;
    api
      .getAppSetting("consent.recording_notice_accepted")
      .then((v) => {
        if (v !== "true") return;
        api
          .preflightSystemAudio()
          .then((p) => setTapDenied(p.verdict === "silent_while_playing"))
          .catch(console.error);
      })
      .catch(console.error);
  }, [info]);

  // upcoming calendar meetings: on start + every 5 minutes
  useEffect(() => {
    refreshUpcoming();
    const t = window.setInterval(refreshUpcoming, 5 * 60_000);
    return () => window.clearInterval(t);
  }, [refreshUpcoming]);

  // poll recording + screen status once a second (indicators, elapsed time)
  useEffect(() => {
    const t = window.setInterval(() => {
      api.recordingStatus().then(setRecStatus).catch(console.error);
      api.screenStatus().then(setScreenStatus).catch(console.error);
    }, 1000);
    return () => window.clearInterval(t);
  }, []);

  // Collapse the sidebars into a menu button when the window gets narrow
  // (someone using the app as a small notepad on a corner of the screen).
  useEffect(() => {
    // Plain resize listener (not matchMedia): some webviews don't dispatch
    // media-query change events on window resize.
    const apply = () => {
      const isNarrow = window.innerWidth < NARROW_BREAKPOINT;
      setNarrow(isNarrow);
      if (!isNarrow) setDrawerOpen(false);
    };
    apply();
    window.addEventListener("resize", apply);
    return () => window.removeEventListener("resize", apply);
  }, []);

  // Ctrl+K (Cmd+K on macOS) opens Settings from anywhere; Ctrl+J (Cmd+J)
  // opens Ask (the open note's, or Ask over every meeting on Home).
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setShowSettings(true);
      }
      if ((e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "j") {
        // Not under Settings or another modal dialog: Ask would take focus
        // behind it.
        if (document.querySelector('[aria-modal="true"]')) return;
        e.preventDefault();
        openAsk();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // pipeline + model download progress events
  useEffect(() => {
    // Every event updates the held failures (pipelineFailures.ts). A failure
    // for a note that isn't open goes to the notice stack (it used to be
    // dropped), named from the note list.
    const trackFailures = (p: PipelineProgress) => {
      const seqs = failureSeqRef.current;
      const seq = (seqs.get(p.meeting_id) ?? 0) + 1;
      seqs.set(p.meeting_id, seq);
      const open = openMeetingIdRef.current;
      dispatchFailures({ type: "event", event: p, openMeetingId: open });
      if (!isBackgroundFailure(p, open)) return;
      const add = (owner: NoteSummary | undefined) => {
        const now = seqs.get(p.meeting_id) ?? 0;
        if (!shouldAddFailure(p.meeting_id, seq, now, openMeetingIdRef.current)) return;
        dispatchFailures({ type: "add", failure: failureFrom(p, owner) });
      };
      const known = notesRef.current.find((n) => n.meeting_id === p.meeting_id);
      if (known) {
        add(known);
      } else {
        // Not in the current folder view: look it up in the recent list.
        api
          .listRecentNotes(200)
          .then((all) => add(all.find((n) => n.meeting_id === p.meeting_id)))
          .catch(() => add(undefined));
      }
    };
    // Track which meetings are queued or mid-transcription (list status
    // chips). Only a change of state re-renders, not every progress tick.
    const markRun = (meetingId: string, run: "running" | "queued" | null) => {
      const runs = liveRunsRef.current;
      if ((runs.get(meetingId) ?? null) === run) return;
      if (run) runs.set(meetingId, run);
      else runs.delete(meetingId);
      setLiveRuns(new Map(runs));
    };
    const unPipeline = listen<PipelineProgress>("pipeline:progress", (e) => {
      const p = e.payload;
      trackFailures(p);
      markRun(p.meeting_id, runStateOf(p));
      // A finished run changes the stored chip state (job, transcript):
      // re-read the list so it never shows a stale "Transcribing".
      if (p.done || p.stage === "cancelled") void refreshNotesRef.current().catch(console.error);
      if (p.meeting_id !== openMeetingIdRef.current) return;
      // Cancelled is terminal but neither success nor failure: clear the
      // progress UI and drop a staged import queue back to idle (the backend
      // reset its `started` flag).
      if (p.stage === "cancelled") {
        setPipeStage(null);
        setPipeDetail(null);
        setPipelineError(null);
        if (importStagedRef.current?.meeting_id === p.meeting_id) {
          api
            .importState(p.meeting_id)
            .then((fresh) => {
              if (openMeetingIdRef.current === p.meeting_id) setImportStaged(fresh);
            })
            .catch(console.error);
        }
        return;
      }
      if (p.done) {
        setPipeStage(null);
        setPipeDetail(null);
        setPipelineError(p.error);
        if (!p.error) {
          void (async () => {
            const [raw, cleaned] = await Promise.all([
              api.getTranscript(p.meeting_id),
              api.getCleanedTranscript(p.meeting_id).catch(() => null),
            ]);
            // The user may have switched notes while these fetched.
            if (openMeetingIdRef.current !== p.meeting_id) return;
            setTranscript(raw);
            setCleanedTranscript(cleaned);
            // An imported note just became a normal note: drop the queue and
            // refetch the meeting (recording set at transcribe time) and the
            // note (imported videos were attached to it backend-side).
            if (importStagedRef.current?.meeting_id === p.meeting_id) {
              setImportStaged(null);
              const noteId = openNoteIdRef.current;
              if (noteId) {
                const [meeting, note] = await Promise.all([
                  api.getMeetingForNote(noteId),
                  api.getNote(noteId),
                ]);
                if (openMeetingIdRef.current === p.meeting_id) {
                  if (meeting) setOpenMeeting(meeting);
                  setOpenNote(note);
                }
              }
            }
          })().catch(console.error);
        }
      } else {
        setPipeStage(p.stage);
        setPipeDetail(p.detail);
        setPipelineError(null);
        // By the polish stage the new raw transcript is already saved — fetch
        // it now so the user reads it while the AI cleanup runs. The cleaned
        // one too: the stage is also sent for a pass that was paused after its
        // cleanup (a new transcript has none, the backend drops the old one).
        if (p.stage === "polishing") {
          Promise.all([
            api.getTranscript(p.meeting_id),
            api.getCleanedTranscript(p.meeting_id).catch(() => null),
          ])
            .then(([raw, cleaned]) => {
              if (openMeetingIdRef.current === p.meeting_id) {
                setTranscript(raw);
                setCleanedTranscript(cleaned);
              }
            })
            .catch(console.error);
        }
      }
    });
    const unModel = listen<ModelProgress>("model:progress", (e) => setModelProgress(e.payload));
    // The video job turned an imported video of this note into its audio:
    // refresh the open note's attachments only (never its text, which the
    // user may be typing in).
    const unAttachments = listen<{ note_id: string }>("note:attachments", (e) => {
      const id = e.payload.note_id;
      if (openNoteIdRef.current !== id) return;
      api
        .getNote(id)
        .then((fresh) =>
          setOpenNote((cur) =>
            cur && cur.id === fresh.id ? { ...cur, attachments: fresh.attachments } : cur,
          ),
        )
        .catch(console.error);
    });
    return () => {
      void unPipeline.then((f) => f());
      void unModel.then((f) => f());
      void unAttachments.then((f) => f());
    };
  }, []);

  // Search-as-you-type, two passes: instant FTS at 200ms, then a hybrid
  // (FTS + semantic) pass at 450ms that upgrades the same result list. The
  // semantic pass never *replaces* good FTS results with nothing: it errors
  // silently and only newer-query responses win (guarded by searchSeq).
  const searchSeq = useRef(0);
  useEffect(() => {
    const q = searchQuery.trim();
    const seq = ++searchSeq.current;
    if (!q) {
      setSearchHits([]);
      return;
    }
    let semanticDone = false;
    const fts = window.setTimeout(() => {
      api
        .search(q)
        .then((hits) => {
          if (searchSeq.current === seq && !semanticDone) setSearchHits(hits);
        })
        .catch(console.error);
    }, 200);
    const semantic = window.setTimeout(() => {
      api
        .searchSemantic(q)
        .then((hits) => {
          if (searchSeq.current === seq) {
            semanticDone = true;
            setSearchHits(hits);
          }
        })
        .catch(() => {
          /* semantic pass is best-effort; FTS results stand */
        });
    }, 450);
    return () => {
      window.clearTimeout(fts);
      window.clearTimeout(semantic);
    };
  }, [searchQuery]);

  // Monotonic token: rapid note switches fire overlapping fetch chains, and
  // only the newest one may write state (otherwise note B can end up showing
  // note A's meeting/transcript).
  const openSeq = useRef(0);

  const closeEditor = useCallback(() => {
    openSeq.current++; // invalidate any in-flight openNoteById
    setOpenNote(null);
    setOpenMeeting(null);
    setNoteMeetings([]);
    setTranscript(null);
    setCleanedTranscript(null);
    setImportStaged(null);
    setPipelineError(null);
  }, []);

  // Ask over every meeting (Home). Lives here so its thread survives
  // opening one of its sources and coming back; never saved.
  // Every Ask chat (each note's and Home's), kept until the app closes, so
  // opening a source in another note never loses a conversation.
  const [askStore] = useState(() => new AskChatStore());
  const globalAsk = useAskChat(null, { store: askStore });
  // Ask turns showing their connector cards in the answer sheet.
  const inlineAskTurns = useInlineAskTurns();

  // An Ask source in another note: open that note at the cited lines (the
  // editor applies the zoom once the note and that recording are loaded).
  const [pendingZoom, setPendingZoom] = useState<{
    noteId: string;
    meetingId: string;
    segmentIds: string[];
    nonce: number;
  } | null>(null);
  const zoomNonce = useRef(0);
  const clearPendingZoom = useCallback(() => setPendingZoom(null), []);

  // Undo toast = deferred delete (spec §3.2.5, noteDeletion.ts): the note
  // disappears now and stays hidden until the delete and the list refresh
  // land; the delete command runs only when the toast expires or closes.
  // Undo restores it; closing the app while it waits deletes nothing.
  const deletion = useNoteDeletion({
    remove: api.deleteNote,
    refresh: refreshNotes,
    onDeleted: (id) => {
      dispatchFailures({ type: "noteDeleted", noteId: id });
      if (openNoteIdRef.current === id) closeEditor();
    },
    onError: setError,
  });
  const { isHidden: isDeleted } = deletion;

  const openNoteById = useCallback(
    async (id: string) => {
      // A deleted note (waiting on Undo, or gone) never comes back into the
      // editor, even from a stale caller.
      if (isDeleted(id)) return;
      const seq = ++openSeq.current;
      const fresh = () => openSeq.current === seq && !isDeleted(id);
      const note = await api.getNote(id);
      if (!fresh()) return;
      setOpenNote(note);
      const meetings = await api.getMeetingsForNote(id).catch(() => [] as Meeting[]);
      if (!fresh()) return;
      setNoteMeetings(meetings);
      const meeting = meetings[0] ?? null; // newest is the primary
      setOpenMeeting(meeting);
      // Now, not after the re-render: an event for this meeting that lands
      // while the reads below run must reach the inline state (the listener
      // compares against this ref), since the guard then skips the reads.
      openMeetingIdRef.current = meeting?.id ?? null;
      setPipeStage(null);
      setPipelineError(null);
      setPipeDetail(null);
      if (meeting) {
        // a live pipeline:progress for this meeting while these reads run is
        // newer than what they return: keep its stage and failure
        const events = failureSeqRef.current.get(meeting.id) ?? 0;
        const [raw, cleaned, stage, staged, failure] = await Promise.all([
          api.getTranscript(meeting.id),
          api.getCleanedTranscript(meeting.id).catch(() => null),
          api.pipelineStage(meeting.id),
          api.importState(meeting.id).catch(() => null),
          // a run that gave up while this note wasn't open (or before a
          // restart): its terminal event is gone, the cause isn't
          api.pipelineFailure(meeting.id).catch(() => null),
        ]);
        if (!fresh()) return;
        setTranscript(raw);
        setCleanedTranscript(cleaned);
        setImportStaged(staged);
        if ((failureSeqRef.current.get(meeting.id) ?? 0) === events) {
          setPipeStage(stage);
          setPipelineError(failure);
        }
      } else {
        setTranscript(null);
        setCleanedTranscript(null);
        setPipeStage(null);
        setImportStaged(null);
      }
    },
    [isDeleted],
  );

  const openSourceAt = async (meetingId: string, segmentIds: string[], sourceNoteId?: string) => {
    // The source names its note (any recording of it); older replies
    // didn't, so fall back to the notes' latest meetings.
    let noteId = sourceNoteId || notesRef.current.find((n) => n.meeting_id === meetingId)?.id;
    if (!noteId) {
      const recent = await api.listRecentNotes(500).catch(() => [] as NoteSummary[]);
      noteId = recent.find((n) => n.meeting_id === meetingId)?.id;
    }
    if (!noteId) {
      setError("Couldn't open that source. Its meeting may have been deleted.");
      return;
    }
    setDrawerOpen(false);
    setPendingZoom({ noteId, meetingId, segmentIds, nonce: ++zoomNonce.current });
    await openNoteById(noteId);
  };

  const newNote = async () => {
    const folderId = selection.view === "folder" ? selection.id : null;
    const note = await api.createNote("Untitled", folderId);
    openSeq.current++; // invalidate any in-flight openNoteById
    await refreshNotes();
    setOpenNote(note);
    setOpenMeeting(null);
    setNoteMeetings([]);
    setTranscript(null);
    setCleanedTranscript(null);
    setPipeStage(null);
    setPipeDetail(null);
    setPipelineError(null);
    setImportStaged(null);
  };

  const deleteNote = (id: string) => {
    // The list hides its trash on the recording note; the backend refuses
    // too (the purge would delete the files the capture is writing).
    if (recStatus.active && recStatus.note_id === id) {
      setError("Stop the recording before deleting this note.");
      return;
    }
    const title =
      notes.find((n) => n.id === id)?.title ??
      (openNote?.id === id ? openNote.title : null) ??
      "Untitled";
    const wasOpen = openNote?.id === id;
    if (wasOpen) closeEditor();
    deletion.request({ id, title, wasOpen });
  };

  // Undo restores every waiting note; it reopens the one that was open only
  // if the user hasn't opened another note since.
  const undoDelete = () => {
    const items = deletion.undo();
    const reopen = items.find((i) => i.wasOpen);
    if (reopen && !openNoteIdRef.current) void openNoteById(reopen.id);
  };

  const moveOpenNote = async (folderId: string | null) => {
    if (!openNote) return;
    await api.moveNote(openNote.id, folderId);
    setOpenNote({ ...openNote, folder_id: folderId });
    await refreshNotes();
  };

  // Drag-drop filing: a note dragged from the list onto a Sidebar folder / All notes.
  const moveNoteToFolder = async (noteId: string, folderId: string | null) => {
    await api.moveNote(noteId, folderId);
    if (openNote?.id === noteId) setOpenNote({ ...openNote, folder_id: folderId });
    await refreshNotes();
  };

  const onNoteChanged = (note: Note) => {
    // A save that lands after the note was deleted (the editor's debounced
    // save outlives it) must not put it back on screen.
    if (isDeleted(note.id)) return;
    setOpenNote(note);
    void refreshNotes();
  };

  // "Import media as a note": multi-select picker → ONE staged note that
  // opens on the import queue (transcription starts when the user confirms).
  const importMedia = async () => {
    try {
      const staged = await api.importStage();
      if (!staged) return; // user cancelled the picker
      await refreshNotes();
      await openNoteById(staged.note_id);
    } catch (e) {
      setError(String(e));
    }
  };

  // Transcribe the staged queue in the user's order. On failure (e.g. a file
  // ffmpeg can't decode) the queue drops back to idle with the error surfaced.
  const importTranscribe = async (order: string[]) => {
    const staged = importStagedRef.current;
    if (!staged) return;
    setPipelineError(null);
    try {
      const updated = await api.importTranscribe(staged.meeting_id, order);
      if (openMeetingIdRef.current === staged.meeting_id) setImportStaged(updated);
      if (openNoteIdRef.current === staged.note_id) {
        setOpenMeeting(await api.getMeetingForNote(staged.note_id));
      }
    } catch (e) {
      setError(String(e));
      const fresh = await api.importState(staged.meeting_id).catch(() => null);
      if (openMeetingIdRef.current === staged.meeting_id) setImportStaged(fresh);
    }
  };

  // Stop the staged import's running transcription. The backend unwinds at
  // the next batch boundary and emits a terminal "cancelled" event; finished
  // batches stay checkpointed, so a later Transcribe resumes them.
  const cancelImportTranscribe = async () => {
    const staged = importStagedRef.current;
    if (!staged) return;
    try {
      await api.cancelTranscription(staged.meeting_id);
    } catch (e) {
      setError(String(e));
    }
  };

  const startRecording = async () => {
    try {
      // A plain Record press during a calendar meeting still names the note
      // after it and prefills attendees — the Up next button is optional.
      const live = pickInProgressEvent(upcoming, Date.now());
      const seed = live ? seedFromEvent(live, openNote == null) : null;
      const status = await api.startRecording(openNote?.id ?? null, seed);
      setRecStatus(status);
      if (!openNote && status.note_id) {
        await refreshNotes();
        await openNoteById(status.note_id);
      } else if (openNote) {
        const meetings = await api.getMeetingsForNote(openNote.id);
        setNoteMeetings(meetings);
        setOpenMeeting(meetings[0] ?? null);
        // the open meeting is now the new recording: nothing has run on it,
        // so the previous meeting's stage or failure doesn't carry over
        setPipeStage(null);
        setPipeDetail(null);
        setPipelineError(null);
      }
    } catch (e) {
      setError(String(e));
    }
  };

  const stopRecording = async () => {
    try {
      const meeting = await api.stopRecording();
      setRecStatus(IDLE_STATUS);
      if (openNote?.id === meeting.note_id) {
        setOpenMeeting(meeting);
        // a just-recorded meeting has no failed run
        setPipelineError(null);
        api.getMeetingsForNote(meeting.note_id).then(setNoteMeetings).catch(console.error);
      }
      await refreshNotes();
      if (autoTranscribe) {
        await api.transcribeMeeting(meeting.id);
        if (openNote?.id === meeting.note_id) {
          setPipeStage("starting");
          setPipeDetail(null);
          setPipelineError(null);
        }
      }
    } catch (e) {
      setError(String(e));
    }
  };

  // One-click engine install from the transcribe error / Settings. Progress
  // arrives on the shared `model:progress` stream (id "whisper-bin").
  const installEngine = useCallback(async () => {
    setInstallingEngine(true);
    setPipelineError(null);
    try {
      await api.downloadModel(WHISPER_ENGINE_ID);
      refreshAsrState();
    } catch (e) {
      // Tag the failure so the notice selector keeps the actionable engine
      // notice even for non-download errors (e.g. a failed extraction).
      setPipelineError(`engine install failed: ${String(e)}`);
    } finally {
      setInstallingEngine(false);
      // Only clear the engine's own progress — `model:progress` is a shared
      // stream, and a concurrent pipeline download must keep its bar.
      setModelProgress((p) => (p && p.id === WHISPER_ENGINE_ID ? null : p));
    }
  }, [refreshAsrState]);

  const transcribeNow = async () => {
    if (!openMeeting) return;
    setPipelineError(null);
    setPipeStage("starting");
    setPipeDetail(null);
    await api.transcribeMeeting(openMeeting.id);
  };

  // The re-run dialog's yes. A run already under way starts over: its stage
  // stays on screen until the backend reports the new one.
  const transcribeIn = async (language: string) => {
    if (!openMeeting) return;
    const { id } = openMeeting;
    setPipelineError(null);
    setPipeStage((s) => s ?? "starting");
    try {
      await api.transcribeMeeting(id, language);
      window.dispatchEvent(new Event(LANGUAGE_CHANGED));
    } catch (e) {
      setError(String(e));
      if (openMeetingIdRef.current === id) setPipeStage(await api.pipelineStage(id));
    }
  };

  // Edits and renames apply to both variants backend-side; refresh the
  // cleaned copy so whichever view is showing reflects the change.
  const refreshCleaned = async (meetingId: string) => {
    const cleaned = await api.getCleanedTranscript(meetingId).catch(() => null);
    if (openMeetingIdRef.current === meetingId) setCleanedTranscript(cleaned);
  };

  // Attendee edits (editor Save / "Someone else…") return the updated meeting.
  const meetingChanged = (m: Meeting) => {
    if (openMeetingIdRef.current === m.id) setOpenMeeting(m);
    setNoteMeetings((list) => list.map((x) => (x.id === m.id ? m : x)));
    // a date edit reorders the list (sorted by meeting date)
    void refreshNotes();
    // ...and can rename the meeting folder, which moves the files the note
    // lists in place there (imported videos): take the note's new paths.
    if (openNoteIdRef.current === m.note_id) {
      api
        .getNote(m.note_id)
        .then((fresh) =>
          setOpenNote((cur) =>
            cur && cur.id === fresh.id ? { ...cur, attachments: fresh.attachments } : cur,
          ),
        )
        .catch(() => {});
    }
  };

  // Picker in the transcript view: show an earlier (or the latest) meeting of
  // this note. Uses the same monotonic token as openNoteById so a stale fetch
  // can never overwrite a newer selection.
  const selectMeeting = useCallback(async (m: Meeting) => {
    const seq = ++openSeq.current;
    const fresh = () => openSeq.current === seq;
    setOpenMeeting(m);
    openMeetingIdRef.current = m.id; // as in openNoteById: before the reads
    setPipeStage(null);
    setPipelineError(null);
    setPipeDetail(null);
    // as in openNoteById: a live event during the reads wins over them
    const events = failureSeqRef.current.get(m.id) ?? 0;
    const [raw, cleaned, stage, failure] = await Promise.all([
      api.getTranscript(m.id),
      api.getCleanedTranscript(m.id).catch(() => null),
      api.pipelineStage(m.id),
      api.pipelineFailure(m.id).catch(() => null),
    ]);
    if (!fresh()) return;
    setTranscript(raw);
    setCleanedTranscript(cleaned);
    if ((failureSeqRef.current.get(m.id) ?? 0) === events) {
      setPipeStage(stage);
      setPipelineError(failure);
    }
  }, []);

  // Undo of a re-diarize hands back the restored raw transcript; the cleaned
  // variant was restored backend-side too, so refetch it.
  const transcriptRestored = (t: Transcript) => {
    if (openMeetingIdRef.current !== t.meeting_id) return;
    setTranscript(t);
    void refreshCleaned(t.meeting_id);
  };

  const relabel = async (speakerKey: string, label: string) => {
    if (!openMeeting) return;
    const meetingId = openMeeting.id;
    const updated = await api.relabelSpeaker(meetingId, speakerKey, label);
    if (openMeetingIdRef.current === meetingId) setTranscript(updated);
    await refreshCleaned(meetingId);
  };

  const editSegment = async (segmentId: string, text: string) => {
    if (!openMeeting) return;
    const meetingId = openMeeting.id;
    try {
      const updated = await api.editTranscriptSegment(meetingId, segmentId, text);
      if (openMeetingIdRef.current === meetingId) setTranscript(updated);
      await refreshCleaned(meetingId);
    } catch (e) {
      setError(String(e));
    }
  };

  const startScreen = async (target: CaptureTarget) => {
    if (!openNote) return;
    try {
      setScreenStatus(await api.startScreenRecording(openNote.id, target));
      setScreenSource(
        target.kind === "full_screen"
          ? "Full screen"
          : target.kind === "window"
            ? "Window"
            : "Region",
      );
    } catch (e) {
      setError(String(e));
    }
  };

  const stopScreen = async () => {
    try {
      const updated = await api.stopScreenRecording();
      setScreenStatus({ active: false, note_id: null, elapsed_ms: 0 });
      setScreenSource(null);
      if (openNote?.id === updated.id) setOpenNote(updated);
    } catch (e) {
      setError(String(e));
    }
  };

  const startFromEvent = async (ev: CalendarEvent) => {
    try {
      const status = await api.startMeetingFromEvent(ev.title, ev.attendees);
      setRecStatus(status);
      await refreshNotes();
      if (status.note_id) await openNoteById(status.note_id);
    } catch (e) {
      setError(String(e));
    }
  };

  const recordingNoteTitle =
    recStatus.note_id != null
      ? (notes.find((n) => n.id === recStatus.note_id)?.title ??
        (openNote?.id === recStatus.note_id ? openNote.title : null))
      : null;

  // A deleted note (waiting on Undo, or gone) is out of every list, search
  // result and notice at once, and never flashes back while it commits.
  const deletedIds = deletion.hiddenIds;
  const listedNotes = deletedIds.size ? notes.filter((n) => !deletedIds.has(n.id)) : notes;
  const listedHits = deletedIds.size
    ? searchHits.filter((h) => !deletedIds.has(h.note_id))
    : searchHits;
  const shownFailures = deletedIds.size
    ? pipelineFailures.filter((f) => !f.noteId || !deletedIds.has(f.noteId))
    : pipelineFailures;

  // Status chips: recording, transcribing (any meeting) and failed runs.
  const openMeetingId = openMeeting?.id ?? null;
  const liveNotes = useMemo<LiveNoteState>(() => {
    const running = new Set<string>();
    const queued = new Set<string>();
    for (const [id, run] of liveRuns) (run === "queued" ? queued : running).add(id);
    // The open meeting's stage also comes from pipelineStage() on open; the
    // scheduler's "waiting" means queued, not transcribing.
    if (openMeetingId && pipeStage) {
      (pipeStage === "waiting" ? queued : running).add(openMeetingId);
    }
    const failed = new Set(pipelineFailures.map((f) => f.meetingId));
    if (openMeetingId && pipelineError) failed.add(openMeetingId);
    return {
      recordingNoteId: recStatus.active ? recStatus.note_id : null,
      runningMeetingIds: running,
      queuedMeetingIds: queued,
      failedMeetingIds: failed,
    };
  }, [
    liveRuns,
    openMeetingId,
    pipeStage,
    pipelineFailures,
    pipelineError,
    recStatus.active,
    recStatus.note_id,
  ]);

  const privacy = useMemo(() => privacySummary(asrPrivacy, llmSettings), [asrPrivacy, llmSettings]);

  // Shared by the docked layout and the narrow-mode drawer.
  const sidebarEl = (
    <Sidebar
      folders={folders}
      upcoming={upcoming}
      calendarNeedsReconnect={calendarNeedsReconnect}
      onReconnectCalendar={connectCalendar}
      calendar={calendarStatus}
      calendarBusy={calendarBusy}
      privacy={privacy}
      selection={selection}
      onSelect={setSelection}
      onCreateFolder={(name, parentId) =>
        void api.createFolder(name, parentId).then(refreshFolders)
      }
      onRenameFolder={(id, name) => void api.renameFolder(id, name).then(refreshFolders)}
      onDeleteFolder={(id) =>
        void api.deleteFolder(id).then(async () => {
          if (selection.view === "folder" && selection.id === id) {
            setSelection({ view: "all" });
          }
          await refreshFolders();
          await refreshNotes();
        })
      }
      onStartFromEvent={(ev) => void startFromEvent(ev)}
      onImportMedia={() => {
        setDrawerOpen(false);
        void importMedia();
      }}
      onOpenSettings={() => {
        setDrawerOpen(false);
        setShowSettings(true);
      }}
      onAsk={() => {
        setDrawerOpen(false);
        openAsk({ scope: "all" });
      }}
      askShortcut={info?.os === "macos" ? "⌘J" : "Ctrl+J"}
      theme={resolved}
      onMoveNote={(id, fid) => void moveNoteToFolder(id, fid)}
    />
  );
  const noteListEl = (
    <NoteList
      notes={listedNotes}
      searchQuery={searchQuery}
      searchHits={listedHits}
      live={liveNotes}
      selectedNoteId={openNote?.id ?? null}
      onSearchChange={setSearchQuery}
      onOpenNote={(id) => {
        setDrawerOpen(false);
        void openNoteById(id);
      }}
      onNewNote={() => {
        setDrawerOpen(false);
        void newNote();
      }}
      onDeleteNote={deleteNote}
    />
  );

  return (
    <div className="flex h-screen flex-col bg-shell font-sans text-text">
      <RecordingBar
        status={recStatus}
        noteTitle={recordingNoteTitle}
        screenActive={screenStatus.active}
        screenSource={screenSource}
        onOpenPrivacySettings={
          info?.os === "macos"
            ? () => void api.openPrivacySettings().catch(console.error)
            : undefined
        }
        onPause={() => void api.pauseRecording().then(setRecStatus).catch(console.error)}
        onResume={() => void api.resumeRecording().then(setRecStatus).catch(console.error)}
        onStop={() => void stopRecording()}
        onOpenNote={() => recStatus.note_id && void openNoteById(recStatus.note_id)}
      />
      {narrow && (
        <div className="print:hidden flex items-center gap-2 border-b border-line bg-shell px-2 py-1.5">
          <button
            onClick={() => setDrawerOpen(true)}
            title="Show folders & notes"
            aria-label="Show folders & notes"
            className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-line bg-surface px-2.5 py-1.5 text-[12.5px] font-semibold text-text-2 hover:bg-surface-3 hover:text-text"
          >
            <PanelLeft size={15} strokeWidth={1.75} />
            Menu
          </button>
          <span className="min-w-0 truncate text-[13px] font-semibold text-text-2">
            {openNote?.title ?? "Fly on the Wall"}
          </span>
        </div>
      )}
      <div className="flex min-h-0 flex-1">
        {!narrow && sidebarEl}
        {!narrow && noteListEl}
        {openNote ? (
          <Editor
            note={openNote}
            askStore={askStore}
            meeting={openMeeting}
            meetings={noteMeetings}
            onSelectMeeting={(m) => void selectMeeting(m)}
            transcript={transcript}
            cleanedTranscript={cleanedTranscript}
            pipeStage={pipeStage}
            pipeDetail={pipeDetail}
            pipelineError={pipelineError}
            modelProgress={modelProgress}
            engine={engine}
            engineInstalling={installingEngine}
            recStatus={recStatus}
            screenStatus={screenStatus}
            importStaged={importStaged}
            folders={folders}
            templates={templates}
            dataDir={info?.data_dir ?? null}
            onNoteChanged={onNoteChanged}
            onMeetingChanged={meetingChanged}
            onTranscriptRestored={transcriptRestored}
            onMoveNote={(folderId) => void moveOpenNote(folderId)}
            onStartRecording={() => void startRecording()}
            onStartScreen={(target) => void startScreen(target)}
            onStopScreen={() => void stopScreen()}
            onTranscribe={() => void transcribeNow()}
            onTranscribeIn={(language) => void transcribeIn(language)}
            onError={setError}
            onImportTranscribe={(order) => void importTranscribe(order)}
            onImportCancel={() => void cancelImportTranscribe()}
            onInstallEngine={() => void installEngine()}
            onOpenSettings={(focus) => {
              setSettingsFocus(focus);
              setShowSettings(true);
            }}
            onRelabel={(k, l) => void relabel(k, l)}
            onEditSegment={(id, text) => void editSegment(id, text)}
            onOpenSourceElsewhere={(meetingId, ids, noteId) =>
              void openSourceAt(meetingId, ids, noteId)
            }
            pendingZoom={pendingZoom}
            onPendingZoomDone={clearPendingZoom}
          />
        ) : (
          <div className="relative flex min-w-0 flex-1 flex-col">
            <Home
              recording={recStatus.active}
              upcoming={upcoming}
              calendar={calendarStatus}
              needsReconnect={calendarNeedsReconnect}
              calendarBusy={calendarBusy}
              hasNotes={
                selection.view === "all" && !searchQuery.trim() ? listedNotes.length > 0 : null
              }
              onRecord={() => void startRecording()}
              onStartFromEvent={(ev) => void startFromEvent(ev)}
              onConnectCalendar={connectCalendar}
              onOpenSettings={() => setShowSettings(true)}
              onImport={() => void importMedia()}
              onNewNote={() => void newNote()}
            />
            <GlobalAsk
              chat={globalAsk}
              onOpenSource={({ meetingId, noteId, segmentIds }) =>
                void openSourceAt(meetingId, segmentIds, noteId)
              }
            />
          </div>
        )}
      </div>
      {narrow && drawerOpen && (
        <div className="print:hidden fixed inset-0 z-40">
          <div
            className="absolute inset-0"
            style={{ background: "var(--overlay)" }}
            onClick={() => setDrawerOpen(false)}
            aria-hidden="true"
          />
          <div
            className="absolute left-0 top-0 flex h-full max-w-[92vw] overflow-x-auto border-r border-line bg-shell"
            style={{ boxShadow: "var(--shadow-lg)" }}
            role="dialog"
            aria-label="Folders and notes"
          >
            {sidebarEl}
            {noteListEl}
          </div>
        </div>
      )}
      {/* One corner for every app-wide notice (system audio > errors >
          update), replacing three separately anchored cards that overlapped. */}
      <AppNotices
        os={info?.os ?? null}
        recordingActive={recordingActive}
        systemAudioBlocked={tapDenied}
        onOpenPrivacySettings={() => void api.openPrivacySettings().catch(console.error)}
        onDismissSystemAudio={() => setTapDenied(false)}
        appError={error}
        onDismissAppError={() => setError(null)}
        pipelineFailures={shownFailures}
        engine={engine}
        onOpenNote={(noteId) => void openNoteById(noteId)}
        onOpenFailedNote={(f) => {
          if (!f.noteId) return;
          setDrawerOpen(false);
          void openNoteById(f.noteId);
        }}
        onRetryFailure={(f) => {
          // The retry starting clears it; a failed start surfaces as an error.
          dispatchFailures({ type: "retry", meetingId: f.meetingId });
          api.transcribeMeeting(f.meetingId).catch((e) => setError(String(e)));
        }}
        onDismissPipelineFailure={(meetingId) => dispatchFailures({ type: "dismiss", meetingId })}
        onOpenEngineSettings={() => {
          setSettingsFocus("engine");
          setShowSettings(true);
        }}
        onOpenLlmKeySettings={() => {
          setSettingsFocus("llm-key");
          setShowSettings(true);
        }}
        updater={updater}
      />
      {/* Every proposed connector call waits here for Run / Don't run,
          wherever you are (including over Settings). */}
      <ConnectorCallStack hideTurnIds={inlineAskTurns} />
      {deletion.pending.length > 0 && (
        <UndoToast
          titles={deletion.pending.map((i) => i.title)}
          onUndo={undoDelete}
          onDismiss={deletion.flush}
        />
      )}
      {/* after "Delete all my data": blocks the app until it restarts */}
      <RestartRequired />
      {showFirstRun && (
        <FirstRunNotice
          onAccept={() => {
            setShowFirstRun(false);
            void api.setAppSetting("consent.recording_notice_accepted", "true");
          }}
        />
      )}
      {showSettings && (
        <SettingsModal
          modelProgress={modelProgress}
          updater={updater}
          recordingActive={recordingActive}
          appVersion={info?.version ?? null}
          initialFocus={settingsFocus}
          onClose={() => {
            setShowSettings(false);
            setSettingsFocus(null);
            refreshAsrState();
            api.listTemplates().then(setTemplates).catch(console.error);
            refreshUpcoming();
            refreshCalendarStatus();
            refreshLlmSettings();
          }}
        />
      )}
    </div>
  );
}
