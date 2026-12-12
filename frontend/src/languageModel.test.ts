import { describe, expect, it } from "vitest";
import {
  languageChoice,
  languageHelper,
  languageMenu,
  languageNote,
  textLang,
} from "./languageModel";
import { modelForLanguage } from "./settingsModel";

const options = [
  { value: "en", label: "English" },
  { value: "hi-en", label: "Hindi + English" },
  { value: "auto", label: "Detect automatically" },
  { value: "fr", label: "French" },
  { value: "de", label: "German" },
];
const local = {
  tier: "balanced",
  use_groq: false,
  max_quality: false,
  model_id: null,
  gpu_expected: true,
};

describe("languageMenu", () => {
  it("puts the three common choices first", () => {
    const m = languageMenu(options, "en");
    expect(m.first.map((o) => o.value)).toEqual(["en", "hi-en", "auto"]);
    expect(m.others.map((o) => o.value)).toEqual(["fr", "de"]);
  });
  it("keeps a saved value it doesn't know", () => {
    expect(languageMenu(options, "xx").first.at(-1)).toEqual({ value: "xx", label: "xx" });
    expect(languageMenu(options, "").first).toHaveLength(3);
  });
});

describe("what a choice does", () => {
  it("is honest about mixed speech and detection", () => {
    expect(languageHelper("auto", "Detect automatically")).toContain("Hindi may come out as Urdu");
    expect(languageHelper("de", "German")).toBe(
      "Only German is written. Other languages come out wrong or missing.",
    );
  });
  it("says where Hindi + English runs when the settings say otherwise", () => {
    expect(languageNote("hi-en", local)).toBeNull();
    expect(languageNote("en", { ...local, use_groq: true, gpu_expected: false })).toBeNull();
    expect(languageNote("hi-en", { ...local, use_groq: true })).toContain("not by Groq");
    expect(languageNote("hi-en", { ...local, tier: "cloud" })).toContain("not by Groq");
    expect(languageNote("hi-en", { ...local, tier: "light" })).toContain("Balanced model");
    expect(languageNote("hi-en", { ...local, tier: "light", use_groq: true })).toBe(
      "These meetings use the Balanced model on this computer, not Groq.",
    );
    expect(languageNote("hi-en", { ...local, tier: "light", max_quality: true })).toBeNull();
    expect(languageNote("hi-en", { ...local, gpu_expected: false })).toContain("slow");
  });
  it("never uses the small model for Hindi + English", () => {
    expect(modelForLanguage("ggml-small-q5_1", "hi-en")).toBe("ggml-large-v3-turbo-q5_0");
    expect(modelForLanguage("ggml-small-q5_1", "en")).toBe("ggml-small-q5_1");
    expect(modelForLanguage("ggml-large-v3-q5_0", "hi-en")).toBe("ggml-large-v3-q5_0");
  });
});

describe("languageChoice", () => {
  const m = { hasTranscript: false, stage: null, audioDeleted: false };
  it("saves before there is a transcript and asks after", () => {
    expect(languageChoice(m)).toBe("save");
    expect(languageChoice({ ...m, hasTranscript: true })).toBe("rerun");
    // the cleanup pass works on a saved transcript
    expect(languageChoice({ ...m, hasTranscript: true, stage: "polishing" })).toBe("rerun");
  });
  it("starts a run over, and never offers a run without audio", () => {
    expect(languageChoice({ ...m, stage: "waiting" })).toBe("restart");
    expect(languageChoice({ ...m, hasTranscript: true, stage: "transcribing" })).toBe("restart");
    expect(languageChoice({ hasTranscript: true, stage: null, audioDeleted: true })).toBe("fixed");
  });
});

describe("textLang", () => {
  it("marks mostly-Devanagari text only", () => {
    expect(textLang("आज हम बजट देखेंगे")).toBe("hi");
    expect(textLang("print layout option पर click करें")).toBeUndefined();
    expect(textLang("टेक्स्ट को बदलें OK")).toBe("hi");
    expect(textLang("Good morning.")).toBeUndefined();
    expect(textLang("123")).toBeUndefined();
  });
});
