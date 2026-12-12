// @vitest-environment jsdom
import { act } from "react";
import type { ComponentProps, ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api, LLM_SETTINGS_CHANGED_EVENT } from "../api";
import type { LlmSettings, RecoveredMeeting } from "../types";
import type { Updater, UpdatePhase } from "../updater";
import type { PipelineFailure } from "../pipelineFailures";
import AppNotices from "./AppNotices";
import { ConfirmProvider } from "./confirm";
import { answerConsent, consentRequest, holdConsentRequests } from "./cloudConsentTesting";

// Backend events: keep each handler so a test can fire one.
const eventHandlers: Record<string, (e: { payload: unknown }) => void> = {};
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (event: string, handler: (e: { payload: unknown }) => void) => {
    eventHandlers[event] = handler;
    return () => delete eventHandlers[event];
  }),
}));

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let mounted: { root: Root; host: HTMLElement }[] = [];

function render(ui: ReactNode) {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  act(() => root.render(<ConfirmProvider>{ui}</ConfirmProvider>));
  mounted.push({ root, host });
  return {
    host,
    rerender: (next: ReactNode) =>
      act(() => root.render(<ConfirmProvider>{next}</ConfirmProvider>)),
  };
}

// The consent-skips notice reads these; by default nothing was skipped.
let skipped: string[];
let cutOff: { items: string[]; cleanup: string[] };
let recovered: RecoveredMeeting[];
let consents: Record<string, string>;
let llm: LlmSettings;
beforeEach(() => {
  skipped = [];
  cutOff = { items: [], cleanup: [] };
  recovered = [];
  consents = {};
  llm = {
    provider: "anthropic",
    providers: [
      {
        id: "ollama",
        default_model: "llama3.1",
        is_local: true,
        has_key: true,
        model: null,
        base_url: null,
      },
      {
        id: "anthropic",
        default_model: "claude-sonnet-5-5",
        is_local: false,
        has_key: true,
        model: null,
        base_url: null,
      },
    ],
  };
  vi.spyOn(api, "consentSkippedMeetings").mockImplementation(async () => [...skipped]);
  vi.spyOn(api, "aiCutOffMeetings").mockImplementation(async () => structuredClone(cutOff));
  vi.spyOn(api, "recoveredKeptLocal").mockImplementation(async () => [...recovered]);
  vi.spyOn(api, "dismissRecoveredKeptLocal").mockImplementation(async (id) => {
    recovered = id ? recovered.filter((m) => m.meeting_id !== id) : [];
    return [...recovered];
  });
  vi.spyOn(api, "retryConsentSkipped").mockImplementation(async () => {
    const n = skipped.length + new Set([...cutOff.items, ...cutOff.cleanup]).size;
    skipped = [];
    cutOff = { items: [], cleanup: [] };
    return n;
  });
  vi.spyOn(api, "getLlmSettings").mockImplementation(async () => structuredClone(llm));
  vi.spyOn(api, "getAppSetting").mockImplementation(async (k) => consents[k] ?? null);
  // as in the backend, consent can't be set from here: request_cloud_consent
  // records it
  vi.spyOn(api, "setAppSetting").mockImplementation(async (k, v) => {
    if (k.startsWith("consent.cloud_llm.")) throw "can't be changed from the app UI";
    consents[k] = v;
  });
  holdConsentRequests((p) => {
    consents[`consent.cloud_llm.${p}`] = "true";
  });
});

afterEach(() => {
  for (const { root, host } of mounted) {
    act(() => root.unmount());
    host.remove();
  }
  mounted = [];
  vi.restoreAllMocks();
});

const flush = async () => {
  for (let i = 0; i < 5; i++) await act(async () => {});
};

const click = (el: Element | null | undefined) => {
  if (!el) throw new Error("element not found");
  act(() => {
    (el as HTMLElement).click();
  });
};

const button = (host: HTMLElement, label: string) =>
  Array.from(host.querySelectorAll("button")).find((b) => b.textContent?.trim() === label);

function fakeUpdater(phase: UpdatePhase, over: Partial<Updater> = {}): Updater {
  return {
    phase,
    version: "2.4.0",
    progress: null,
    error: null,
    supported: true,
    dismissed: false,
    check: vi.fn(),
    downloadAndInstall: vi.fn(),
    restart: vi.fn(),
    dismiss: vi.fn(),
    ...over,
  };
}

