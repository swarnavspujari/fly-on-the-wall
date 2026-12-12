// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { LiveStatus } from "../types";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

type Handler = (e: { payload: unknown }) => void;
const handlers = new Map<string, Handler>();
vi.mock("@tauri-apps/api/event", () => ({
  listen: (name: string, h: Handler) => {
    handlers.set(name, h);
    return Promise.resolve(() => handlers.delete(name));
  },
}));
const backend = { status: null as LiveStatus | null, auto: true };
vi.mock("../api", () => ({
  api: {
    liveStatus: () => Promise.resolve(backend.status),
    getAsrSettings: () => Promise.resolve({ auto_transcribe: backend.auto }),
  },
}));

const { default: LivePane } = await import("./LivePane");

let root: Root | null = null;
let host: HTMLElement | null = null;

beforeEach(() => {
  backend.status = null;
  backend.auto = true;
  Element.prototype.scrollIntoView = () => {};
});

afterEach(() => {
  act(() => root?.unmount());
  host?.remove();
  root = null;
  host = null;
});

async function mount(audioTrouble = false) {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
  await act(async () => root!.render(<LivePane meetingId="m1" audioTrouble={audioTrouble} />));
}

const emit = (name: string, payload: object) =>
  act(async () => handlers.get(name)!({ payload: { meeting_id: "m1", ...payload } }));
const banner = () => host!.querySelector('[role="status"]')!.textContent;
const status = (state: string, detail = "") => emit("live:status", { state, detail });

describe("LivePane", () => {
  it("never says it is listening while captions are off", async () => {
    backend.status = { meeting_id: "m1", state: "off", detail: "" };
    await mount();
    expect(banner()).toBe("Live captions are off.The full transcript arrives after you stop.");
    expect(host!.textContent).not.toMatch(/listening/i);
    expect(host!.textContent).not.toContain("beta");
  });

  it("says when the transcript comes if it isn't made on Stop", async () => {
    backend.auto = false;
    await mount();
    expect(banner()).toContain("the full one arrives when you transcribe it.");
    await status("off");
    expect(banner()).toContain("The full transcript arrives when you transcribe it.");
  });

  it("a pause says why and that the recording goes on, then marks the gap", async () => {
    await mount();
    await emit("live:segment", { channel: "you", text: "before", start_ms: 8_000 });
    await status("paused");
    expect(banner()).toBe(
      "Captions paused: this computer is busy." +
        "You're still recording. The full transcript will cover everything.",
    );
    expect(host!.textContent).not.toMatch(/listening/i);
    expect(host!.textContent).toContain("before");

    await emit("live:gap", { start_ms: 16_000, end_ms: 75_000 });
    await status("ready");
    await emit("live:segment", { channel: "them", text: "after", start_ms: 75_000 });
    expect(banner()).toContain("Listening.");
    expect(host!.textContent).toMatch(/before.*No captions from 0:16 to 1:15.*after/);
  });

  it("doesn't claim the recording is fine when the audio is in trouble", async () => {
    await mount(true);
    await status("paused");
    expect(banner()).not.toContain("You're still recording");
    expect(banner()).not.toContain("cover everything");
    expect(banner()).toContain("The full transcript will have everything that was recorded.");
  });

  it("keeps the backend's own words when captions can't run", async () => {
    await mount();
    await status("unavailable", "No engine.");
    expect(banner()).toBe("No engine.");
  });

  it("ignores another recording's events", async () => {
    await mount();
    await emit("live:status", { meeting_id: "other", state: "off" });
    expect(banner()).toContain("Listening.");
  });
});
