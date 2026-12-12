# User stories: transcription settings

Date: 2026-12-12. Status: built for v2.6, except where a story says otherwise (reviewed against the build on 2026-12-12).
Design: [2026-12-12-transcription-settings-design.md](2026-12-12-transcription-settings-design.md).

"Default language" is the Settings value. "Meeting language" is the value saved with one meeting.

## 1. Transcription hardware

**1.1 Automatic choice.** As a laptop user with two graphics chips, I want the app to pick the faster one, so that transcripts finish sooner without my help.

**Shipped.** On Windows. macOS and Linux offer Automatic and CPU only, and don't name the card. With two cards, each is timed against the CPU and the fastest wins; the dedicated one is first in line until then.

- Given a built-in and a dedicated GPU, Automatic resolves to the dedicated one, whatever order the driver lists them in.
- Settings names the hardware Automatic uses now: a GPU by name, or the CPU.
- If the speed test shows the CPU is faster, Automatic uses the CPU and Settings says why, with both times.
- A speed test belongs to the GPU and model it ran on. If either changes, the old result is not shown or used.

**1.2 My own choice.** As a technical user, I want to choose a GPU by name or CPU only, so that another app can have the other one.

**Shipped.** On Windows; on macOS and Linux the menu has no cards by name.

- The menu lists Automatic, each GPU found, then CPU only.
- The next transcription uses the saved choice. A running one is not interrupted.
- A choice of a named GPU skips the speed comparison.
- After an upgrade, "Use the graphics card" on becomes Automatic and off becomes CPU only.

**1.3 When the hardware fails.** As a user, I want the transcript to finish anyway, so that I never lose a meeting to a driver or memory problem.

**Shipped, with changes.** The next card in line finishes the recording before the CPU does. A card that fails two runs in a row is paused for up to a week. When no card could be used, a notice says why, once per reason, with a button to Settings.

- If the chosen GPU is missing, the next transcription uses what Automatic would pick. The choice stays saved and is used again when the GPU returns.
- If the GPU runs out of memory, the same run continues on the CPU, the progress line says so, and parts already done are kept.
- Running out of memory once does not switch later meetings to the CPU for good.
- With no GPU, the row says so and shows no menu.

Edge cases: two GPUs with the same name; a GPU unplugged or a laptop undocked mid-run; a driver update that renames a GPU; detection that fails or takes over 5 seconds (the saved choice stays, the menu is disabled); Intel Macs.

## 2. Spoken language

**2.1 A default.** As someone whose meetings are mostly in one language or mix, I want to set it once, so that new transcripts start right.

**Changed.** A meeting without its own choice follows the default until it is transcribed, so changing the default also changes a meeting still waiting. Finished transcripts never change.

- New recordings and imports copy the default when they start.
- Changing the default changes no existing meeting.
- A new install and an upgrade both keep English, unless a language was already saved.

**2.2 A choice for one meeting.** As someone who mixes Hindi and English in some meetings, I want to set the language on that meeting, so that I don't have to change Settings back and forth.

**Shipped, with changes.** Captions follow a single language chosen for the meeting. With Hindi + English they detect the language, get much of the Hindi wrong, and say so.

- The language can be changed while recording, with no gap in the audio.
- The value at Stop applies to the whole transcript, including speech from before the change. Captions follow from their next passage.
- The language can be set on an import before it starts. It applies to every file in that import.
- The choice survives a restart, and a move of the library to another computer.

**2.3 Fix a wrong choice.** As a user who sees a bad transcript, I want to choose the right language and run it again, so that the meeting isn't lost.

**Shipped.** After a failed re-run the chip shows the old transcript's language. The failure line names the language that was asked for, and trying again opens the dialog with it selected. After a restart, or after opening another note, the app no longer names it and the dialog starts from the old transcript's language.

