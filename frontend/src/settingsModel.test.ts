import { describe, expect, it } from "vitest";
import {
  SETTINGS_SECTIONS,
  activeSectionAt,
  asrDraftFrom,
  asrUpdateFrom,
  claudeCodeCommand,
  dataTiles,
  effectiveModel,
  hardwareRow,
  isAsrDirty,
  matchSections,
  mcpCommand,
  qualityHelper,
  customServerHost,
  serverChangeNeedsKey,
  serverChanged,
} from "./settingsModel";
import type { AsrSettings, Hardware, LlmSettings } from "./types";

const MODEL = "ggml-large-v3-turbo-q5_0";
const RTX = "NVIDIA GeForce RTX 3050 Laptop GPU";
const IRIS = "Intel(R) Iris(R) Xe Graphics";
const hardware = (p: Partial<Hardware> = {}): Hardware => ({
  choice: "auto",
  lists_devices: true,
  detection: "ready",
  devices: [
    { id: RTX, name: RTX, kind: "dedicated", memory_mb: 3962 },
    { id: IRIS, name: IRIS, kind: "built_in", memory_mb: 128 },
  ],
  tests: [],
  paused: [],
  fault: null,
  off: null,
  ...p,
});

const asr = (p: Partial<AsrSettings> = {}): AsrSettings => ({
  tier: "balanced",
  model_id: null,
  use_groq: false,
  max_quality: false,
  has_groq_key: false,
  auto_transcribe: true,
  hardware: hardware(),
  gpu_available: true,
  hw: { ram_gb: 16, cpu_cores: 8, gpu_name: null, vram_mb: null, recommended_tier: "balanced" },
  models: [
    { id: "ggml-small-q5_1", display: "small", bytes: 1, installed: true },
    { id: "ggml-large-v3-turbo-q5_0", display: "large-v3-turbo", bytes: 2, installed: true },
    { id: "ggml-large-v3-q5_0", display: "large-v3", bytes: 3, installed: false },
  ],
  engine_installed: true,
  engine_managed: true,
  language: { value: "en", options: [] },
  gpu_expected: true,
  ...p,
});