const FAILURE: PipelineFailure = {
  meetingId: "m2",
  noteId: "n2",
  noteTitle: "Weekly 1:1 with Dana",
  error: "groq returned 413 Payload Too Large",
  hadTranscript: false,
};

type Props = ComponentProps<typeof AppNotices>;

function props(over: Partial<Props> = {}): Props {
  return {
    os: "macos",
    recordingActive: false,
    systemAudioBlocked: false,
    onOpenPrivacySettings: vi.fn(),
    onDismissSystemAudio: vi.fn(),
    appError: null,
    onDismissAppError: vi.fn(),
    pipelineFailures: [],
    engine: { installed: true, managed: true },
    onOpenFailedNote: vi.fn(),
    onOpenNote: vi.fn(),
    onRetryFailure: vi.fn(),
    onDismissPipelineFailure: vi.fn(),
    onOpenEngineSettings: vi.fn(),
    onOpenLlmKeySettings: vi.fn(),
    updater: fakeUpdater("idle"),
    ...over,
  };
}

/** Ids of the notices currently rendered, top first. */
const shownIds = (host: HTMLElement) =>
  Array.from(host.querySelectorAll("[data-notice-id]")).map((el) =>
    el.getAttribute("data-notice-id"),
  );

describe("AppNotices", () => {
  it("renders nothing with no notices", () => {
    const { host } = render(<AppNotices {...props()} />);
    expect(host.querySelector('[role="region"]')).toBeNull();
  });

  it("all four at once: the failed action on top, the rest behind +3 more, in priority order", () => {
    const { host } = render(
      <AppNotices
        {...props({
          systemAudioBlocked: true,
          appError: "Microphone is busy",
          pipelineFailures: [FAILURE],
          updater: fakeUpdater("available"),
        })}
      />,
    );
    expect(shownIds(host)).toEqual(["app-error"]);
    // its alert renders (not hidden behind "+N more")
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("Microphone is busy");
    const more = host.querySelector(".fly-notices-more");
    expect(more?.textContent).toBe("+3 more");
    click(more);
    expect(shownIds(host)).toEqual(["app-error", "system-audio", "pipeline:m2", "update"]);
    expect(host.querySelector(".fly-notices-more")?.textContent).toBe("Show fewer");
  });

  it.each([
    [{ appError: "x", updater: fakeUpdater("available") }, ["app-error"], "+1 more"],
    // a stale macOS grant must not hide a failed Record start
    [{ systemAudioBlocked: true, appError: "x" }, ["app-error"], "+1 more"],
    [{ appError: "x", pipelineFailures: [FAILURE] }, ["app-error"], "+1 more"],
    [{ pipelineFailures: [FAILURE], updater: fakeUpdater("ready") }, ["pipeline:m2"], "+1 more"],
    [{ systemAudioBlocked: true, updater: fakeUpdater("ready") }, ["system-audio"], "+1 more"],
    [{ systemAudioBlocked: true, pipelineFailures: [FAILURE] }, ["system-audio"], "+1 more"],
    [{ updater: fakeUpdater("available") }, ["update"], null],
  ] as const)("pair %#: the higher priority shows first", (over, top, more) => {
    const { host } = render(<AppNotices {...props(over as Partial<Props>)} />);
    expect(shownIds(host)).toEqual(top);
    expect(host.querySelector(".fly-notices-more")?.textContent ?? null).toBe(more);
  });

  it("several failures each get their own notice", () => {
    const second = { ...FAILURE, meetingId: "m4", noteId: "n4", noteTitle: "Q3 planning" };
    const { host } = render(<AppNotices {...props({ pipelineFailures: [FAILURE, second] })} />);
    click(host.querySelector(".fly-notices-more"));
    expect(shownIds(host)).toEqual(["pipeline:m2", "pipeline:m4"]);
  });

  it("while recording, system audio and the update wait; errors still show", () => {
    const { host } = render(
      <AppNotices
        {...props({
          recordingActive: true,
          systemAudioBlocked: true,
          appError: "Couldn't save",
          updater: fakeUpdater("available"),
        })}
      />,
    );
    expect(shownIds(host)).toEqual(["app-error"]);
    expect(host.querySelector(".fly-notices-more")).toBeNull();
  });

  it("macOS system audio: numbered fix, tccutil under Still blocked?, opens System Settings", () => {
    const p = props({ systemAudioBlocked: true });
    const { host } = render(<AppNotices {...p} />);
    const notice = host.querySelector('[data-notice-id="system-audio"] .fly-notice');
    expect(notice?.getAttribute("role")).toBe("alert");
    expect(host.querySelectorAll(".fly-notice-steps li")).toHaveLength(3);
    expect(host.querySelector(".fly-notice-details summary")?.textContent).toBe("Still blocked?");
    expect(host.querySelector(".fly-notice-details-body")?.textContent).toContain("tccutil");
    click(button(host, "Open System Settings"));
    expect(p.onOpenPrivacySettings).toHaveBeenCalledTimes(1);
    click(button(host, "Dismiss"));
    expect(p.onDismissSystemAudio).toHaveBeenCalledTimes(1);
  });

  it("Windows system audio copy has no System Settings button", () => {
    const { host } = render(<AppNotices {...props({ os: "windows", systemAudioBlocked: true })} />);
    expect(host.textContent).toContain("Windows isn’t sending any sound");
    expect(button(host, "Open System Settings")).toBeUndefined();
  });

  it("an app error is dismissible and keeps the full text under Details when briefed", () => {
    const long = `could not start capture: ${"device busy ".repeat(30)}`;
    const p = props({ appError: long });
    const { host } = render(<AppNotices {...p} />);
    expect(host.querySelector(".fly-notice-title")?.textContent).toBe("Something went wrong");
    expect(host.querySelector(".fly-notice-details-body")?.textContent).toBe(long);
    click(host.querySelector('[aria-label="Dismiss error"]'));
    expect(p.onDismissAppError).toHaveBeenCalledTimes(1);
  });

  it("a pipeline failure names the note and opens it", () => {
    const p = props({ pipelineFailures: [FAILURE] });
    const { host } = render(<AppNotices {...p} />);
    expect(host.textContent).toContain("“Weekly 1:1 with Dana” wasn’t transcribed.");
    // generic failure: no engine Settings shortcut
    expect(button(host, "Settings")).toBeUndefined();
    click(button(host, "Open note"));
    expect(p.onOpenFailedNote).toHaveBeenCalledWith(FAILURE);
    click(button(host, "Dismiss"));
    expect(p.onDismissPipelineFailure).toHaveBeenCalledWith("m2");
  });

  it("a first transcription failure offers Try again (it stays until the retry starts)", () => {
    const p = props({ pipelineFailures: [FAILURE] });
    const { host } = render(<AppNotices {...p} />);
    click(button(host, "Try again"));
    expect(p.onRetryFailure).toHaveBeenCalledWith(FAILURE);
    expect(button(host, "Open note")?.className).toContain("fly-btn--outline");
  });

  it("a failed re-run (transcript exists) has no Try again: it may have been a re-analysis", () => {
    const rerun = { ...FAILURE, hadTranscript: true };
    const { host } = render(<AppNotices {...props({ pipelineFailures: [rerun] })} />);
    expect(button(host, "Try again")).toBeUndefined();
    expect(button(host, "Open note")?.className).toContain("fly-btn--primary");
    expect(host.textContent).toContain("Its transcript is unchanged.");
    expect(host.textContent).not.toContain("wasn’t transcribed");
  });

  it("the stack is hidden in print (wrapper, since the primitive's display wins)", () => {
    const { host } = render(<AppNotices {...props({ appError: "x" })} />);
    expect(host.querySelector('[role="region"]')?.parentElement?.className).toBe("print:hidden");
  });

  it("an engine failure offers Settings; an unknown note has no Open note", () => {
    const failure = {
      ...FAILURE,
      noteId: null,
      noteTitle: null,
      error: "whisper-cli is not installed — install whisper.cpp",
    };
    const p = props({
      os: "macos",
      engine: { installed: false, managed: false },
      pipelineFailures: [failure],
    });
    const { host } = render(<AppNotices {...p} />);
    expect(host.querySelector(".fly-notice-title")?.textContent).toBe(
      "Transcription engine isn’t installed",
    );
    expect(host.textContent).toContain("brew install whisper-cpp");
    expect(button(host, "Open note")).toBeUndefined();
    click(button(host, "Settings"));
    expect(p.onOpenEngineSettings).toHaveBeenCalledTimes(1);
  });

  describe("update notice", () => {
    it("available: Update now / Later", () => {
      const updater = fakeUpdater("available");
      const { host } = render(<AppNotices {...props({ updater })} />);
      expect(host.querySelector(".fly-notice-title")?.textContent).toBe("Update available");
      click(button(host, "Update now"));
      expect(updater.downloadAndInstall).toHaveBeenCalledTimes(1);
      click(button(host, "Later"));
      expect(updater.dismiss).toHaveBeenCalledTimes(1);
    });

    it("downloading: a progress bar, no buttons", () => {
      const { host } = render(
        <AppNotices {...props({ updater: fakeUpdater("downloading", { progress: 0.42 }) })} />,
      );
      expect(host.querySelector('[role="progressbar"]')?.getAttribute("aria-valuenow")).toBe("42");
      expect(host.textContent).toContain("42%");
      // the bar announces progress; the changing text is hidden from AT
      const pctText = Array.from(host.querySelectorAll("span")).find(
        (s) => s.textContent === "42%",
      );
      expect(pctText?.getAttribute("aria-hidden")).toBe("true");
      expect(host.querySelectorAll(".fly-notice button")).toHaveLength(0);
    });

    it("ready: Restart now", () => {
      const updater = fakeUpdater("ready");
      const { host } = render(<AppNotices {...props({ updater })} />);
      click(button(host, "Restart now"));
      expect(updater.restart).toHaveBeenCalledTimes(1);
    });

    it("available says available, not ready", () => {
      const { host } = render(<AppNotices {...props({ updater: fakeUpdater("available") })} />);
      expect(host.textContent).toContain("Version 2.4.0 is available.");
    });

    it("a failed manual check (even after an earlier find) stays in Settings", () => {
      const updater = fakeUpdater("error", { error: "timeout", errorSource: "check" });
      const { host } = render(<AppNotices {...props({ updater })} />);
      expect(shownIds(host)).toEqual([]);
    });

    it("a failed download stays visible with Try again and the error under Details", () => {
      const updater = fakeUpdater("error", { error: "connection reset", errorSource: "install" });
      const { host } = render(<AppNotices {...props({ updater })} />);
      expect(host.querySelector(".fly-notice-title")?.textContent).toBe("Update didn’t install");
      expect(host.querySelector(".fly-notice-details-body")?.textContent).toBe("connection reset");
      click(button(host, "Try again"));
      expect(updater.downloadAndInstall).toHaveBeenCalledTimes(1);
    });

    it("hidden after Later", () => {
      const { host } = render(
        <AppNotices {...props({ updater: fakeUpdater("ready", { dismissed: true }) })} />,
      );
      expect(shownIds(host)).toEqual([]);
    });
  });
});

