import { defaultModelForTier, HINDI_ENGLISH, SMALL_MODEL } from "./settingsModel";
import type { AsrSettings, LanguageOption } from "./types";

/** Spoken-language copy and rules (Settings, the note's chip, the import
 *  queue, the re-run dialog). The values are fly_asr::language's. */

const AUTO = "auto";
const ENGLISH = "en";

/** The values above "Other languages", in order. */
const FIRST = [ENGLISH, HINDI_ENGLISH, AUTO];

/** Window event after Settings saves its transcript settings: an open note
 *  under it shows the default language. */
export const TRANSCRIPT_SETTINGS_SAVED = "fotw:transcript-settings-saved";

export interface LanguageMenu {
  first: LanguageOption[];
  others: LanguageOption[];
}

/** The menu's two parts. A saved value the app doesn't know (set by hand)
 *  stays in the list, so the menu never shows another language than the one
 *  in use. */
export function languageMenu(options: LanguageOption[], value: string): LanguageMenu {
  const known = value === "" || options.some((o) => o.value === value);
  return {
    first: [
      ...options.filter((o) => FIRST.includes(o.value)),
      ...(known ? [] : [{ value, label: value }]),
    ],
    others: options.filter((o) => !FIRST.includes(o.value)),
  };
}

export const languageLabel = (options: LanguageOption[], value: string): string =>
  options.find((o) => o.value === value)?.label ?? value;

/** One line on what a choice does to the transcript. */
export function languageHelper(value: string, label: string): string {
  switch (value) {
    case ENGLISH:
      return "Only English is written. Other languages come out wrong or missing.";
    case HINDI_ENGLISH:
      return "Keeps both languages when people switch between them. Hindi is written in Devanagari. English words may appear in either script.";
    case AUTO:
      return "Picks one language per stretch of speech. When people mix languages, some is missed. Hindi may come out as Urdu.";
    default:
      return `Only ${label} is written. Other languages come out wrong or missing.`;
  }
}

/** The saved settings that change how Hindi + English is transcribed. */
export type LanguageContext = Pick<
  AsrSettings,
  "tier" | "use_groq" | "max_quality" | "model_id" | "gpu_expected"
>;

/** What differs from the other settings for Hindi + English, or null. */
export function languageNote(value: string, s: LanguageContext | null): string | null {
  if (value !== HINDI_ENGLISH || !s) return null;
  const groq = s.tier === "cloud" || s.use_groq;
  const small = (s.model_id || defaultModelForTier(s.tier, s.max_quality)) === SMALL_MODEL;
  const parts: string[] = [];
  if (groq && small) {
    parts.push("These meetings use the Balanced model on this computer, not Groq.");
  } else if (groq) {
    parts.push("These meetings are transcribed on this computer, not by Groq.");
  } else if (small) {
    parts.push("These meetings use the Balanced model, because Fast can't write Hindi well.");
  }
  if (!s.gpu_expected) {
    parts.push("Without a graphics card this is slow: it can take longer than the meeting did.");
  }
  return parts.join(" ") || null;
}

/** What picking a language on a meeting does. */
export type LanguageChoice =
  /** Nothing is transcribed yet: saved at once. */
  | "save"
  /** There is a transcript: ask, then transcribe again. */
  | "rerun"
  /** A run is waiting or going: ask, then start it over. */
  | "restart"
  /** The audio is gone: shown only. */
  | "fixed";

/** Stages after the transcription itself: the transcript is already saved. */
const AFTER_RUN = ["polishing"];

export function languageChoice(m: {
  hasTranscript: boolean;
  stage: string | null;
  audioDeleted: boolean;
}): LanguageChoice {
  if (m.audioDeleted) return "fixed";
  if (m.stage && !AFTER_RUN.includes(m.stage)) return "restart";
  return m.hasTranscript ? "rerun" : "save";
}

/** "hi" when the letters are mostly Devanagari, so a screen reader reads them
 *  as Hindi; undefined leaves the page's language. */
export function textLang(text: string): "hi" | undefined {
  const letters = text.match(/\p{L}/gu)?.length ?? 0;
  const devanagari = text.match(/\p{Script=Devanagari}/gu)?.length ?? 0;
  // vowel signs aren't letters, but they are what Devanagari is written in
  const marks = text.match(/\p{M}/gu)?.length ?? 0;
  return devanagari > 0 && devanagari * 2 > letters + marks ? "hi" : undefined;
}
