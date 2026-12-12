import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api } from "../api";
import { textLang } from "../languageModel";
import { HINDI_ENGLISH } from "../settingsModel";
import type { LiveGap, LiveStatus } from "../types";
import { Badge } from "./ui";
import { fmtElapsed } from "./RecordingBar";

interface LiveSegment {
  meeting_id: string;
  channel: "you" | "them";
  text: string;
  start_ms: number;
}

/** The banner's words. Captions pause when the computer is busy, so the first
 *  thing a pause must answer is "am I still recording?" — unless the audio is
 *  in trouble too, which the recording bar says. */
export function bannerText(
  status: LiveStatus | null,
  { audioTrouble, autoTranscribe }: { audioTrouble: boolean; autoTranscribe: boolean },
): { title: string | null; text: string } {
  const when = autoTranscribe ? "after you stop" : "when you transcribe it";
  switch (status?.state) {
    case "unavailable":
      return { title: null, text: status.detail };
    case "off":
      return { title: "Live captions are off.", text: `The full transcript arrives ${when}.` };
    case "paused":
      return {
        title: "Captions paused: this computer is busy.",
        // (not "everything" when some of the audio is gone)
        text: audioTrouble
          ? "The full transcript will have everything that was recorded."
          : "You're still recording. The full transcript will cover everything.",
      };
    default:
      return {
        title: null,
        text: `Listening. This is a rough transcript; the full one arrives ${when}.`,
      };
  }
}

/** Live partial transcript while a recording runs (beta): channel-level
 *  attribution only — the full diarized transcript replaces this after Stop.
 *  Rendered inside the Transcript view as the design's "Listening" banner. */