describe("AppNotices › skipped cleanup (missing cloud consent)", () => {
  const notice = (host: HTMLElement) =>
    [...host.querySelectorAll<HTMLElement>(".fly-notice")].find((n) =>
      n.textContent?.includes("Transcript cleanup and action items were skipped"),
    );

  it("names who needs the OK; Cancel runs nothing, yes allows and runs them", async () => {
    skipped = ["m1", "m2"];
    const { host } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)!.textContent).toContain(
      "Anthropic needs your OK before it gets meeting content, so 2 meetings kept the raw transcript and got no action items.",
    );
    click(button(host, "Review and allow"));
    await flush();
    expect(consentRequest()).toEqual({ provider: "anthropic", atLaunch: false });
    await act(async () => answerConsent(false));
    await flush();
    expect(consents["consent.cloud_llm.anthropic"]).toBeUndefined();
    expect(api.retryConsentSkipped).not.toHaveBeenCalled();
    expect(notice(host)).toBeDefined();

    click(button(host, "Review and allow"));
    await flush();
    await act(async () => answerConsent(true));
    await flush();
    expect(consents["consent.cloud_llm.anthropic"]).toBe("true");
    expect(api.retryConsentSkipped).toHaveBeenCalledTimes(1);
    expect(notice(host)).toBeUndefined();
  });

  it("once allowed (or local), it just offers to run them", async () => {
    skipped = ["m1"];
    consents["consent.cloud_llm.anthropic"] = "true";
    const { host } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)!.textContent).toContain("1 meeting kept the raw transcript");
    click(button(host, "Run them now"));
    await flush();
    expect(api.requestCloudConsent).not.toHaveBeenCalled();
    expect(api.retryConsentSkipped).toHaveBeenCalledTimes(1);
  });

  it("its wording follows a consent or provider change made elsewhere", async () => {
    skipped = ["m1"];
    const { host } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)!.textContent).toContain("Anthropic needs your OK");
    // allowed in Settings meanwhile
    consents["consent.cloud_llm.anthropic"] = "true";
    act(() => {
      window.dispatchEvent(new Event(LLM_SETTINGS_CHANGED_EVENT));
    });
    await flush();
    expect(notice(host)!.textContent).not.toContain("needs your OK");
    expect(button(host, "Run them now")).toBeDefined();
    // or switched to another cloud provider that isn't allowed
    llm.provider = "openai";
    llm.providers.push({
      id: "openai",
      default_model: "gpt-4o",
      is_local: false,
      has_key: true,
      model: null,
      base_url: null,
    });
    act(() => {
      window.dispatchEvent(new Event(LLM_SETTINGS_CHANGED_EVENT));
    });
    await flush();
    expect(notice(host)!.textContent).toContain("OpenAI needs your OK");
  });

  it("a provider with no API key: Add a key opens Settings, then it offers to run them", async () => {
    skipped = ["m1"];
    consents["consent.cloud_llm.anthropic"] = "true";
    llm.providers[1].has_key = false;
    const p = props();
    const { host } = render(<AppNotices {...p} />);
    await flush();
    expect(notice(host)!.textContent).toContain(
      "There's no API key for Anthropic yet, so 1 meeting kept the raw transcript and got no action items. Add one in Settings › Ask and Enhance, then run them.",
    );
    click(button(host, "Add a key"));
    expect(p.onOpenLlmKeySettings).toHaveBeenCalledTimes(1);
    expect(api.retryConsentSkipped).not.toHaveBeenCalled();
    // the key is saved in Settings
    llm.providers[1].has_key = true;
    act(() => {
      window.dispatchEvent(new Event(LLM_SETTINGS_CHANGED_EVENT));
    });
    await flush();
    click(button(host, "Run them now"));
    await flush();
    expect(api.retryConsentSkipped).toHaveBeenCalledTimes(1);
  });

  it("meetings the model stopped short of: their own wording, and Run them now runs them", async () => {
    cutOff = { items: ["m1", "m2"], cleanup: [] };
    consents["consent.cloud_llm.anthropic"] = "true";
    const { host } = render(<AppNotices {...props()} />);
    await flush();
    const n = Array.from(host.querySelectorAll("*")).find((el) =>
      el.textContent?.includes("Some action items couldn't be read"),
    );
    expect(n).toBeDefined();
    expect(host.textContent).toContain(
      "The AI model didn't finish reading 2 meetings, so some action items may be missing.",
    );
    expect(host.textContent).not.toContain("kept the raw transcript");
    click(button(host, "Run them now"));
    await flush();
    expect(api.retryConsentSkipped).toHaveBeenCalledTimes(1);
    expect(host.textContent).not.toContain("Some action items couldn't be read");
  });

  it("a cut-off meeting that arrives by event shows the notice; with a consent skip it is one sentence more", async () => {
    const { host } = render(<AppNotices {...props()} />);
    await flush();
    expect(host.textContent).not.toContain("couldn't be read");
    act(() => eventHandlers["llm:ai-cut-off"]({ payload: { items: ["m4"], cleanup: [] } }));
    await flush();
    expect(host.textContent).toContain("Some action items couldn't be read");
    act(() => eventHandlers["llm:consent-skips"]({ payload: ["m3"] }));
    await flush();
    expect(host.textContent).toContain("Anthropic needs your OK");
    expect(host.textContent).toContain("1 more meeting was only partly processed.");
    // a refresh that empties the cut-off lists leaves the consent notice alone
    act(() => eventHandlers["llm:ai-cut-off"]({ payload: { items: [], cleanup: [] } }));
    await flush();
    expect(host.textContent).not.toContain("only partly processed");
    expect(host.textContent).toContain("Anthropic needs your OK");
  });

  it("a cleanup that didn't finish has its own notice, and Run them now runs it", async () => {
    cutOff = { items: [], cleanup: ["m1"] };
    consents["consent.cloud_llm.anthropic"] = "true";
    const { host } = render(<AppNotices {...props()} />);
    await flush();
    expect(host.textContent).toContain("A transcript cleanup didn't finish");
    expect(host.textContent).toContain(
      "The AI model didn't finish cleaning up 1 meeting, so its transcript is still the raw text.",
    );
    expect(host.textContent).not.toContain("action items");
    click(button(host, "Run them now"));
    await flush();
    expect(api.retryConsentSkipped).toHaveBeenCalledTimes(1);
    expect(host.textContent).not.toContain("A transcript cleanup didn't finish");

    // a meeting on both lists is one meeting, with both said
    act(() =>
      eventHandlers["llm:ai-cut-off"]({ payload: { items: ["m2", "m3"], cleanup: ["m3"] } }),
    );
    await flush();
    expect(host.textContent).toContain("Some AI work didn't finish");
  });

  it("follows the backend's list, waits out a recording, and Dismiss hides it", async () => {
    const { host, rerender } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)).toBeUndefined();
    act(() => eventHandlers["llm:consent-skips"]({ payload: ["m3"] }));
    await flush();
    expect(notice(host)).toBeDefined();
    rerender(<AppNotices {...props({ recordingActive: true })} />);
    expect(notice(host)).toBeUndefined();
    rerender(<AppNotices {...props()} />);
    click(button(host, "Dismiss"));
    expect(notice(host)).toBeUndefined();
  });
});

