// @vitest-environment jsdom
// The note's language chip, the re-run dialog and the import queue's line,
// in the real Editor over the dev mock.
import "../devMock";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "../api";
import type { ImportStaged, Meeting, Note, Transcript } from "../types";
import Editor from "./Editor";
import ImportQueue from "./ImportQueue";
import { LANGUAGE_CHANGED } from "../languageModel";
import { ConfirmProvider } from "./confirm";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const noop = () => {};
const note: Note = {
  id: "nl",
  title: "Standup",
  folder_id: null,
  meeting_id: "ml",
  scratchpad: "",
  attachments: [],
  created_at: "2026-10-27T10:00:00Z",
  updated_at: "2026-10-27T10:00:00Z",
  blocks: [],
};
const meeting: Meeting = {
  id: "ml",
  title: "Standup",
  note_id: "nl",
  attendees: [],
  attendees_confirmed: false,
  started_at: "2026-10-27T10:00:00Z",
  ended_at: "2026-10-27T10:30:00Z",
  recording: {
    mic_path: "recordings/ml/mic.wav",
    system_path: null,
    mixed_path: null,
    duration_ms: 1_800_000,
  },
};
const transcript: Transcript = {
  meeting_id: "ml",
  language: "en",
  engine: "whisper.cpp",
  segments: [{ id: "s1", speaker_key: "mic", start_ms: 0, end_ms: 900, text: "Hi.", words: [] }],
  speakers: [{ key: "mic", label: "You" }],
};

let root: Root;
let host: HTMLElement;
const flush = async () => {
  for (let i = 0; i < 6; i++) await act(async () => {});
};

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(async () => {
  act(() => root.unmount());
  host.remove();
  await api.setMeetingLanguage("ml", null);
  vi.restoreAllMocks();
});

async function openNote(
  over: { transcript?: Transcript | null; stage?: string | null; error?: string | null } = {},
): Promise<{ onTranscribeIn: ReturnType<typeof vi.fn>; onError: ReturnType<typeof vi.fn> }> {
  const onTranscribeIn = vi.fn();
  const onError = vi.fn();
  act(() =>
    root.render(
      <ConfirmProvider>
        <Editor
          note={note}
          meeting={meeting}
          meetings={[meeting]}
          onSelectMeeting={noop}
          transcript={over.transcript ?? null}
          cleanedTranscript={null}
          pipeStage={over.stage ?? null}
          pipeDetail={null}
          pipelineError={over.error ?? null}
          modelProgress={null}
          engine={null}
          engineInstalling={false}
          recStatus={{
            active: false,
            state: null,
            elapsed_ms: 0,
            meeting_id: null,
            note_id: null,
            warnings: [],
          }}
          screenStatus={{ active: false, note_id: null, elapsed_ms: 0 }}
          importStaged={null}
          folders={[]}
          templates={[]}
          dataDir={null}
          onNoteChanged={noop}
          onMeetingChanged={noop}
          onTranscriptRestored={noop}
          onMoveNote={noop}
          onStartRecording={noop}
          onStartScreen={noop}
          onStopScreen={noop}
          onTranscribe={noop}
          onTranscribeIn={onTranscribeIn}
          onError={onError}
          onImportTranscribe={noop}
          onImportCancel={noop}
          onInstallEngine={noop}
          onOpenSettings={noop}
          onRelabel={noop}
          onEditSegment={noop}
        />
      </ConfirmProvider>,
    ),
  );
  await flush();
  return { onTranscribeIn, onError };
}

const chip = () => document.querySelector<HTMLElement>('[data-testid="language-chip"]')!;
const menu = () => chip().querySelector("select")!;
const dialog = () => document.querySelector<HTMLElement>('[data-testid="rerun-dialog"]');
const button = (text: string) =>
  [...dialog()!.querySelectorAll("button")].find((b) => b.textContent === text)!;

