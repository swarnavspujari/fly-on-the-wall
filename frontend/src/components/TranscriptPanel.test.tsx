// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Meeting, Transcript } from "../types";
import TranscriptPanel from "./TranscriptPanel";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const meeting: Meeting = {
  id: "m1",
  title: "Weekly sync",
  note_id: "n1",
  attendees: [],
  attendees_confirmed: false,
  started_at: "2026-10-01T15:00:00Z",
  ended_at: "2026-10-01T15:30:00Z",
  recording: {
    mic_path: "recordings/m1/mic.wav",
    system_path: null,
    mixed_path: null,
    duration_ms: 1_800_000,
  },
};

const transcript: Transcript = {
  meeting_id: "m1",
  language: "en",
  engine: "whisper",
  segments: [
    { id: "s1", speaker_key: "mic", start_ms: 0, end_ms: 2000, text: "Hello.", words: [] },
  ],
  speakers: [{ key: "mic", label: "You" }],
};

let root: Root | null = null;
let host: HTMLElement | null = null;

afterEach(() => {
  act(() => root?.unmount());
  host?.remove();
  root = null;
  host = null;
});

function render(
  onTranscribe: () => void,
  onRerun: () => void,
  segments: Transcript["segments"] = transcript.segments,
  run: { stage: string; detail: string | null } = { stage: "", detail: null },
) {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
  act(() =>
    root!.render(
      <TranscriptPanel
        meeting={meeting}
        transcript={{ ...transcript, segments }}
        cleaned={null}
        stage={run.stage || null}
        stageDetail={run.detail}
        modelProgress={null}
        pipelineError={null}
        engine={{ installed: true, managed: true }}
        engineInstalling={false}
        highlightIds={[]}
        onTranscribe={onTranscribe}
        onRerun={onRerun}
        onInstallEngine={() => {}}
        onOpenSettings={() => {}}
        onRelabel={() => {}}
        onAssignNewAttendee={() => {}}
        onEditSegment={() => {}}
      />,
    ),
  );
}

describe("TranscriptPanel › stage line", () => {
  it("a waiting run says only what it is waiting for", () => {
    render(
      () => {},
      () => {},
      undefined,
      { stage: "waiting", detail: "Waiting for the recording to finish" },
    );
    expect(host!.textContent?.trim()).toBe("Waiting for the recording to finish");
  });

  it("without a reason it falls back to the general line", () => {
    render(
      () => {},
      () => {},
      undefined,
      { stage: "waiting", detail: null },
    );
    expect(host!.textContent).toContain("Waiting to transcribe (recording comes first)");
  });

  it("other stages keep label and detail", () => {
    render(
      () => {},
      () => {},
      undefined,
      { stage: "transcribing", detail: "GPU 42%" },
    );
    expect(host!.textContent).toContain("Transcribing— GPU 42%");
  });
});

describe("TranscriptPanel", () => {
  it("leaves the re-run question to the note, and starts nothing itself", async () => {
    const onTranscribe = vi.fn();
    const onRerun = vi.fn();
    render(onTranscribe, onRerun);
    const rerun = [...host!.querySelectorAll("button")].find(
      (b) => b.textContent === "Re-run transcription",
    )!;
    await act(async () => rerun.click());
    expect(onRerun).toHaveBeenCalledTimes(1);
    expect(onTranscribe).not.toHaveBeenCalled();
  });

  it("marks Hindi lines for screen readers", () => {
    render(
      () => {},
      () => {},
      [
        { ...transcript.segments[0], id: "a", text: "Good morning." },
        { ...transcript.segments[0], id: "b", text: "आज हम बजट देखेंगे" },
      ],
    );
    const lines = [...host!.querySelectorAll("[contenteditable]")];
    expect(lines.map((l) => l.getAttribute("lang"))).toEqual([null, "hi"]);
  });
});
