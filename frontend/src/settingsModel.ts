// Pure logic behind the Settings overlay: section search, scroll-spy, the
// transcript-settings draft (saved all-or-nothing by set_asr_settings) and
// the "Where your data goes" tiles. Kept free of React so it is unit-tested.

import type {
  AsrSettings,
  AsrSettingsUpdate,
  GpuDevice,
  GpuOff,
  Hardware,
  LlmSettings,
  ModelStatus,
} from "./types";

export type SectionId =
  "recording" | "transcripts" | "ai" | "calendars" | "files" | "apps" | "connectors" | "general";

export interface SettingsSection {
  id: SectionId;
  title: string;
  /** Extra words search matches on (row titles, synonyms, product names). */
  keywords: string;
}

/** The sections, in nav order (spec §3.8 / Appendix A, plus Connectors). */
export const SETTINGS_SECTIONS: SettingsSection[] = [
  {
    id: "recording",
    title: "Recording",
    keywords:
      "microphone mic input audio device transcribe when i stop automatically auto live captions remind me tell people participants recording notice consent",
  },
  {
    id: "transcripts",
    title: "Transcripts",
    keywords:
      "language hindi english spoken multilingual quality fast balanced best made on groq cloud key model whisper maximum gpu graphics card vulkan speed test engine models download disk hardware computer ram cpu cores vram api key keychain fallback",
  },
  {
    id: "ai",
    title: "Ask and Enhance",
    keywords:
      "ai assistant runs on provider ollama local openai anthropic claude sonnet haiku nvidia nim model api key test endpoint base url keychain note templates prompts cleanup action items insert",
  },
  {
    id: "calendars",
    title: "Calendars",
    keywords:
      "google outlook microsoft 365 connect disconnect sign in up next oauth client id secret keychain",
  },
  {
    id: "files",
    title: "Your files and privacy",
    keywords:
      "folder data location storage space size recordings videos compress compression flac lossless search index backfill disk encryption bitlocker filevault delete audio after retention delete all my data wipe erase privacy keep local",
  },
  {
    id: "apps",
    title: "Other AI apps",
    keywords: "mcp claude desktop claude code cursor vs code connect integrations config snippet",
  },
  {
    id: "connectors",
    title: "Connectors",
    keywords:
      "connectors beta mcp servers tools apps browse custom local claude desktop import hubspot notion linear github oauth sign in api key permissions always allow needs approval blocked activity",
  },
  {
    id: "general",
    title: "General",
    keywords:
      "appearance theme dark light system updates version check download restart diagnostics logs troubleshooting",
  },
];

/** Sections whose title or keywords contain every word of the query. */
export function matchSections(
  query: string,
  sections: SettingsSection[] = SETTINGS_SECTIONS,
): SettingsSection[] {
  const words = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return sections;
  return sections.filter((s) => {
    const hay = `${s.title} ${s.keywords}`.toLowerCase();
    return words.every((w) => hay.includes(w));
  });
}

/** Scroll-spy: the last section whose top has scrolled to within
 *  `threshold` px of the viewport top; the first section before that.
 *  At the very bottom the last section wins, since a short final section
 *  can never reach the top. */
export function activeSectionAt<T extends string>(
  tops: { id: T; top: number }[],
  scrollTop: number,
  threshold = 80,
  atBottom = false,
): T | null {
  if (atBottom && tops.length > 0) return tops[tops.length - 1].id;
  let current: T | null = null;
  for (const s of tops) if (s.top - scrollTop <= threshold) current = s.id;
  return current ?? tops[0]?.id ?? null;
}

/* ------------------------------------------------------------- transcripts */

/** Rows a deep link can open Settings at (and flash). */
export type SettingsFocus = "engine" | "groq" | "llm-key";

export type Quality = "light" | "balanced" | "best";
/** "groq" = the Cloud tier; "hybrid" = Groq first, this computer fills in. */
export type MadeOn = "local" | "groq" | "hybrid";