describe("AppNotices › audio lost in the last recording", () => {
  const notice = (host: HTMLElement) =>
    [...host.querySelectorAll<HTMLElement>(".fly-notice")].find((n) =>
      n.textContent?.includes("Part of the last recording is missing"),
    );

  it("appears on recording:audio_lost with both sides, even while recording, and Dismiss hides it", async () => {
    const { host, rerender } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)).toBeUndefined();
    act(() =>
      eventHandlers["recording:audio_lost"]({
        payload: { meeting_id: "m1", note_id: "n1", mic_lost_ms: 1200, system_lost_ms: 400 },
      }),
    );
    await flush();
    expect(notice(host)!.textContent).toContain(
      "1.2 s of your microphone and 0.4 s of the other participants’ audio were lost",
    );
    // it's about the recording that ended: a new one doesn't hide it
    rerender(<AppNotices {...props({ recordingActive: true })} />);
    expect(notice(host)).toBeDefined();
    click(button(host, "Dismiss"));
    expect(notice(host)).toBeUndefined();
  });
});

describe("AppNotices › recovered meetings set to Keep local", () => {
  const notice = (host: HTMLElement) =>
    [...host.querySelectorAll<HTMLElement>(".fly-notice")].find((n) =>
      n.textContent?.includes("set to Keep local"),
    );
  const two: RecoveredMeeting[] = [
    { meeting_id: "m1", note_id: "n1", title: "Board prep" },
    { meeting_id: "m2", note_id: "n2", title: "Vendor call" },
  ];

  it("says why, and Review opens each meeting in turn", async () => {
    recovered = [...two];
    const p = props();
    const { host } = render(<AppNotices {...p} />);
    await flush();
    expect(notice(host)!.textContent).toContain(
      "2 recovered meetings were set to Keep local because their privacy setting couldn't be confirmed.",
    );
    click(button(host, "Review the first"));
    await flush();
    expect(p.onOpenNote).toHaveBeenCalledWith("n1");
    expect(api.dismissRecoveredKeptLocal).toHaveBeenLastCalledWith("m1");
    expect(notice(host)!.textContent).toContain(
      '"Vendor call" was set to Keep local because its privacy setting',
    );
    click(button(host, "Review"));
    await flush();
    expect(p.onOpenNote).toHaveBeenLastCalledWith("n2");
    expect(notice(host)).toBeUndefined();
  });

  it("follows the backend's event, waits out a recording, and Dismiss clears it", async () => {
    const { host, rerender } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)).toBeUndefined();
    act(() => eventHandlers["privacy:recovered-kept-local"]({ payload: two }));
    await flush();
    expect(notice(host)).toBeDefined();
    rerender(<AppNotices {...props({ recordingActive: true })} />);
    expect(notice(host)).toBeUndefined();
    rerender(<AppNotices {...props()} />);
    click(button(host, "Dismiss"));
    await flush();
    expect(notice(host)).toBeUndefined();
    expect(api.dismissRecoveredKeptLocal).toHaveBeenLastCalledWith(null);
  });
});

