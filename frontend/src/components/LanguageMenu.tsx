import { useEffect, useId, useRef, useState } from "react";
import type { CSSProperties, Ref } from "react";
import { ChevronDown, Languages } from "lucide-react";
import { api } from "../api";
import {
  languageHelper,
  languageLabel,
  languageMenu,
  languageNote,
  LANGUAGE_CHANGED,
  type LanguageChoice,
  type LanguageContext,
} from "../languageModel";
import type { AsrSettings, LanguageOption } from "../types";
import { Button, Modal, Select } from "./ui";

/* The spoken-language menu and the places that use it outside Settings: the
   note's chip, the import queue's line and the re-run dialog. */

/** What the menus need, from the saved settings. */
export interface LanguageInfo extends LanguageContext {
  options: LanguageOption[];
  /** The default in Settings. */
  fallback: string;
}

export const languageInfo = (s: AsrSettings): LanguageInfo => ({
  options: s.language.options,
  fallback: s.language.value,
  tier: s.tier,
  use_groq: s.use_groq,
  max_quality: s.max_quality,
  model_id: s.model_id,
  gpu_expected: s.gpu_expected,
});

/** The options of a language menu, for any `select`. */
function LanguageOptions({
  options,
  value,
  fallback,
}: {
  options: LanguageOption[];
  value: string;
  /** Marked "(default)" when given. */
  fallback?: string;
}) {
  const { first, others } = languageMenu(options, value);
  const one = (o: LanguageOption) => (
    <option key={o.value} value={o.value}>
      {o.value === fallback ? `${o.label} (default)` : o.label}
    </option>
  );
  return (
    <>
      {first.map(one)}
      <optgroup label="Other languages">{others.map(one)}</optgroup>
    </>
  );
}

export function LanguageSelect({
  options,
  value,
  fallback,
  onChange,
  style,
  ...rest
}: {
  options: LanguageOption[];
  value: string;
  fallback?: string;
  onChange: (value: string) => void;
  style?: CSSProperties;
  disabled?: boolean;
  id?: string;
  "aria-label"?: string;
  "aria-describedby"?: string;
  "data-autofocus"?: boolean;
}) {
  return (
    <Select value={value} onChange={(e) => onChange(e.target.value)} style={style} {...rest}>
      <LanguageOptions options={options} value={value} fallback={fallback} />
    </Select>
  );
}

/** What the choice does, said again when it changes. Point the menu's
 *  `aria-describedby` at `id`. */
export function LanguageHelper({
  id,
  value,
  options,
  settings,
}: {
  id: string;
  value: string;
  options: LanguageOption[];
  settings: LanguageContext | null;
}) {
  const note = languageNote(value, settings);
  return (
    <span id={id} role="status">
      {languageHelper(value, languageLabel(options, value))}
      {note && <span className="mt-1 block">{note}</span>}
    </span>
  );
}

/** The open meeting's language. `saved` is null while it follows the default
 *  (or was transcribed before meetings had one). `reload` changes whenever a
 *  run may have set it. */
export function useMeetingLanguage(meetingId: string | null, reload: unknown, running = false) {
  const [info, setInfo] = useState<LanguageInfo | null>(null);
  const [loaded, setLoaded] = useState<{ id: string; language: string | null } | null>(null);
  useEffect(() => {
    if (!meetingId) return;
    let live = true;
    const load = () =>
      void Promise.all([api.getAsrSettings(), api.getMeetingLanguage(meetingId)])
        .then(([s, language]) => {
          if (!live) return;
          setInfo(languageInfo(s));
          setLoaded({ id: meetingId, language });
        })
        .catch(console.error);
    load();
    window.addEventListener(LANGUAGE_CHANGED, load);
    return () => {
      live = false;
      window.removeEventListener(LANGUAGE_CHANGED, load);
    };
  }, [meetingId, reload, running]);

  // never another meeting's, while this one's loads
  if (!info || !loaded || loaded.id !== meetingId) return null;
  const saved = loaded.language;
  /** Save a choice; the old one comes back if that fails. */
  const save = async (language: string) => {
    const show = (l: string | null) =>
      setLoaded((c) => (c?.id === loaded.id ? { ...c, language: l } : c));
    show(language);
    try {
      await api.setMeetingLanguage(loaded.id, language);
    } catch (e) {
      show(saved);
      throw e;
    }
  };
  return { info, saved, save };
}

/** The spoken language in a note's details row: a label with a native select
 *  over it, like the folder chip. */