export interface AsrDraft {
  quality: Quality;
  madeOn: MadeOn;
  modelId: string;
  maxQuality: boolean;
  /** "auto", "cpu" or a GPU's id. */
  gpuDevice: string;
  /** Default spoken language. */
  language: string;
}

const QUALITIES: Quality[] = ["light", "balanced", "best"];
const isQuality = (t: string): t is Quality => (QUALITIES as string[]).includes(t);

/** The editable transcript settings, derived from what's saved. */
export function asrDraftFrom(s: AsrSettings): AsrDraft {
  const quality: Quality = isQuality(s.tier)
    ? s.tier
    : isQuality(s.hw.recommended_tier)
      ? s.hw.recommended_tier
      : "balanced";
  const madeOn: MadeOn = s.tier === "cloud" ? "groq" : s.use_groq ? "hybrid" : "local";
  return {
    quality,
    madeOn,
    modelId: s.model_id ?? "",
    maxQuality: s.max_quality,
    gpuDevice: s.hardware.choice,
    language: s.language.value,
  };
}

/** The set_asr_settings payload for a draft. `groqKey` is sent only when
 *  typed: an empty string would delete the saved key. */
export function asrUpdateFrom(
  draft: AsrDraft,
  saved: AsrSettings,
  autoTranscribe: boolean,
  groqKey: string,
): AsrSettingsUpdate {
  return {
    tier: draft.madeOn === "groq" ? "cloud" : draft.quality,
    model_id: draft.modelId || null,
    // Keep a saved Cloud tier's own use_groq flag untouched.
    use_groq:
      draft.madeOn === "hybrid" ||
      (draft.madeOn === "groq" && saved.tier === "cloud" && saved.use_groq),
    max_quality: draft.maxQuality,
    auto_transcribe: autoTranscribe,
    gpu_device: draft.gpuDevice,
    language: draft.language,
    groq_key: groqKey ? groqKey : null,
  };
}

/** True when the draft (or a typed Groq key) differs from what's saved. */
export function isAsrDirty(draft: AsrDraft, saved: AsrSettings | null, groqKey: string): boolean {
  if (!saved) return false;
  if (groqKey) return true;
  const base = asrDraftFrom(saved);
  return (
    draft.madeOn !== base.madeOn ||
    (draft.madeOn !== "groq" && draft.quality !== base.quality) ||
    draft.modelId !== base.modelId ||
    draft.maxQuality !== base.maxQuality ||
    draft.gpuDevice !== base.gpuDevice ||
    draft.language !== base.language
  );
}

/** Mirrors hw::default_model_for_tier (src-tauri/src/hw.rs): the whisper
 *  model a tier uses when no specific model is chosen. */
export function defaultModelForTier(tier: string, maxQuality: boolean): string {
  if (maxQuality) return "ggml-large-v3-q5_0";
  return tier === "light" ? SMALL_MODEL : "ggml-large-v3-turbo-q5_0";
}

export const SMALL_MODEL = "ggml-small-q5_1";
/** fly_asr::language::HINDI_ENGLISH. */
export const HINDI_ENGLISH = "hi-en";

/** Mirrors hw::model_for_language: the small model can't do Hindi. */
export const modelForLanguage = (wanted: string, language: string): string =>
  language === HINDI_ENGLISH && wanted === SMALL_MODEL
    ? defaultModelForTier("balanced", false)
    : wanted;

/** The model the local engine will load for this draft. */
export function effectiveModel(
  draft: AsrDraft,
  models: ModelStatus[],
): { id: string; model: ModelStatus | null } {
  const tier = draft.madeOn === "groq" ? "cloud" : draft.quality;
  const wanted = draft.modelId || defaultModelForTier(tier, draft.maxQuality);
  const id = modelForLanguage(wanted, draft.language);
  return { id, model: models.find((m) => m.id === id) ?? null };
}

export interface HardwareRow {
  helper: string;
  tone: "default" | "warning";
  testAgain: boolean;
  /** Empty = no menu. */
  options: { value: string; label: string }[];
  disabled: boolean;
}