describe("AppNotices › no backup of the library was saved", () => {
  const notice = (host: HTMLElement) =>
    [...host.querySelectorAll<HTMLElement>(".fly-notice")].find((n) =>
      n.textContent?.includes("No backup of your library was saved"),
    );

  it("says so when disk space was the reason, and Dismiss tells the backend once", async () => {
    vi.spyOn(api, "backupStatus").mockResolvedValue({ count: 0, notice: "space" });
    const dismiss = vi.spyOn(api, "dismissBackupNotice").mockResolvedValue();
    const { host } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)!.textContent).toContain(
      "couldn’t save a backup of your library before upgrading: not enough disk space",
    );
    click(host.querySelector('[aria-label="Dismiss"]'));
    await flush();
    expect(notice(host)).toBeUndefined();
    expect(dismiss).toHaveBeenCalledTimes(1);
  });

  it("names no cause it doesn't know for another failure, waits out a recording, and follows the event", async () => {
    vi.spyOn(api, "backupStatus").mockResolvedValue({ count: 3, notice: null });
    const { host, rerender } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)).toBeUndefined();
    // the compression job's own backup failed, mid-session
    act(() => eventHandlers["backup:status"]({ payload: { count: 3, notice: "failed" } }));
    await flush();
    expect(notice(host)!.textContent).toContain("couldn’t save a backup of your library");
    expect(notice(host)!.textContent).not.toContain("not enough disk space");
    rerender(<AppNotices {...props({ recordingActive: true })} />);
    expect(notice(host)).toBeUndefined();
  });

  it("is not shown when the backup was saved", async () => {
    vi.spyOn(api, "backupStatus").mockResolvedValue({ count: 1, notice: null });
    const { host } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)).toBeUndefined();
  });
});