const llm = (provider: string): LlmSettings => ({
  provider,
  providers: [
    {
      id: "ollama",
      default_model: "llama3.1",
      is_local: true,
      has_key: false,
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
});

describe("section search", () => {
  it("lists all eight sections in order for an empty query", () => {
    expect(matchSections("  ").map((s) => s.id)).toEqual([
      "recording",
      "transcripts",
      "ai",
      "calendars",
      "files",
      "apps",
      "connectors",
      "general",
    ]);
    expect(SETTINGS_SECTIONS).toHaveLength(8);
  });

  it("matches titles and keywords, case-insensitively", () => {
    expect(matchSections("mcp").map((s) => s.id)).toEqual(["apps", "connectors"]);
    expect(matchSections("always allow").map((s) => s.id)).toEqual(["connectors"]);
    expect(matchSections("beta").map((s) => s.id)).toEqual(["connectors"]);
    expect(matchSections("GROQ").map((s) => s.id)).toEqual(["transcripts"]);
    expect(matchSections("dark").map((s) => s.id)).toEqual(["general"]);
    expect(matchSections("templates").map((s) => s.id)).toEqual(["ai"]);
    expect(matchSections("retention").map((s) => s.id)).toEqual(["files"]);
  });

  it("needs every word to match", () => {
    expect(matchSections("google client").map((s) => s.id)).toEqual(["calendars"]);
    expect(matchSections("google banana")).toEqual([]);
  });
});

describe("scroll-spy", () => {
  const tops = [
    { id: "a", top: 0 },
    { id: "b", top: 400 },
    { id: "c", top: 900 },
  ];
  it("picks the last section near the top", () => {
    expect(activeSectionAt(tops, 0)).toBe("a");
    expect(activeSectionAt(tops, 330)).toBe("b");
    expect(activeSectionAt(tops, 2000)).toBe("c");
  });
  it("picks the last section once scrolled to the bottom", () => {
    expect(activeSectionAt(tops, 700, 80, true)).toBe("c");
    expect(activeSectionAt(tops, 700, 80, false)).toBe("b");
  });
  it("falls back to the first section", () => {
    expect(activeSectionAt([{ id: "a", top: 300 }], 0)).toBe("a");
    expect(activeSectionAt([], 0)).toBeNull();
  });
});

describe("transcript draft", () => {
  it("maps tiers onto Quality + Made on", () => {
    expect(asrDraftFrom(asr()).madeOn).toBe("local");
    expect(asrDraftFrom(asr({ use_groq: true, tier: "light" }))).toMatchObject({
      madeOn: "hybrid",
      quality: "light",
    });
    // the Cloud tier keeps a sensible local quality for when you switch back
    expect(
      asrDraftFrom(
        asr({
          tier: "cloud",
          hw: { ...asr().hw, recommended_tier: "best" },
        }),
      ),
    ).toMatchObject({ madeOn: "groq", quality: "best" });
  });

  it("round-trips every saved combination unchanged", () => {
    const combos: Partial<AsrSettings>[] = [
      { tier: "light" },
      { tier: "best", max_quality: true, model_id: "ggml-small-q5_1" },
      { tier: "balanced", use_groq: true },
      { tier: "cloud" },
      { tier: "cloud", use_groq: true },
      { tier: "balanced", hardware: hardware({ choice: "cpu" }), auto_transcribe: false },
    ];
    for (const c of combos) {
      const saved = asr(c);
      const draft = asrDraftFrom(saved);
      expect(isAsrDirty(draft, saved, "")).toBe(false);
      const u = asrUpdateFrom(draft, saved, saved.auto_transcribe, "");
      expect(u).toEqual({
        tier: saved.tier,
        model_id: saved.model_id,
        use_groq: saved.use_groq,
        max_quality: saved.max_quality,
        auto_transcribe: saved.auto_transcribe,
        gpu_device: saved.hardware.choice,
        language: saved.language.value,
        groq_key: null,
      });
    }
  });

  it("builds the payload for each Made on choice", () => {
    const saved = asr();
    const d = asrDraftFrom(saved);
    expect(asrUpdateFrom({ ...d, madeOn: "groq" }, saved, true, "gsk_1")).toMatchObject({
      tier: "cloud",
      use_groq: false,
      groq_key: "gsk_1",
    });
    expect(
      asrUpdateFrom({ ...d, madeOn: "hybrid", quality: "light" }, saved, true, ""),
    ).toMatchObject({ tier: "light", use_groq: true, groq_key: null });
  });

  it("never sends an empty Groq key (that would delete the saved one)", () => {
    const saved = asr({ has_groq_key: true });
    expect(asrUpdateFrom(asrDraftFrom(saved), saved, true, "").groq_key).toBeNull();
  });

  it("flags edits, including a typed key", () => {
    const saved = asr();
    const d = asrDraftFrom(saved);
    expect(isAsrDirty({ ...d, quality: "best" }, saved, "")).toBe(true);
    expect(isAsrDirty({ ...d, gpuDevice: "cpu" }, saved, "")).toBe(true);
    expect(isAsrDirty({ ...d, language: "hi-en" }, saved, "")).toBe(true);
    expect(isAsrDirty({ ...d, modelId: "ggml-small-q5_1" }, saved, "")).toBe(true);
    expect(isAsrDirty(d, saved, "gsk_")).toBe(true);
    expect(isAsrDirty(d, null, "gsk_")).toBe(false);
  });

  it("resolves the model the engine will use", () => {
    const s = asr();
    const d = asrDraftFrom(s);
    expect(effectiveModel(d, s.models).id).toBe("ggml-large-v3-turbo-q5_0");
    expect(effectiveModel({ ...d, quality: "light" }, s.models).id).toBe("ggml-small-q5_1");
    expect(effectiveModel({ ...d, maxQuality: true }, s.models).model?.display).toBe("large-v3");
    expect(
      effectiveModel({ ...d, modelId: "ggml-small-q5_1", maxQuality: true }, s.models).id,
    ).toBe("ggml-small-q5_1");
  });

  it("only calls the recommended tier recommended", () => {
    expect(qualityHelper("balanced", "balanced")).toMatch(/^Recommended for this computer/);
    expect(qualityHelper("best", "balanced")).not.toMatch(/Recommended/);
    expect(qualityHelper("best", "balanced")).not.toMatch(/WER|Most accurate/);
  });
});

describe("Where your data goes", () => {
  it("is all local by default", () => {
    const tiles = dataTiles(asr(), llm("ollama"));
    expect(tiles.map((t) => [t.label, t.where, t.cloud])).toEqual([
      ["Recordings", "This computer", false],
      ["Transcripts", "This computer", false],
      ["Ask and Enhance", "This computer", false],
    ]);
  });

  it("names the cloud and covers cleanup, action items and keep-local", () => {
    const tiles = dataTiles(asr({ use_groq: true }), llm("anthropic"));
    expect(tiles[1]).toMatchObject({ where: "Groq cloud", cloud: true });
    expect(tiles[1].note).toMatch(/except notes you keep local/i);
    expect(tiles[2]).toMatchObject({ where: "Anthropic cloud", cloud: true });
    expect(tiles[2].note).toMatch(/transcript cleanup/);
    expect(tiles[2].note).toMatch(/action items/);
    expect(tiles[2].note).toMatch(/except notes you keep local/);
    // the Ask tile mentions cleanup + items even when local
    expect(dataTiles(asr(), llm("ollama"))[2].note).toMatch(/cleanup and action items/);
  });

  it("treats the Cloud tier as Groq", () => {
    expect(dataTiles(asr({ tier: "cloud" }), null)[1].where).toBe("Groq cloud");
  });
});

describe("MCP instructions", () => {
  const snippet = JSON.stringify({
    mcpServers: {
      flyonthewall: {
        command: "C:\\Program Files\\Fly on the Wall\\flyonthewall-mcp.exe",
        args: [],
      },
    },
  });
  it("reads the server command from the snippet", () => {
    expect(mcpCommand(snippet)).toEqual({
      command: "C:\\Program Files\\Fly on the Wall\\flyonthewall-mcp.exe",
      args: [],
    });
    expect(mcpCommand("not json")).toBeNull();
    expect(mcpCommand("{}")).toBeNull();
  });
  it("quotes paths with spaces for Claude Code", () => {
    expect(claudeCodeCommand(mcpCommand(snippet)!)).toBe(
      'claude mcp add flyonthewall -- "C:\\Program Files\\Fly on the Wall\\flyonthewall-mcp.exe"',
    );
    expect(claudeCodeCommand({ command: "/usr/bin/fly-mcp", args: ["--x"] })).toBe(
      "claude mcp add flyonthewall -- /usr/bin/fly-mcp --x",
    );
  });
});

describe("serverChangeNeedsKey", () => {
  it("asks for the key only when a saved key would go to another server", () => {
    // no key saved: nothing to protect
    expect(serverChangeNeedsKey("openai", false, null, "https://other.example/v1")).toBe(false);
    // the default, blank or spelled out, is one server
    expect(serverChangeNeedsKey("openai", true, null, "https://api.openai.com/v1")).toBe(false);
    expect(serverChangeNeedsKey("openai", true, "https://api.openai.com/v1", "  ")).toBe(false);
    // same server, another path
    expect(
      serverChangeNeedsKey("nim", true, "https://proxy.example/v1", "https://proxy.example/x/v1"),
    ).toBe(false);
    // another host, scheme or port
    expect(serverChangeNeedsKey("openai", true, null, "https://other.example/v1")).toBe(true);
    expect(serverChangeNeedsKey("openai", true, null, "https://api.openai.com:8443/v1")).toBe(true);
    expect(serverChangeNeedsKey("nim", true, "https://proxy.example/v1", "")).toBe(true);
    // Anthropic's host is fixed and Ollama has no key
    expect(serverChangeNeedsKey("anthropic", true, null, "https://other.example")).toBe(false);
    expect(serverChangeNeedsKey("ollama", true, null, "http://10.0.0.2:11434")).toBe(false);
  });
});

describe("serverChanged / customServerHost", () => {
  it("compares servers by origin, with or without a saved key", () => {
    expect(serverChanged("openai", null, "https://other.example/v1")).toBe(true);
    expect(serverChanged("nim", null, "https://integrate.api.nvidia.com/v1")).toBe(false);
    expect(serverChanged("nim", "https://p.example/v1", "https://p.example/x")).toBe(false);
    expect(serverChanged("anthropic", null, "https://other.example")).toBe(false);
  });

  it("names a custom server's host (and port) for the consent dialog", () => {
    expect(customServerHost("openai", null)).toBeNull();
    expect(customServerHost("openai", "https://api.openai.com/v1")).toBeNull();
    expect(customServerHost("openai", "https://proxy.example:8443/v1")).toBe("proxy.example:8443");
    expect(customServerHost("nim", "https://nim.example/v1")).toBe("nim.example");
    expect(customServerHost("anthropic", "https://other.example")).toBeNull();
  });
});

describe("the Transcription hardware row", () => {
  const row = (p: Partial<Hardware> = {}, choice = p.choice ?? "auto", fast = false) =>
    hardwareRow(hardware(p), true, choice, MODEL, fast);
  const labels = (r: ReturnType<typeof row>) => r.options.map((o) => o.label);
  const test = (device_id: string, gpu_wins: boolean, gpu_secs = 8) => ({
    device_id,
    model_id: MODEL,
    gpu_wins,
    gpu_secs,
    cpu_secs: 38,
  });
  const fault = (p: Partial<NonNullable<Hardware["fault"]>> = {}): Hardware["fault"] => ({
    device_id: RTX,
    device_name: RTX,
    model_id: MODEL,
    kind: "other",
    finished_on: "cpu",
    paused: false,
    ...p,
  });

  it("offers Automatic, every card and the CPU", () => {
    const r = row();
    expect(labels(r)).toEqual(["Automatic", RTX, IRIS, "CPU only"]);
    expect(r.helper).toBe(`Will use ${RTX}. A short speed test runs before the next transcript.`);
    expect(r.testAgain).toBe(false);
  });

  it("numbers two cards of the same name", () => {
    const twins = ["RTX", "RTX#2"].map((id) => ({
      id,
      name: "RTX",
      kind: "dedicated" as const,
      memory_mb: 1,
    }));
    const r = row({ devices: twins, choice: "RTX#2" });
    expect(labels(r)).toEqual(["Automatic", "RTX 1", "RTX 2", "CPU only"]);
    expect(r.helper).toBe("Always uses RTX 2.");
  });

  it("says what the speed test found, for this model only", () => {
    expect(row({ tests: [test(RTX, true), test(IRIS, true, 18)] })).toMatchObject({
      helper: `Using ${RTX}. Speed test: graphics card 8 s, CPU 38 s.`,
      testAgain: true,
    });
    expect(row({ tests: [test(RTX, false, 41), test(IRIS, true, 18)] }).helper).toContain(
      `Using ${IRIS}. Speed test: graphics card 18 s`,
    );
    expect(row({ tests: [test(RTX, false, 41), test(IRIS, false, 50)] }).helper).toBe(
      "Using the CPU because it's faster here. Speed test: graphics card 41 s, CPU 38 s.",
    );
    expect(row({ tests: [{ ...test(RTX, true), model_id: "another" }] }).helper).toContain(
      "Will use",
    );
  });

  it("describes the choice in the menu, saved or not", () => {
    expect(row({}, IRIS).helper).toBe(`Always uses ${IRIS}.`);
    expect(row({}, "cpu").helper).toContain("Slower");
    // a failure belongs to the saved choice
    expect(row({ fault: fault() }, IRIS).helper).toBe(`Always uses ${IRIS}.`);
  });

  it("keeps a card that's gone, with what is used instead", () => {
    const r = row({ choice: "Old GPU" });
    expect(labels(r)[0]).toBe("Not found: Old GPU");
    expect(r.helper).toBe(`Old GPU isn't available. Using ${RTX} until it's back.`);
    expect(r.tone).toBe("warning");
    // even when no card is left
    expect(row({ choice: "Old GPU", devices: [] }).helper).toContain("Using the CPU until");
  });

  it("explains failures", () => {
    expect(row({ fault: fault({ kind: "oom" }) }).helper).toBe(
      "The last transcript ran out of graphics memory, so the CPU finished it. Close other apps before the next one, or choose Fast quality.",
    );
    expect(row({ fault: fault({ kind: "oom" }) }, "auto", true).helper).not.toContain("Fast");
    expect(row({ fault: fault({ finished_on: "cloud" }) }).helper).toContain("so Groq did.");
    expect(row({ fault: fault({ finished_on: IRIS }) })).toMatchObject({
      helper: `${RTX} couldn't finish the last transcript, so ${IRIS} did.`,
      tone: "warning",
      testAgain: true,
    });
    const paused = row({
      fault: fault({ paused: true }),
      paused: [{ device_id: RTX, model_id: MODEL }],
    });
    expect(paused.helper).toContain(`Using ${IRIS} meanwhile.`);
    expect(paused.testAgain).toBe(true);
  });

  it("names the fastest card, not the first", () => {
    expect(row({ tests: [test(RTX, true, 20), test(IRIS, true, 9)] }).helper).toContain(
      `Using ${IRIS}. Speed test: graphics card 9 s`,
    );
  });

  it("says why no card is used, with or without a list", () => {
    const off = { cause: "listing" as const, device: null };
    const tests = [test(RTX, true)];
    for (const p of [
      { off, tests },
      { off, devices: [] },
    ])
      expect(row(p)).toMatchObject({
        helper: "Using the CPU. The graphics card didn't respond.",
        tone: "warning",
        testAgain: true,
      });
    // it was about the saved choice
    expect(row({ off }, "cpu").helper).toContain("Slower");
  });

  it("shows no menu when there is nothing to choose", () => {
    expect(row({ devices: [] })).toMatchObject({
      helper: "No graphics card found, so transcripts are made on the CPU.",
      options: [],
    });
    expect(row({ devices: [], detection: "failed" }).options).toEqual([]);
    expect(hardwareRow(hardware(), false, "auto", MODEL, false).options).toEqual([]);
  });

  it("waits for the first list with the saved choice in place", () => {
    const r = row({ devices: [], detection: "pending", choice: RTX });
    expect(r.disabled).toBe(true);
    expect(r.helper).toBe("Looking for graphics cards…");
    expect(labels(r)).toContain(RTX);
    expect(labels(r)).not.toContain(`Not found: ${RTX}`);
  });

  it("is Automatic or CPU only where cards aren't listed", () => {
    const mac = { lists_devices: false, devices: [] };
    expect(labels(row(mac))).toEqual(["Automatic", "CPU only"]);
    expect(row(mac).testAgain).toBe(false);
    expect(row({ ...mac, fault: fault({ device_id: "", paused: true }) })).toMatchObject({
      tone: "warning",
      testAgain: true,
    });
  });
});