export function LanguageChip({
  className,
  info,
  saved,
  hasTranscript,
  choice,
  onPick,
  menuRef,
}: {
  className: string;
  info: LanguageInfo;
  saved: string | null;
  hasTranscript: boolean;
  choice: LanguageChoice;
  /** Picked by hand, and not what it was. */
  onPick: (value: string) => void;
  menuRef?: Ref<HTMLSelectElement>;
}) {
  // A transcript from before meetings had a language: nobody knows which.
  const shown = saved ?? (hasTranscript ? null : info.fallback);
  // On a finished transcript a choice opens a dialog. Arrow keys change a
  // closed select on every press, so what they reach is held here until Enter
  // or leaving the chip.
  const [held, setHeld] = useState<string | null>(null);
  const lastKey = useRef<string | null>(null);
  const asks = choice === "rerun" || choice === "restart";
  const pick = (value: string | null) => {
    setHeld(null);
    if (value && value !== shown) onPick(value);
  };
  const value = held ?? shown ?? "";
  const label = value
    ? languageLabel(info.options, value)
    : choice === "fixed"
      ? "Language not known"
      : "Language";
  const face = (
    <>
      <Languages size={13} strokeWidth={1.75} style={{ color: "var(--text-3)" }} /> {label}
    </>
  );
  if (choice === "fixed") {
    return (
      <span
        className={className}
        title="The audio was deleted, so this can't be transcribed again."
        data-testid="language-chip"
      >
        {face}
        <span className="sr-only">
          (spoken language; the audio was deleted, so it can&apos;t be changed)
        </span>
      </span>
    );
  }
  return (
    <span
      className={`${className} relative cursor-pointer !p-0 focus-within:[box-shadow:var(--focus-ring)] hover:bg-surface-3`}
      title="Spoken language"
      data-testid="language-chip"
    >
      <span className="pointer-events-none inline-flex items-center gap-1.5 py-1 pl-2.5 pr-7">
        {face}
      </span>
      <ChevronDown
        size={12}
        strokeWidth={1.75}
        className="pointer-events-none absolute right-2 top-1/2 -translate-y-1/2"
        style={{ color: "var(--text-3)" }}
      />
      <select
        ref={menuRef}
        value={value}
        aria-label="Spoken language"
        onMouseDown={() => (lastKey.current = null)}
        onKeyDown={(e) => {
          lastKey.current = e.key;
          if (e.key === "Enter" && held) {
            e.preventDefault();
            pick(held);
          } else if (e.key === "Escape" && held) {
            e.stopPropagation();
            setHeld(null);
          }
        }}
        onBlur={() => pick(held)}
        onChange={(e) => {
          const byArrow = lastKey.current !== null && lastKey.current !== "Enter";
          if (asks && byArrow) setHeld(e.target.value);
          else pick(e.target.value);
        }}
        className="absolute inset-0 h-full w-full cursor-pointer border-0 opacity-0"
      >
        {!value && (
          <option value="" disabled>
            Not known
          </option>
        )}
        <LanguageOptions options={info.options} value={value} fallback={info.fallback} />
      </select>
    </span>
  );
}

/** The import queue's line: one language for every file in it. */
export function ImportLanguageRow({
  meetingId,
  disabled,
  onError,
}: {
  meetingId: string;
  disabled: boolean;
  onError?: (message: string) => void;
}) {
  const language = useMeetingLanguage(meetingId, disabled);
  const helperId = useId();
  if (!language) return null;
  const { info, saved, save } = language;
  const value = saved ?? info.fallback;
  return (
    <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 border-b border-line px-4 py-3">
      <div className="min-w-0 flex-1 basis-[260px]">
        <div className="text-[13px] font-bold text-text">Spoken language</div>
        <div className="mt-0.5 text-[12px] leading-normal text-text-3">
          <LanguageHelper id={helperId} value={value} options={info.options} settings={info} />
        </div>
      </div>
      <LanguageSelect
        aria-label="Spoken language"
        aria-describedby={helperId}
        style={{ width: 210, maxWidth: "100%" }}
        options={info.options}
        fallback={info.fallback}
        value={value}
        disabled={disabled}
        onChange={(v) => void save(v).catch(() => onError?.(LANGUAGE_NOT_SAVED))}
      />
    </div>
  );
}

export const LANGUAGE_NOT_SAVED = "Couldn't save the language.";

/** Asks before transcribing again: in which language, and what is lost. */
export function RerunDialog({
  info,
  initial,
  restart,
  replacesTranscript,
  onConfirm,
  onClose,
}: {
  info: LanguageInfo;
  initial: string;
  /** A run is waiting or going, and starts over. */
  restart: boolean;
  replacesTranscript: boolean;
  onConfirm: (language: string) => void;
  onClose: () => void;
}) {
  const [value, setValue] = useState(initial);
  const selectId = useId();
  const helperId = useId();
  const bodyId = useId();
  const lost = "Your line edits and speaker names in this meeting will be lost.";
  return (
    <Modal
      onClose={onClose}
      title={restart ? "Start the transcript again?" : "Re-run transcription?"}
      width={440}
      aria-describedby={bodyId}
      data-testid="rerun-dialog"
      footer={
        <>
          <Button variant="record" size="sm" className="mr-auto" onClick={() => onConfirm(value)}>
            {restart ? "Start again" : "Re-run transcription"}
          </Button>
          <Button variant="outline" size="sm" onClick={onClose}>
            Cancel
          </Button>
        </>
      }
    >
      <label htmlFor={selectId} className="mb-1.5 block text-[13px] font-semibold text-text">
        Spoken language
      </label>
      <LanguageSelect
        id={selectId}
        data-autofocus
        aria-describedby={helperId}
        style={{ width: "100%" }}
        options={info.options}
        fallback={info.fallback}
        value={value}
        onChange={setValue}
      />
      <p className="mt-1.5 text-[12.5px] leading-normal text-text-3">
        <LanguageHelper id={helperId} value={value} options={info.options} settings={info} />
      </p>
      <p id={bodyId} className="mt-3.5 text-[13.5px] leading-[1.55] text-text-2">
        {restart
          ? `The transcript in progress stops and starts over in this language.${replacesTranscript ? ` ${lost}` : ""}`
          : `The new transcript replaces this one. ${lost} The recording stays as it is.`}
      </p>
    </Modal>
  );
}