describe("AppNotices › transcripts made on the CPU for now", () => {
  const notice = (host: HTMLElement) =>
    [...host.querySelectorAll<HTMLElement>(".fly-notice")].find((n) =>
      n.textContent?.includes("Transcripts aren't using the graphics card"),
    );

  it("asks again once a run has chosen its hardware, and Dismiss tells the backend", async () => {
    const ask = vi.spyOn(api, "gpuOffNotice").mockResolvedValue(null);
    const dismiss = vi.spyOn(api, "dismissGpuOffNotice").mockResolvedValue();
    const { host, rerender } = render(<AppNotices {...props()} />);
    await flush();
    expect(notice(host)).toBeUndefined();
    ask.mockResolvedValue({ cause: "failed", device: "Test GPU" });
    const stage = (stage: string) =>
      act(() => eventHandlers["pipeline:progress"]({ payload: { meeting_id: "m1", stage } }));
    stage("transcribing");
    await flush();
    expect(ask).toHaveBeenCalledTimes(1);
    stage("preparing-audio");
    await flush();
    expect(notice(host)!.textContent).toContain("Test GPU failed.");
    const p = props();
    rerender(<AppNotices {...p} />);
    click([...notice(host)!.querySelectorAll("button")].find((b) => b.textContent === "Settings")!);
    expect(p.onOpenEngineSettings).toHaveBeenCalledTimes(1);
    rerender(<AppNotices {...props({ recordingActive: true })} />);
    expect(notice(host)).toBeUndefined();
    rerender(<AppNotices {...props()} />);
    click(host.querySelector('[aria-label="Dismiss"]'));
    await flush();
    expect(notice(host)).toBeUndefined();
    expect(dismiss).toHaveBeenCalledTimes(1);
  });
});