/** Change a select the way the browser does. */
async function choose(select: HTMLSelectElement, value: string) {
  await act(async () => {
    select.value = value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await flush();
}
const press = (el: HTMLElement, key: string) =>
  act(async () => {
    el.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
  });

describe("the language chip", () => {
  it("shows the default and saves at once before there is a transcript", async () => {
    const save = vi.spyOn(api, "setMeetingLanguage");
    await openNote();
    expect(chip().textContent).toContain("English");
    expect(menu().getAttribute("aria-label")).toBe("Spoken language");
    const labels = [...menu().options].map((o) => o.textContent);
    expect(labels.slice(0, 3)).toEqual([
      "English (default)",
      "Hindi + English",
      "Detect automatically",
    ]);
    expect(menu().querySelector("optgroup")!.label).toBe("Other languages");
    await choose(menu(), "hi-en");
    expect(save).toHaveBeenCalledWith("ml", "hi-en");
    expect(dialog()).toBeNull();
    expect(chip().textContent).toContain("Hindi + English");
  });

  it("puts the old value back when saving fails", async () => {
    vi.spyOn(api, "setMeetingLanguage").mockRejectedValueOnce("busy");
    const { onError } = await openNote();
    await choose(menu(), "de");
    expect(onError).toHaveBeenCalledWith("Couldn't save the language.");
    expect(chip().textContent).toContain("English");
  });

  it("asks before replacing a transcript, and Cancel changes nothing", async () => {
    const save = vi.spyOn(api, "setMeetingLanguage");
    await api.setMeetingLanguage("ml", "en");
    save.mockClear();
    const { onTranscribeIn } = await openNote({ transcript });
    await choose(menu(), "hi-en");
    expect(dialog()!.textContent).toContain("Re-run transcription?");
    expect(dialog()!.textContent).toContain("will be lost");
    const inDialog = dialog()!.querySelector("select")!;
    expect(inDialog.value).toBe("hi-en");
    expect(document.activeElement).toBe(inDialog);
    const helper = document.getElementById(inDialog.getAttribute("aria-describedby")!)!;
    expect(helper.getAttribute("role")).toBe("status");
    expect(helper.textContent).toContain("Hindi is written in Devanagari");
    await act(async () => button("Cancel").click());
    expect(dialog()).toBeNull();
    expect(chip().textContent).toContain("English");
    expect(save).not.toHaveBeenCalled();
    expect(onTranscribeIn).not.toHaveBeenCalled();
  });

  it("runs again in the language shown in the dialog", async () => {
    await api.setMeetingLanguage("ml", "en");
    const { onTranscribeIn } = await openNote({ transcript });
    await choose(menu(), "hi-en");
    await choose(dialog()!.querySelector("select")!, "de");
    await act(async () => button("Re-run transcription").click());
    expect(onTranscribeIn).toHaveBeenCalledWith("de");
    expect(dialog()).toBeNull();
  });

  it("waits for Enter or blur when arrow keys change it", async () => {
    await api.setMeetingLanguage("ml", "en");
    await openNote({ transcript });
    await press(menu(), "ArrowDown");
    await choose(menu(), "hi-en");
    await press(menu(), "ArrowDown");
    await choose(menu(), "auto");
    expect(dialog()).toBeNull();
    await press(menu(), "Enter");
    expect(dialog()!.querySelector("select")!.value).toBe("auto");
    await act(async () => button("Cancel").click());
    // Esc forgets what the arrows reached
    await press(menu(), "ArrowDown");
    await choose(menu(), "hi-en");
    await press(menu(), "Escape");
    await act(async () => {
      menu().dispatchEvent(new FocusEvent("focusout", { bubbles: true }));
    });
    expect(dialog()).toBeNull();
    expect(chip().textContent).toContain("English");
  });

  it("offers to start a run over", async () => {
    const { onTranscribeIn } = await openNote({ stage: "transcribing" });
    await choose(menu(), "hi-en");
    expect(dialog()!.textContent).toContain("Start the transcript again?");
    expect(dialog()!.textContent).not.toContain("will be lost");
    await act(async () => button("Start again").click());
    expect(onTranscribeIn).toHaveBeenCalledWith("hi-en");
  });

  it("shows the language of the run under way, so you can switch back", async () => {
    await api.setMeetingLanguage("ml", "en");
    const { onTranscribeIn } = await openNote({ transcript });
    vi.spyOn(api, "getMeetingLanguage").mockResolvedValue("hi-en");
    await act(async () => {
      window.dispatchEvent(new Event(LANGUAGE_CHANGED));
    });
    await flush();
    expect(chip().textContent).toContain("Hindi + English");
    await choose(menu(), "en");
    await act(async () => button("Re-run transcription").click());
    expect(onTranscribeIn).toHaveBeenCalledWith("en");
  });

  it("says which language a failed re-run was in, and tries that one next", async () => {
    await api.setMeetingLanguage("ml", "en");
    await openNote({ transcript });
    await choose(menu(), "hi-en");
    await act(async () => button("Re-run transcription").click());
    await openNote({ transcript, stage: "transcribing" });
    await openNote({ transcript, error: "model download failed: offline" });
    const view = [...host.querySelectorAll("button")].find((b) => b.textContent === "Transcript")!;
    await act(async () => view.click());
    // the chip is the old transcript's; the failure names the other one
    expect(chip().textContent).toContain("English");
    expect(host.textContent).toContain("Re-transcription in Hindi + English failed");
    const again = [...host.querySelectorAll("button")].find((b) => b.textContent === "Try again")!;
    await act(async () => again.click());
    expect(dialog()!.querySelector("select")!.value).toBe("hi-en");
    await act(async () => button("Cancel").click());
    // a later failure of something else doesn't name it
    await openNote({ transcript });
    await openNote({ transcript, error: "boom" });
    expect(host.textContent).toContain("Re-transcription failed");
  });

  it("doesn't claim a language for a transcript from before it was recorded", async () => {
    await openNote({ transcript });
    expect(chip().textContent).toMatch(/^ *Language/);
    expect(menu().value).toBe("");
  });

  it("is plain text once the audio is deleted", async () => {
    const privacy = await api.getMeetingPrivacy("ml");
    vi.spyOn(api, "getMeetingPrivacy").mockResolvedValue({
      ...privacy,
      audio_deleted_at: "2026-11-01T00:00:00Z",
    });
    await openNote({ transcript });
    expect(chip().querySelector("select")).toBeNull();
    expect(chip().title).toContain("The audio was deleted");
    expect(chip().textContent).toContain("Language not known");
    expect(chip().textContent).toContain("can't be changed");
  });
});

describe("the import queue's language", () => {
  const staged = (started: boolean): ImportStaged => ({
    note_id: "nl",
    meeting_id: "ml",
    boundaries_ms: [],
    started,
    files: [
      {
        id: "a",
        file_name: "a.mp4",
        size: 1,
        kind: "video",
        rel_path: "recordings/i/a.mp4",
        error: null,
        convert_error: null,
      },
    ],
  });
  const queue = async (started: boolean, onError = vi.fn()) => {
    act(() =>
      root.render(
        <ImportQueue
          staged={staged(started)}
          pipeStage={null}
          pipeDetail={null}
          pipelineError={null}
          onTranscribe={noop}
          onRetry={noop}
          onCancel={noop}
          onError={onError}
        />,
      ),
    );
    await flush();
    return host.querySelector("select")!;
  };

  it("saves for the whole import, and is fixed once it runs", async () => {
    const save = vi.spyOn(api, "setMeetingLanguage");
    const select = await queue(false);
    expect(select.disabled).toBe(false);
    expect(host.textContent).toContain("Only English is written.");
    await choose(select, "hi-en");
    expect(save).toHaveBeenCalledWith("ml", "hi-en");
    expect(host.textContent).toContain("Keeps both languages");
    expect((await queue(true)).disabled).toBe(true);
  });
});
