import { describe, expect, it } from "vitest";
import {
  audioInTrouble,
  chipHeading,
  classifyWarning,
  healthChips,
  remindNoticeOn,
  REMIND_NOTICE_KEY,
} from "./recordingBar";

// The exact sentences the backend sends today (fly-audio cpal_backend.rs,
// win_volume, tap_messages.rs). The chip labels key off these.
const MUTED =
  "System output is muted — the other participants' audio may record as silence. Unmute your speakers.";
const VOLUME_ZERO =
  "System volume is at 0% — the other participants' audio may record as silence. Raise your system volume.";
const LOOPBACK =
  "System audio capture couldn't start (device busy) — only your microphone is being recorded, so the other participants won't be in this recording.";
const MACOS =
  "System audio is playing but its capture is recording only silence — macOS is blocking system-audio capture for this build, so the other participants may be missing from this recording. Open System Settings → Privacy & Security → Screen & System Audio Recording and allow Fly on the Wall.";
// lost_audio_warning (cpal_backend.rs), pinned there by
// lost_audio_warning_matches_the_recording_bar_classifier
const MIC_LOST =
  "Your microphone has gaps: 1.2 s was lost because the computer was too busy (most recently at 12:34). The rest is still recording — closing heavy apps can help.";
const SYSTEM_LOST =
  "The other participants' audio has gaps: 0.4 s was lost because the computer was too busy (most recently at 3:05). The rest is still recording — closing heavy apps can help.";

// device_lost_warning / write_failed_warning (cpal_backend.rs)
const DEVICE_MIC =
  "Your microphone changed or disconnected — your side may be missing from the rest of this recording. Stop and record again to use the current microphone.";
const DEVICE_SYS =
  "The sound output changed or disconnected — the other participants may be missing from the rest of this recording. Stop and record again to follow the current output.";
const DISK_MIC =
  "Part of your microphone audio couldn't be saved — the disk may be full or unavailable. Free up space; the recording keeps trying.";
const DISK_SYS =
  "Part of the other participants' audio couldn't be saved — the disk may be full or unavailable. Free up space; the recording keeps trying.";

describe("classifyWarning", () => {
  it("labels a device change on the side it happened", () => {
    expect(classifyWarning(DEVICE_MIC)).toMatchObject({ side: "you", label: "Device changed" });
    expect(classifyWarning(DEVICE_SYS)).toMatchObject({ side: "others", label: "Device changed" });
  });

  it("labels audio the disk wouldn't take on the side it happened", () => {
    expect(classifyWarning(DISK_MIC)).toMatchObject({ side: "you", label: "Not saving" });
    expect(classifyWarning(DISK_SYS)).toMatchObject({ side: "others", label: "Not saving" });
  });

  it("puts lost microphone audio on the you chip", () => {
    expect(classifyWarning(MIC_LOST)).toMatchObject({ side: "you", label: "Audio lost" });
  });

  it("puts lost system audio on the others chip", () => {
    expect(classifyWarning(SYSTEM_LOST)).toMatchObject({ side: "others", label: "Audio lost" });
  });

  it("labels a muted output on the others chip", () => {
    expect(classifyWarning(MUTED)).toMatchObject({
      side: "others",
      label: "Output muted",
      privacyPane: false,
    });
  });

  it("labels a 0% system volume on the others chip", () => {
    expect(classifyWarning(VOLUME_ZERO)).toMatchObject({ side: "others", label: "Volume at 0%" });
  });

  it("labels a loopback that never started on the others chip, not the mic", () => {
    // "only your microphone" must not be read as a microphone problem
    expect(classifyWarning(LOOPBACK)).toMatchObject({ side: "others", label: "Not recorded" });
  });

  it("labels the macOS silence warning and offers the privacy pane", () => {
    expect(classifyWarning(MACOS)).toMatchObject({
      side: "others",
      label: "Blocked by macOS",
      privacyPane: true,
    });
  });

  it("puts an unknown microphone warning on the you chip", () => {
    expect(classifyWarning("The microphone stopped sending audio.")).toMatchObject({
      side: "you",
      label: "Check your mic",
    });
  });

  it("puts an unknown, non-mic warning on the others chip as 'Check audio'", () => {
    expect(classifyWarning("Something about the loopback looks odd.")).toMatchObject({
      side: "others",
      label: "Check audio",
    });
  });

  it("keeps the full sentence for the popover", () => {
    expect(classifyWarning(MUTED).text).toBe(MUTED);
  });
});