/** Why transcription is on the CPU, in one sentence. */
export function gpuOffReason(off: GpuOff): string {
  switch (off.cause) {
    case "download":
      return "The speech engine for the graphics card couldn't be downloaded. The next transcript tries again.";
    case "damaged":
      return "A file the speech engine needs for the graphics card is missing. Security software may have removed it.";
    case "listing":
      return "The graphics card didn't respond.";
    case "failed":
      return `${off.device ?? "The graphics card"} failed.`;
  }
}

/** Two cards of the same name get " 1" and " 2". */
export function gpuLabel(d: GpuDevice, devices: GpuDevice[]): string {
  const same = devices.filter((o) => o.name === d.name);
  return same.length > 1 ? `${d.name} ${same.indexOf(d) + 1}` : d.name;
}

/** The "Transcription hardware" row for the choice in the menu (saved or
 *  not) and the model it would run. `fast` = Quality is already Fast. */
export function hardwareRow(
  hw: Hardware,
  available: boolean,
  choice: string,
  modelId: string,
  fast: boolean,
): HardwareRow {
  const row = (helper: string, extra: Partial<Omit<HardwareRow, "helper">> = {}): HardwareRow => ({
    helper,
    tone: "default",
    testAgain: false,
    options: [],
    disabled: false,
    ...extra,
  });
  if (!available)
    return row(
      "Not available on this Mac. GPU transcription needs Apple Silicon, so this computer uses the CPU.",
    );

  const auto = { value: "auto", label: "Automatic" };
  const cpu = { value: "cpu", label: "CPU only" };
  const cpuHelper = "Slower, but leaves the graphics card free for other apps.";
  if (!hw.lists_devices) {
    const options = [auto, cpu];
    if (choice === "cpu") return row(cpuHelper, { options });
    if (hw.fault?.model_id === modelId)
      return row(
        "GPU transcription failed on this computer, so it stays on the CPU. Test again to retry.",
        { options, tone: "warning", testAgain: true },
      );
    return row("Uses the graphics card if the speech engine on this computer can.", { options });
  }

  const { devices } = hw;
  const known = choice === "auto" || choice === "cpu" || devices.some((d) => d.id === choice);
  const options = [
    ...(known || hw.detection === "pending"
      ? []
      : [{ value: choice, label: `Not found: ${choice}` }]),
    auto,
    ...devices.map((d) => ({ value: d.id, label: gpuLabel(d, devices) })),
    cpu,
  ];
  if (hw.detection === "pending") {
    const menu = known ? options : [...options, { value: choice, label: choice }];
    return row("Looking for graphics cards…", { options: menu, disabled: true });
  }
  if (devices.length === 0 && known && !hw.off)
    return row("No graphics card found, so transcripts are made on the CPU.");

  const testOf = (id: string) => hw.tests.find((t) => t.device_id === id && t.model_id === modelId);
  const isPaused = (id: string) =>
    hw.paused.some((p) => p.device_id === id && p.model_id === modelId);
  // What Automatic uses: of the cards that aren't paused or slower than the
  // CPU, the fastest (untimed ones keep their order, last).
  const secs = (d: GpuDevice) => testOf(d.id)?.gpu_secs ?? Number.MAX_VALUE;
  const pick = devices
    .filter((d) => !isPaused(d.id) && testOf(d.id)?.gpu_wins !== false)
    .sort((a, b) => secs(a) - secs(b))[0] as GpuDevice | undefined;
  const pickName = pick ? gpuLabel(pick, devices) : "the CPU";
  if (!known)
    return row(`${choice} isn't available. Using ${pickName} until it's back.`, {
      tone: "warning",
      options,
    });
  if (choice === "cpu") return row(cpuHelper, { options });

  // Nothing works right now, whichever card it would be.
  if (hw.off && hw.off.cause !== "failed" && choice === hw.choice)
    return row(`Using the CPU. ${gpuOffReason(hw.off)}`, {
      tone: "warning",
      options,
      testAgain: true,
    });

  // A failure belongs to the saved choice: changing it starts afresh.
  const fault = hw.fault;
  if (
    fault &&
    choice === hw.choice &&
    fault.model_id === modelId &&
    (choice === "auto" || choice === fault.device_id)
  ) {
    const device = devices.find((d) => d.id === fault.device_id);
    const name = device ? gpuLabel(device, devices) : fault.device_name;
    const other = devices.find((d) => d.id === fault.finished_on);
    const finisher =
      fault.finished_on === "cpu"
        ? "the CPU"
        : fault.finished_on === "cloud"
          ? "Groq"
          : other
            ? gpuLabel(other, devices)
            : fault.finished_on;
    if (fault.kind === "oom")
      return row(
        `The last transcript ran out of graphics memory, so ${finisher} finished it. ` +
          `Close other apps before the next one${fast ? "." : ", or choose Fast quality."}`,
        { tone: "warning", options },
      );
    return row(
      fault.paused
        ? `${name} failed more than once, so it's paused for up to a week. Using ${
            choice === "auto" ? pickName : "the CPU"
          } meanwhile.`
        : `${name} couldn't finish the last transcript, so ${finisher} did.`,
      { tone: "warning", options, testAgain: true },
    );
  }
  if (choice !== "auto") {
    const chosen = devices.find((d) => d.id === choice)!;
    return row(`Always uses ${gpuLabel(chosen, devices)}.`, { options });
  }

  const times = (t: Hardware["tests"][number] | undefined) =>
    t?.gpu_secs != null && t.cpu_secs != null
      ? ` Speed test: graphics card ${t.gpu_secs.toFixed(0)} s, CPU ${t.cpu_secs.toFixed(0)} s.`
      : "";
  if (!pick) {
    const tested = devices.map((d) => testOf(d.id)).find((t) => t);
    return row(
      tested
        ? `Using the CPU because it's faster here.${times(tested)}`
        : "Using the CPU for now, because the graphics card keeps failing.",
      { options, testAgain: true },
    );
  }
  const test = testOf(pick.id);
  return test
    ? row(`Using ${pickName}.${times(test)}`, { options, testAgain: true })
    : row(`Will use ${pickName}. A short speed test runs before the next transcript.`, {
        options,
      });
}