- Choosing another language on a finished transcript opens the re-run dialog with that language selected.
- Cancel changes nothing: the meeting keeps its language and transcript.
- The old transcript stays until the new one is saved. If the run fails, the old one stays and the meeting keeps its old language.
- The dialog says that line edits and speaker names will be lost.
- If the recording's audio was deleted, the language is shown but can't be changed.

**2.4 Know what I'm choosing.** As a user, I want to know what each option does to my transcript, so that I choose well the first time.

**Shipped.** Hindi + English kept both languages on the test recordings, which are read speech of two to five minutes. A real meeting in Hindi hasn't been tested. Plain "Hindi" isn't offered: it is the same mode.

- Every place that offers the choice outside the note's details row shows one line about the selected option.
- "Hindi + English" ships only if it keeps both languages on the mixed-language test recordings.
- A transcript with Hindi text saves, displays, searches and exports without errors.

Edge cases: a meeting made before this feature (no saved language); several recordings on one note (the choice belongs to the selected one); a model that supports only English; Groq; Keep local; a third language in a Hindi + English meeting; silence in a "Detect automatically" meeting.

## 3. Captions and a busy computer

**3.1 Protect the recording.** As someone in a call, I want the app to give up its own extra work first, so that no audio is lost.

**Changed.** Captions pause when audio is already being lost, or when the processor stays busy for 10 seconds, so a small loss can come first. In tests, turning captions off didn't reduce lost audio: the pause is a precaution, and it spares people captions that come minutes late. Captions stay paused for at least 30 seconds, and longer after each further pause.

- Under load, captions and background work pause before audio is lost.
- Pausing needs no setting and can't be turned off.
- Captions resume by themselves. They don't switch state more than once in 30 seconds.

**3.2 Know why captions stopped.** As someone reading captions, I want to be told when they pause, so that I don't think recording stopped.

**Shipped.** The banner stays in view while captions scroll.

- The captions area says that captions are paused, that recording continues, and that the full transcript will be complete.
- After captions resume, a line marks the time that has none.
- The recording bar shows no warning for paused captions.

**3.3 Turn captions off.** As someone with a slow computer, I want to turn captions off, so that nothing runs during a call.

**Shipped.**

- Off stops captions at once, even mid-recording, and the captions area says they're off.
- On takes effect at once, starting from that moment.
- With captions off, "Models on this computer" no longer counts the captions model as used for captions.

Edge cases: captions pause and the recording stops before they resume; the captions model is missing or fails (the existing "unavailable" message stays); recording paused by the user while captions are paused.

## 4. Smaller speech models

**4.1 An offer, not a surprise.** As a user short on disk space, I want to swap to a smaller model when it's as good, so that I get space back safely.

**Not shipped.** No smaller model was shown to be as accurate, so there is no offer. "Models on this computer" keeps its existing "Free up" button.

- Nothing large is downloaded or deleted after an upgrade until I ask.
- The offer shows the space freed and the download size.
- It appears only if the new model matched the old one on accuracy and the swap frees at least 500 MB.
- It never appears during a recording or a transcription. "Not now" hides the notice for good; Settings keeps the option.
- The old file is deleted only after the new one is downloaded, checked and used successfully.
- If the download fails or is cancelled, the old model keeps working.

Edge cases: too little space for both files at once; offline; the app closes mid-swap; the old file is a link or was put there by the user (never deleted); the user picked that exact model by hand.

## 5. Computer audio at any volume

**5.1 Muted speakers.** As someone who mutes their speakers, I want the other side recorded anyway, so that I don't have to change my volume.

**Changed.** Capture still works the same way. Many outputs record at full level while muted, but some may not, so the warning now says the other side may record as silence, and it goes away once their audio is heard.

- If capture doesn't depend on volume, muting or 0% shows no warning and the audio is recorded at full level.
- If capture falls back to the old method, the existing warnings show with their existing wording.

Edge cases: the output device changes mid-call; capture falls back mid-recording.