export default function LivePane({
  meetingId,
  audioTrouble = false,
  language = null,
}: {
  meetingId: string;
  /** The recording bar is warning about the audio itself. */
  audioTrouble?: boolean;
  /** What the meeting will be transcribed in, once known. */
  language?: string | null;
}) {
  const [segments, setSegments] = useState<LiveSegment[]>([]);
  const [gaps, setGaps] = useState<LiveGap[]>([]);
  const [status, setStatus] = useState<LiveStatus | null>(null);
  const [autoTranscribe, setAutoTranscribe] = useState(true);
  const scrollRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    setSegments([]);
    setGaps([]);
    setStatus(null);
    const unSeg = listen<LiveSegment>("live:segment", (e) => {
      if (e.payload.meeting_id !== meetingId) return;
      setSegments((prev) =>
        [...prev, e.payload].sort((a, b) => a.start_ms - b.start_ms).slice(-200),
      );
    });
    const unStatus = listen<LiveStatus>("live:status", (e) => {
      if (e.payload.meeting_id !== meetingId) return;
      setStatus(e.payload);
    });
    const unGap = listen<LiveGap>("live:gap", (e) => {
      if (e.payload.meeting_id !== meetingId) return;
      setGaps((prev) => [...prev, e.payload]);
    });
    api
      .getAsrSettings()
      .then((s) => setAutoTranscribe(s.auto_transcribe))
      .catch(() => {});
    // Catch up on a status emitted before this pane mounted (the live loop
    // can fail within the first second of a recording, ahead of the poll
    // that mounts this pane) — events alone would leave "Listening…" up
    // forever. Late events still win via the listener above.
    api
      .liveStatus(meetingId)
      .then((s) => {
        if (s && s.meeting_id === meetingId) {
          setStatus((prev) => prev ?? s);
        }
      })
      .catch(() => {});
    return () => {
      void unSeg.then((f) => f());
      void unStatus.then((f) => f());
      void unGap.then((f) => f());
    };
  }, [meetingId]);

  useEffect(() => {
    scrollRef.current?.lastElementChild?.scrollIntoView({ behavior: "smooth", block: "nearest" });
  }, [segments, gaps]);

  const stopped = status?.state === "paused" || status?.state === "off";
  const listening = !stopped && status?.state !== "unavailable";
  const banner = bannerText(status, { audioTrouble, autoTranscribe });
  // what was said, with the stretches that got no captions in their place
  const lines = [
    ...segments.map((s) => ({ at: s.start_ms, segment: s, gap: null })),
    ...gaps.map((g) => ({ at: g.start_ms, segment: null, gap: g })),
  ].sort((a, b) => a.at - b.at);

  return (
    <div className="print:hidden">
      {/* Listening banner — primary-soft with a small violet waveform + beta
          badge; plain while captions are paused or off. Sticky: the captions
          scroll to the newest, and a pause must still be seen. */}
      <div
        className="sticky top-0 z-10 mb-4 flex items-center gap-3 rounded-lg border px-3.5 py-3"
        style={
          stopped
            ? { background: "var(--surface-2)", borderColor: "var(--line)" }
            : { background: "var(--primary-soft)", borderColor: "var(--primary-border)" }
        }
      >
        {!stopped && (
          <span className="inline-flex h-4 items-end gap-[3px]" aria-hidden="true">
            {[0, 1, 2, 3].map((i) => (
              <span
                key={i}
                className="w-[3px] rounded-full"
                style={{
                  height: 16,
                  background: "var(--primary)",
                  transformOrigin: "bottom",
                  transform: "scaleY(.32)",
                  animation: `fly-wave .9s ease-in-out ${i * 0.12}s infinite`,
                }}
              />
            ))}
          </span>
        )}
        <div
          role="status"
          className={`flex-1 text-[12.5px] ${stopped ? "" : "font-semibold"}`}
          style={{ color: stopped ? "var(--text-2)" : "var(--primary-soft-text)" }}
        >
          {banner.title && (
            <div className="font-semibold" style={{ color: "var(--text)" }}>
              {banner.title}
            </div>
          )}
          <div>{banner.text}</div>
          {language === HINDI_ENGLISH && !stopped && status?.state !== "unavailable" && (
            <div className="mt-0.5 font-normal">
              Live captions get much of the Hindi wrong. The full transcript uses a better model.
            </div>
          )}
        </div>
        {status?.state !== "off" && (
          <Badge tone="primary" uppercase>
            beta
          </Badge>
        )}
      </div>

      {/* Live segments — channel-level bubbles; the newest stops above the dock */}
      <div ref={scrollRef} className="[&>*]:scroll-mb-32">
        {lines.length === 0 && listening && (
          <div
            className="flex items-center gap-2 py-2 text-[13px]"
            style={{ color: "var(--primary-soft-text)" }}
          >
            <span
              className="h-2 w-2 rounded-full"
              style={{
                background: "var(--primary)",
                animation: "fly-pulse-dot 1.2s ease infinite",
              }}
            />
            Listening — first passage lands after ~15 s of speech.
          </div>
        )}
        {lines.map(({ segment: s, gap }, i) => {
          if (!s) {
            return (
              <div
                key={`gap-${gap.start_ms}`}
                className="mb-3.5 flex items-center gap-3 text-[12px]"
                style={{ color: "var(--text-3)" }}
              >
                <span className="h-px flex-1" style={{ background: "var(--line)" }} />
                No captions from {fmtElapsed(gap.start_ms)} to {fmtElapsed(gap.end_ms)}
                <span className="h-px flex-1" style={{ background: "var(--line)" }} />
              </div>
            );
          }
          const self = s.channel === "you";
          return (
            <div
              key={`${s.start_ms}-${i}`}
              className={`mb-3.5 flex ${self ? "justify-end" : "justify-start"}`}
              style={{ animation: "fly-fade-up .3s ease both" }}
            >
              <div className="min-w-0 max-w-[86%]">
                <div
                  className={`mb-1 flex items-center gap-1.5 text-[11px] font-semibold ${self ? "justify-end" : ""}`}
                  // toward the text colour, so it reads on the dark theme too
                  style={{
                    color: `color-mix(in srgb, var(${self ? "--spk-self" : "--spk-teal"}) 60%, var(--text))`,
                  }}
                >
                  {self ? "You" : "Them"}
                  <span
                    className="font-mono text-[10px] font-normal"
                    style={{ color: "var(--text-3)" }}
                  >
                    {fmtElapsed(s.start_ms)}
                  </span>
                </div>
                <div
                  className="rounded-xl border px-3 py-1.5 text-[13.5px] leading-normal"
                  lang={textLang(s.text)}
                  style={{
                    borderColor: "var(--line)",
                    color: "var(--text)",
                    background: self ? "var(--primary-soft)" : "var(--surface-2)",
                  }}
                >
                  {s.text}
                </div>
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