/** One honest helper line per quality (no WER claims, spec §3.8.5). */
export function qualityHelper(q: Quality, recommended: string): string {
  const base: Record<Quality, string> = {
    light: "Ready soonest. Best for clear audio.",
    balanced: "Accurate on most meetings.",
    best: "Same model as Balanced. Maximum quality (More options) uses the largest one.",
  };
  return q === recommended ? `Recommended for this computer. ${base[q]}` : base[q];
}

export function madeOnHelper(m: MadeOn): string {
  switch (m) {
    case "local":
      return "Audio never leaves this computer.";
    case "groq":
      return "Audio is sent to Groq; this computer only steps in if Groq is busy or fails. Notes you keep local stay here.";
    case "hybrid":
      return "Groq while its free quota lasts; this computer fills in at your Quality setting. Notes you keep local stay here.";
  }
}

/* ------------------------------------------------------------- providers */

const PROVIDER_LABELS: Record<string, string> = {
  ollama: "This computer (Ollama)",
  anthropic: "Anthropic (Claude)",
  openai: "OpenAI",
  nim: "NVIDIA NIM",
};

/** Who processes the text for each cloud provider (disclosure copy). */
const PROVIDER_VENDORS: Record<string, string> = {
  anthropic: "Anthropic",
  openai: "OpenAI",
  nim: "NVIDIA",
};

export const providerLabel = (id: string) => PROVIDER_LABELS[id] ?? id;
export const providerVendor = (id: string) => PROVIDER_VENDORS[id] ?? id;

/** Default endpoints of the providers whose saved key follows the Base URL
 *  (llm_commands.rs key_endpoint). Anthropic's host is fixed; Ollama has no
 *  key. */
