# Design: transcription hardware, spoken language, captions and model size

Date: 2026-12-12. Status: built for v2.6. Section 0 lists where the build differs.
Stories: [2026-12-12-transcription-settings-user-stories.md](2026-12-12-transcription-settings-user-stories.md).
Mockup: [2026-12-12-transcription-settings-mockup.html](2026-12-12-transcription-settings-mockup.html) (open in a browser; light and dark side by side).

Everything uses the components in `frontend/src/components/ui.tsx` and the existing chip pattern in `Editor.tsx`. No new tokens or components beyond one shared language menu. Copy in quotes is exact. Values in `{braces}` are filled in.

## 0. Where the build differs

The sections below are the design as proposed, with copy updated where it changed.

| Design | Build | Why |
|---|---|---|
| Hindi + English left to the backend (10.1) | Speech is cut into pieces of at most 15 s, and each piece is written in one language | Longer pieces lost whole sentences. A switch inside one piece can still be missed |
| Offer of a smaller model (section 5) | Not built | No smaller model was shown to be as accurate |
| Captions pause "to protect the recording" (section 4) | The row says only "Captions pause when this computer is busy." | Turning captions off didn't reduce lost audio in tests. Pausing is a precaution, and late captions are useless |
| No notice for a GPU fallback (section 8) | One notice per reason when no graphics card could be used, with steps and a Settings button | The computer would otherwise stay slow without anyone knowing. A fallback within one run still has no notice |
| The CPU finishes a failed run (section 2) | The next graphics card does, then the CPU. Two failed runs in a row pause a card for up to a week | Faster, and one failure no longer turns the card off for good |
| Cards by name everywhere (section 2) | Windows only. macOS and Linux have Automatic and CPU only | Their engines can't list cards |
| Muted warnings kept or dropped (section 6) | Kept, worded as "may", and cleared once the other side is heard | It depends on the sound device |
| The chip alone carries the language (3.3) | A failed re-run also names the language it was asked for, and the next try starts from it | The chip goes back to the old transcript's language |
| Captions banner at the top (section 4) | It stays in view while captions scroll | A pause was off screen in any long recording |

## 1. What changes

| Screen | Change |
|---|---|
| Settings › Transcripts | New first row "Spoken language". Under More options, "Transcription hardware" replaces the "Use the graphics card" switch |
| Settings › Recording | New row "Live captions" |
| Note details row (under the title) | New language chip |
| Import queue | New language line above the files |
| Re-run dialog | Gains the language menu |
| Captions (`LivePane`) | Paused and off states, and a gap line |
| Notices; Models on this computer | Offer of a smaller model |
| Recording bar | Nothing. Its chips mean "is audio being recorded", and it is already full at narrow widths |

## 2. Transcription hardware

`SettingsRow` titled "Transcription hardware" with a `Select` (250 px, `max-width: 100%`), in the position of the old switch. It is part of the transcript draft, so "Save changes" saves it.

Options, in order: "Automatic", each GPU by its driver name, "CPU only". Two identical names get " 1" and " 2". List each GPU even when there is only one: choosing it skips the speed comparison.

| State | Helper | Tone | Control |
|---|---|---|---|
| Detecting | "Looking for graphics cards…" | default | Select disabled, showing the saved choice |
| Automatic, tested, GPU wins | "Using {GPU}. Speed test: graphics card {n} s, CPU {n} s." | default | "Test again" (ghost `Button`) + Select |
| Automatic, tested, CPU wins | "Using the CPU because it's faster here. Speed test: graphics card {n} s, CPU {n} s." | default | "Test again" + Select |
| Automatic, not tested | "Will use {GPU}. A short speed test runs before the next transcript." | default | Select |
| A named GPU | "Always uses {GPU}." | default | Select |
| CPU only | "Slower, but leaves the graphics card free for other apps." | default | Select |
| No GPU | "No graphics card found, so transcripts are made on the CPU." | default | none |
| Chosen GPU missing | "{GPU} isn't available. Using {what Automatic picks} until it's back." | warning | Select shows "Not found: {GPU}" |
| Ran out of memory | "The last transcript ran out of graphics memory, so the CPU finished it. Close other apps before the next one, or choose Fast quality." | warning | Select |
| Failed another way | "{GPU} couldn't finish the last transcript, so the CPU did." | warning | "Test again" + Select |

- The helper describes the choice in the menu, saved or not. An unsaved change to Automatic shows the tested line if a result exists for that GPU and model.
- The out-of-memory line clears after the next successful GPU run, or when the choice changes. Leave out "or choose Fast quality" when Quality is already Fast.
- Intel Macs keep today's "Not available on this Mac…" line, with no menu.
- "This computer" drops its GPU text, since this row now names the GPU (today it says "no NVIDIA GPU" on other cards).
- During a run that falls back, the transcript's stage detail says "Out of graphics memory. Continuing on the CPU, which takes longer." No notice afterwards: the transcript is complete.

## 3. Spoken language

### 3.1 The menu

