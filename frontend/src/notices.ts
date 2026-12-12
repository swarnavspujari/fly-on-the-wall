/** Pure copy + visibility rules for the app-wide notice stack (App.tsx →
 *  AppNotices). Every notice reads cause → numbered fix → collapsible
 *  details, so each builder returns those parts and the components only lay
 *  them out. Kept free of React so vitest covers the per-OS copy directly. */

import { briefError } from "./pipelineNotice";
import { gpuOffReason } from "./settingsModel";
import type { GpuOff } from "./types";
import type { UpdatePhase } from "./updater";

/** Stack order (spec §3.7): system audio > pipeline error > update, with
 *  a failure that answers the user's own click above them all (its alert
 *  must not hide behind "+N more" under a standing system-audio notice). */
export const NOTICE_PRIORITY = {
  appError: 4,
  systemAudio: 3,
  audioLost: 2.5,
  pipeline: 2,
  consentSkips: 1.5,
  recoveredKeptLocal: 1.2,
  /** The pre-upgrade library backup was skipped or failed (once). */
  noBackup: 1.1,
  update: 1,
  /** Transcription fell back to the CPU (once per reason). */
  gpuOff: 1.05,
  /** One-time "recordings compressed": good news, never urgent. */
  compressed: 0.5,
} as const;

/** Payload of the backend's `recording:audio_lost` event (recording.rs),
 *  sent when a recording that just stopped had gaps. */
export interface AudioLost {
  meeting_id: string;
  note_id: string;
  mic_lost_ms: number;
  system_lost_ms: number;
}

function seconds(ms: number): string {
  return `${Math.max(0.1, Math.round(ms / 100) / 10).toFixed(1)} s`;
}

/** A recording that just stopped lost some audio (the capture couldn't keep
 *  up). The gaps are silence in the file, so nothing after them shifted —
 *  but what was said in them is gone from the recording and transcript. */
export function audioLostCopy(lost: AudioLost): NoticeCopy {
  const parts: string[] = [];
  if (lost.mic_lost_ms > 0) parts.push(`${seconds(lost.mic_lost_ms)} of your microphone`);
  if (lost.system_lost_ms > 0)
    parts.push(`${seconds(lost.system_lost_ms)} of the other participants’ audio`);
  const what = parts.length > 0 ? parts.join(" and ") : "Some audio";
  return {
    title: "Part of the last recording is missing",
    cause: `${what} ${parts.length > 1 ? "were" : "was"} lost because the computer was too busy. Those moments are silent in the recording and missing from its transcript.`,
    steps: ["Before your next meeting, close apps that keep the computer busy."],
    details: null,
  };
}

/** Transcription is on the CPU although a graphics card was wanted. */
export function gpuOffCopy(off: GpuOff): NoticeCopy {
  const again = "Then choose Test again in Settings › Transcripts › More options.";
  const steps = {
    download: [],
    damaged: ["Allow ggml-vulkan.dll in your security software.", again],
    listing: ["Restart the computer, and update the graphics card's driver.", again],
    failed: ["Update the graphics card's driver.", again],
  }[off.cause];
  return {
    title: "Transcripts aren't using the graphics card",
    cause: `${gpuOffReason(off)} Transcripts still work, but take longer.`,
    steps,
    details: null,
  };
}

export interface NoticeCopy {
  title: string;
  /** One line: what happened and what it means for you. */
  cause: string;
  /** Numbered fix, in order. */
  steps: string[];
  detailsLabel?: string;
  /** Collapsed by default: commands, raw error text. */
  details: string | null;
}

/** The macOS bundle id `tccutil` resets (tauri.conf.json identifier). */
export const MACOS_BUNDLE_ID = "com.flyonthewall.app";

/** System audio is silent, so recordings would only hear your microphone.
 *  macOS: the launch preflight found TCC denying the tap (often a stale
 *  grant from an earlier, differently signed install). Windows/Linux: the
 *  output device is muted or on a hands-free profile. */
export function systemAudioCopy(os: string | null): NoticeCopy {
  if (os === "macos") {
    return {
      title: "Can’t hear the other participants",
      cause:
        "macOS is blocking system audio for Fly on the Wall, so recordings would only capture your microphone.",
      steps: [
        "Open System Settings › Privacy & Security › Screen & System Audio Recording.",
        "Turn on Fly on the Wall. If it’s already on, remove it with − and add it back.",
        "Quit and reopen Fly on the Wall.",
      ],
      detailsLabel: "Still blocked?",
      details:
        "An earlier install can hold the permission. Reset it in Terminal, then reopen the app:\n" +
        `tccutil reset ScreenCapture ${MACOS_BUNDLE_ID}`,
    };
  }
  const system = os === "windows" ? "Windows" : "Your computer";
  return {
    title: "Can’t hear the other participants",
    cause: `${system} isn’t sending any sound to the recording, so it would only capture your microphone.`,
    steps: [
      "Unmute your speakers or headset and raise the volume above 0%.",
      "On a Bluetooth headset, pick its stereo output, not hands-free.",
      "Start recording again.",
    ],
    detailsLabel: "Details",
    details:
      "Fly on the Wall records the sound your computer plays, so a muted or silent output can record as silence.",
  };
}

/** A command that failed after something the user did (start recording,
 *  import, calendar connect…). The raw text varies, so it goes in the
 *  cause line, briefed; the full text stays under Details when it was cut. */