const KEY_ENDPOINT_DEFAULTS: Record<string, string> = {
  openai: "https://api.openai.com/v1",
  nim: "https://integrate.api.nvidia.com/v1",
};

function endpointOrigin(provider: string, url: string): string | null {
  const fallback = KEY_ENDPOINT_DEFAULTS[provider];
  if (!fallback) return null;
  const raw = url.trim() || fallback;
  try {
    return new URL(raw).origin;
  } catch {
    return `invalid:${raw}`;
  }
}

/** True when `draftUrl` points `provider` at another server (scheme, host
 *  or port) than `savedUrl`. The backend then drops the saved key and the
 *  provider's cloud consent, so both are asked for again. */
export function serverChanged(
  provider: string,
  savedUrl: string | null,
  draftUrl: string,
): boolean {
  return endpointOrigin(provider, savedUrl ?? "") !== endpointOrigin(provider, draftUrl);
}

/** True when saving `draftUrl` would send `provider`'s saved key to another
 *  server: the backend then wants the key entered again with the change. */
export function serverChangeNeedsKey(
  provider: string,
  hasKey: boolean,
  savedUrl: string | null,
  draftUrl: string,
): boolean {
  return hasKey && serverChanged(provider, savedUrl, draftUrl);
}

/** The host (with any port) of `url` when it isn't `provider`'s default
 *  server, as the consent dialog names it (llm_commands.rs
 *  custom_endpoint_host), else null. */
export function customServerHost(provider: string, url: string | null): string | null {
  if (!serverChanged(provider, null, url ?? "")) return null;
  try {
    return new URL((url ?? "").trim()).host || null;
  } catch {
    return (url ?? "").trim() || null;
  }
}

/* ------------------------------------------------------------- data tiles */

export interface DataTile {
  section: SectionId;
  label: string;
  where: string;
  cloud: boolean;
  /** Small print under the location. */
  note: string | null;
}

/** "Where your data goes": from the SAVED settings, never an unsaved draft. */
export function dataTiles(asr: AsrSettings | null, llm: LlmSettings | null): DataTile[] {
  const groq = !!asr && (asr.tier === "cloud" || asr.use_groq);
  const provider = llm?.providers.find((p) => p.id === llm.provider) ?? null;
  const aiCloud = !!provider && !provider.is_local;
  return [
    {
      section: "recording",
      label: "Recordings",
      where: "This computer",
      cloud: false,
      note: null,
    },
    {
      section: "transcripts",
      label: "Transcripts",
      where: groq ? "Groq cloud" : "This computer",
      cloud: groq,
      note: groq ? "Except notes you keep local." : null,
    },
    {
      section: "ai",
      label: "Ask and Enhance",
      where: aiCloud ? `${providerVendor(provider!.id)} cloud` : "This computer",
      cloud: aiCloud,
      note: aiCloud
        ? "Also transcript cleanup and action items, except notes you keep local."
        : "Also transcript cleanup and action items.",
    },
  ];
}

/* ------------------------------------------------------------- other AI apps */

/** The MCP server command from the mcp_config snippet, for the per-app
 *  instructions. Null when the snippet can't be read. */
export function mcpCommand(snippet: string): { command: string; args: string[] } | null {
  try {
    const parsed = JSON.parse(snippet) as {
      mcpServers?: Record<string, { command?: unknown; args?: unknown }>;
    };
    const first = Object.values(parsed.mcpServers ?? {})[0];
    if (!first || typeof first.command !== "string") return null;
    const args = Array.isArray(first.args) ? first.args.map(String) : [];
    return { command: first.command, args };
  } catch {
    return null;
  }
}

/** `claude mcp add` one-liner for Claude Code. */
export function claudeCodeCommand(cmd: { command: string; args: string[] }): string {
  const q = (s: string) => (/[\s"]/.test(s) ? `"${s.replace(/"/g, '\\"')}"` : s);
  return ["claude mcp add flyonthewall --", q(cmd.command), ...cmd.args.map(q)].join(" ");
}