One shared component wraps `Select`. Options, in order: "English", "Hindi + English", "Detect automatically", then an `<optgroup label="Other languages">` sorted by English name. Outside Settings, the default carries " (default)". Leave "Hindi" out of the list if it gives the same result as "Hindi + English".

| Choice | Helper |
|---|---|
| English | "Only English is written. Other languages come out wrong or missing." |
| Hindi + English | "Keeps both languages when people switch between them. Hindi is written in Devanagari. English words may appear in either script." Then, when they apply: that it runs on this computer and not Groq, uses the Balanced model, or is slow without a graphics card |
| Detect automatically | "Picks one language per stretch of speech. When people mix languages, some is missed. Hindi may come out as Urdu." |
| Another language | "Only {language} is written. Other languages come out wrong or missing." |

These are claims about output. Check each against real results before release. If Hindi + English fails the mixed recordings, don't ship the option under that name. If Hindi is always written in one script, add it: "Hindi is written in Devanagari."

### 3.2 Settings › Transcripts › Spoken language

`SettingsRow`, first in the section, `Select` at 230 px, saved with the draft. The helper has two lines: the one for the choice, then in `--text-3` "For new recordings and imports. You can change it on any meeting and run the transcript again."

Add "language hindi english spoken multilingual" to the section's search keywords, and "live captions" to Recording's.

### 3.3 The note's details row

A chip after the date chip, built like the folder chip: a styled label with a native `select` over it. Lucide `Languages` icon, the language name, a chevron. Tooltip "Spoken language". It shows in every view of a note with a meeting, for the selected recording.

| Meeting state | Chip |
|---|---|
| Recording, or recorded but not transcribed | Saves at once. No message |
| Waiting or transcribing | Opens the dialog in 3.5 if the run can be stopped and restarted safely; otherwise disabled, tooltip "You can change this when the transcript is done." |
| Transcript done | Opens the re-run dialog with the new language selected. Cancel puts the old one back |
| Audio deleted | Plain chip ("Language not known" if none was saved), no menu, tooltip "The audio was deleted, so this can't be transcribed again." |
| Made before this feature | "Language" until chosen |
| Import waiting | No chip; the import queue has the menu |
| Save failed | The old value returns, with the app's error notice: "Couldn't save the language." |

There is no choice before Record. Recording is one click, the language only matters when the transcript is made, and the chip is there the moment recording starts.

### 3.4 Import queue

A line between the header and the files: "Spoken language" in bold, the helper for the choice below it, the `Select` (210 px) on the right. One choice for the whole import, saved at once. Disabled while the import runs.

### 3.5 Re-run dialog

"Re-run transcription" and the chip open the same `Modal` (440 px), with the existing danger button order.

- Title: "Re-run transcription?"
- Field: "Spoken language", the menu, and its helper.
- Body: "The new transcript replaces this one. Your line edits and speaker names in this meeting will be lost. The recording stays as it is."
- Buttons: "Re-run transcription" (record) and "Cancel".
- During a run, the title is "Start the transcript again?", the body "The transcript in progress stops and starts over in this language.", and the button "Start again". Add the sentence about edits only if an older transcript exists.

The meeting's language changes only once the new transcript is saved.

### 3.6 Hindi text

Set `lang="hi"` on a transcript line or caption whose letters are mostly Devanagari, so screen readers pronounce it. The app's fonts have no Devanagari; the system font (Nirmala UI on Windows) fills in, so use a line height of at least 1.5 and don't clip.

## 4. Live captions

`SettingsRow` "Live captions" in Settings › Recording, after "Transcribe when I stop", with a `Switch`. Helper: "Rough text while you record. Captions pause when this computer is busy." It saves at once, like its neighbours, and applies at once.

Two choices, not three. "On" without automatic pausing would let captions cost someone their audio.

| Captions area | Text | Look |
|---|---|---|
| On | "Listening. This is a rough transcript; the full one arrives after you stop." | as today |
| Paused | Bold: "Captions paused: this computer is busy." Regular, on the next line: "You're still recording. The full transcript will cover everything." | `--surface-2`, no wave |
| Resumed | Back to "Listening", and a centred line in the captions: "No captions from {m:ss} to {m:ss}" | hairlines each side |
| Off | Bold: "Live captions are off." Regular, on the next line: "The full transcript arrives after you stop." | `--surface-2`, no wave, no badge |
| Unavailable | the backend's message, as today | as today |

- Today, a recording with captions turned off says "Listening" for ever, because the backend sends no status. The off state fixes that.
- If "Transcribe when I stop" is off, end the sentences with "when you transcribe it" instead of "after you stop".
- "You're still recording" is true only while audio is arriving. If the audio is also in trouble, the recording bar says so, and this banner drops that sentence.
- Paused background work keeps its current "Waiting to transcribe (recording comes first)…" line.

## 5. Smaller speech models

Not built (section 0). Kept for when a smaller model proves as accurate.

After an upgrade the old model keeps working. Nothing downloads by itself. If a smaller model matched the old one in our tests and the swap frees at least 500 MB, show one `Notice` (neutral, `HardDrive` icon, the lowest priority, next to "Recordings compressed"), never during a recording or transcription:

- Title: "A smaller speech model is available"
- Body: "It frees {saved} and was just as accurate in our tests. The download is {size}. Your current model keeps working until the new one is ready, then it's removed."
- Buttons: "Download and replace" (soft), "Not now" (ghost). Either one ends the notice for good.

The click approves the later deletion, so there is no second question. The row in "Models on this computer" shows the same offer for as long as it applies: detail "{size} on disk · a {new size} version can replace it", button "Replace" (outline). Smaller savings appear only there.

| Row state | Detail |
|---|---|
| Downloading | "Downloading the smaller version. The old one keeps working until it's ready." + `ProgressBar` and % |
| Ready, not yet used | "The old version is removed after your next transcript." |
| Done | `role="status"` message: "Freed {saved}." |
| Failed | "Couldn't download the smaller version. Your current model still works." + "Replace" |
| Not enough space | "Needs {size} free to download first." Button disabled |

If an accuracy match isn't proven, make no offer. If a new engine can't read the old file, the new model downloads on first use as today, and the old file becomes "not in use" under the existing "Free up" button.

## 6. Computer audio

If capture no longer depends on volume, stop sending the "muted" and "volume is at 0%" warnings; there is nothing to fix. No setting and no announcement. If capture falls back to the old method, send the existing sentences unchanged, because `classifyWarning` matches their words.

## 7. Keyboard and screen readers (WCAG 2.2 AA)

- Every menu is a native `select`: arrows, type to find, Enter, Esc. The accessible name is the row title; the chip's is "Spoken language".
- Give each helper an id and point the control's `aria-describedby` at it. `SettingsRow` doesn't do this today, so pass the helper as a `<span id>`. (1.3.1)
- Put `role="status"` on the two helpers that change with the choice, language and hardware. (4.1.3)
- The chip needs a visible ring: `:focus-within` with `--focus-ring`. The folder chip it copies has none. (2.4.7)
- The chip opens a dialog only on a finished transcript, when a new value is chosen. On Windows, arrow keys change a closed `select` at once, so open the dialog on blur, Enter or a click on an option, not on each arrow press. (3.2.2)
- The dialog takes focus on the menu, traps it, closes on Esc, and returns focus to the chip or button that opened it.
- The captions banner text is `role="status"`. It speaks when it changes to paused or back, at most once in 30 seconds. Captions themselves are not announced.
- State is always in words, never only in colour. The wave stops for `prefers-reduced-motion`.
- Controls are at least 24 px high, or spaced to match (the 22 px `Switch`). At 200% zoom, rows wrap the control below the text. (2.5.8, 1.4.10)

## 8. Don't build

- A three-way captions control, or a performance mode.
- A language choice before Record, in the recording bar, or in first-run setup.
- A menu of several languages to combine, or a language per speaker or per imported file.
- Automatic warnings like "this may be the wrong language".
- Remembering a language per calendar series. Useful, but only once people use the chip.
- Graphics memory readings, device numbers, or a GPU choice for captions.
- A notice for paused captions, a GPU fallback, or a finished model swap.
- A volume or "capture at full level" setting.

## 9. Review as a skeptical user

| Objection | Change made |
|---|---|
| "What's the difference between On and Automatic for captions?" | One switch; pausing always works |
| "I chose the wrong language. Now what?" | The Settings row says how to fix it, and the chip leads to the re-run |
| "Hindi + English: both are written down" told me nothing | Reworded to say when to use it |
| "Free up 510 MB" for a 570 MB download sounds like a trick, or a cleaner app | The title says what it is; both sizes and accuracy are stated; small savings stay in Settings |
| "Captions stopped. Am I still recording?" | The paused banner states the cause in bold and answers this on its own line; the gap is marked |
| "The language row is the longest text in Settings" | Its second line is shorter |
| "(not found)" was cut off after a long GPU name | "Not found:" comes first |
| The out-of-memory text was three sentences of diagnosis | What happened, then what to do |

## 10. Questions for the backend

1. Does any setup keep both languages on mixed Hindi and English recordings? Which model and language flag, and in which script does each language come out? Is plain Hindi different?
2. Does it work with Groq, with Fast quality, with a hand-picked model, and with the English-only engine? Which ones must be skipped or changed for that meeting?
3. Is the known failure on Hindi word timings (invalid UTF-8) fixed?
4. Can GPUs be listed with a stable id, a name, and dedicated or built-in, without starting a transcription? How long does it take?
5. Can running out of memory be told apart from other GPU errors? Today any failure pins the computer to the CPU.
6. Does the speed test result record which GPU it ran on? Old results may come from the built-in chip.
7. Where is the meeting language saved, and does the portable manifest carry it?
8. Can a recording's transcription be stopped and restarted, as an import's can?
9. Can captions follow the meeting language? Today they always detect it, with the small model.
10. Can captions be turned on and off mid-recording, and can the status report `paused` and `off`, with the start and end of each gap?
11. Which models have smaller versions, at what sizes, and is accuracy equal in Hindi as well as English?
12. Does full-level capture work while muted on every output device, and can we tell when it has fallen back?