describe("healthChips", () => {
  it("keeps today's chips when nothing is measured (unknown)", () => {
    for (const activity of [undefined, {}, { you: null, others: null }]) {
      const chips = healthChips([], false, activity);
      expect(chips.map((c) => [c.side, c.tone, c.label])).toEqual([
        ["you", "unmonitored", "You"],
        ["others", "ok", "Others"],
      ]);
    }
  });

  it("one rule for both sides: heard recently is ok, known silent is quiet", () => {
    const heard = healthChips([], false, { you: true, others: true });
    expect(heard.map((c) => c.tone)).toEqual(["ok", "ok"]);
    const silent = healthChips([], false, { you: false, others: false });
    expect(silent.map((c) => [c.tone, c.label])).toEqual([
      ["quiet", "You"],
      ["quiet", "Others"],
    ]);
    const mixed = healthChips([], false, { you: true, others: false });
    expect(mixed.map((c) => c.tone)).toEqual(["ok", "quiet"]);
  });

  it("a warning wins over activity on its own side only", () => {
    const [you, others] = healthChips([MUTED], false, { you: false, others: true });
    expect(you.tone).toBe("quiet");
    expect(others.tone).toBe("warn");
    expect(others.warnings.map((w) => w.text)).toEqual([MUTED]);
  });

  it("paused beats activity", () => {
    const chips = healthChips([], true, { you: true, others: false });
    expect(chips.map((c) => c.tone)).toEqual(["paused", "paused"]);
  });

  it("flags only the side a warning belongs to", () => {
    const [you, others] = healthChips([MUTED], false);
    expect(you.tone).toBe("unmonitored");
    expect(others.tone).toBe("warn");
    expect(others.label).toBe("Others · Output muted");
    expect(others.warnings.map((w) => w.text)).toEqual([MUTED]);
  });

  it("names the first warning and counts the rest", () => {
    const [, others] = healthChips([LOOPBACK, VOLUME_ZERO], false);
    expect(others.label).toBe("Others · Not recorded +1");
    expect(others.warnings).toHaveLength(2);
  });

  it("goes neutral while paused, but keeps warnings reachable", () => {
    const [you, others] = healthChips([MUTED], true);
    expect(you.tone).toBe("paused");
    expect(others.tone).toBe("warn");
  });
});

describe("remind setting", () => {
  it("uses a webview-settable ui. key", () => {
    expect(REMIND_NOTICE_KEY.startsWith("ui.")).toBe(true);
  });

  it("defaults on when unset and turns off only on an explicit false", () => {
    expect(remindNoticeOn(null)).toBe(true);
    expect(remindNoticeOn(undefined)).toBe(true);
    expect(remindNoticeOn("true")).toBe(true);
    expect(remindNoticeOn("false")).toBe(false);
  });
});

describe("chipHeading", () => {
  it("says audio was lost when that's the only problem on a side", () => {
    const [you, others] = healthChips([MIC_LOST, SYSTEM_LOST], false);
    expect(chipHeading(you)).toBe("Part of your microphone audio was lost");
    expect(chipHeading(others)).toBe("Part of the other participants’ audio was lost");
  });

  it("keeps the stronger heading when a side may be missing entirely", () => {
    const others = healthChips([SYSTEM_LOST, MUTED], false)[1];
    expect(chipHeading(others)).toBe("The other participants may be missing from this recording");
  });
});

describe("audioInTrouble", () => {
  it("is about audio going missing, not about a quiet output", () => {
    expect(audioInTrouble([])).toBe(false);
    expect(audioInTrouble([MUTED, VOLUME_ZERO])).toBe(false);
    expect(audioInTrouble([MUTED, LOOPBACK])).toBe(true);
    expect(audioInTrouble(["Your microphone has gaps: 1.2 s was lost because…"])).toBe(true);
  });
});