export function appErrorCopy(error: string): NoticeCopy {
  const brief = briefError(error, 160);
  return {
    title: "Something went wrong",
    cause: brief,
    steps: [],
    detailsLabel: "Details",
    details: brief === error.trim() ? null : error,
  };
}

/** What the model stopped short of (see `consentSkipsCopy`). */
export interface CutOffCounts {
  items: number;
  cleanup: number;
  /** Different meetings in all: some are on both lists. */
  meetings: number;
}

const NO_CUT_OFF: CutOffCounts = { items: 0, cleanup: 0, meetings: 0 };

/** Background transcript cleanup and action items were refused for
 *  `count` meetings because the cloud provider had no recorded consent
 *  (llm_commands.rs record_consent_skip). `vendor` is who needs the OK, or
 *  null when the saved provider no longer does (allowed meanwhile, or now
 *  local): then the fix is only to run them.
 *
 *  `cutOff` counts meetings the model was reached for and stopped short of:
 *  `items` it took too long over, looped on or listed only part of
 *  (record_incomplete), `cleanup` whose transcript cleanup took too long
 *  (record_cleanup_incomplete), and `meetings`, how many different ones
 *  (some are on both). Their transcript may well be cleaned and have some
 *  items, so they are not "kept the raw transcript": on their own they get
 *  their own wording, and next to a consent skip they are one more sentence.
 *  `needsKey` says the button opens Settings instead of running them. */
export function consentSkipsCopy(
  count: number,
  vendor: string | null,
  keyVendor: string | null = null,
  cutOff: CutOffCounts = NO_CUT_OFF,
): { title: string; cause: string; action: string; needsKey: boolean } {
  const meetingsOf = (n: number) => (n === 1 ? "1 meeting" : `${n} meetings`);
  if (count === 0 && cutOff.meetings > 0) {
    const { items, cleanup } = cutOff;
    const cleaned = `cleaning up ${meetingsOf(cleanup)}`;
    const read = `reading ${meetingsOf(items)} for action items`;
    if (items === 0) {
      return {
        title: "A transcript cleanup didn't finish",
        cause: `The AI model didn't finish ${cleaned}, so ${cleanup === 1 ? "its transcript is" : "their transcripts are"} still the raw text. You can run ${cleanup === 1 ? "it" : "them"} again.`,
        action: "Run them now",
        needsKey: false,
      };
    }
    if (cleanup === 0) {
      return {
        title: "Some action items couldn't be read",
        cause: `The AI model didn't finish reading ${meetingsOf(items)}, so some action items may be missing. You can run them again.`,
        action: "Run them now",
        needsKey: false,
      };
    }
    return {
      title: "Some AI work didn't finish",
      cause: `The AI model didn't finish ${cleaned} or ${read}, so some transcripts are still raw and some action items may be missing. You can run them again.`,
      action: "Run them now",
      needsKey: false,
    };
  }
  const kept = `${meetingsOf(count)} kept the raw transcript and got no action items`;
  const more =
    cutOff.meetings > 0
      ? ` ${cutOff.meetings === 1 ? "1 more meeting was" : `${cutOff.meetings} more meetings were`} only partly processed.`
      : "";
  // A missing key comes first: allowing the provider alone can't run them.
  if (keyVendor) {
    return {
      title: "Transcript cleanup and action items were skipped",
      cause: `There's no API key for ${keyVendor} yet, so ${kept}. Add one in Settings › Ask and Enhance, then run them.${more}`,
      action: "Add a key",
      needsKey: true,
    };
  }
  return vendor
    ? {
        title: "Transcript cleanup and action items were skipped",
        cause: `${vendor} needs your OK before it gets meeting content, so ${kept}.${more}`,
        action: "Review and allow",
        needsKey: false,
      }
    : {
        title: "Transcript cleanup and action items were skipped",
        cause: `${kept}. You can run them now.${more}`,
        action: "Run them now",
        needsKey: false,
      };
}

/** Phases the update notice is shown in. "error" only when the download or
 *  install failed: a failed check (even after an earlier find) belongs to
 *  Settings, which shows it. */
export function updateNoticeVisible(u: {
  phase: UpdatePhase;
  dismissed: boolean;
  errorSource?: "check" | "install" | null;
}): boolean {
  if (u.dismissed) return false;
  if (u.phase === "error") return u.errorSource === "install";
  return (
    u.phase === "available" ||
    u.phase === "downloading" ||
    u.phase === "ready" ||
    u.phase === "installing"
  );
}

export function updateCopy(
  phase: UpdatePhase,
  version: string | null,
  error: string | null,
): { title: string; cause: string; details?: string | null } {
  const v = version ? `Version ${version}` : "The new version";
  switch (phase) {
    case "available":
      return {
        title: "Update available",
        cause: `${v} is available. Fly on the Wall restarts once to apply it.`,
      };
    case "downloading":
      return { title: "Downloading update", cause: `${v}. You can keep working.` };
    case "ready":
      return { title: "Update ready", cause: `${v} installs when you restart.` };
    case "installing":
      return { title: "Installing update", cause: "Fly on the Wall restarts itself in a moment." };
    case "error":
      return {
        title: "Update didn’t install",
        cause: `${v} couldn’t be downloaded or installed. Nothing changed.`,
        details: error,
      };
    default:
      return { title: "Update", cause: "" };
  }
}
