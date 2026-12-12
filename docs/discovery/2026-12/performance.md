# Faster transcripts, and a recording that comes first

Date: 2026-12-12. Base: v2.5.2 plus the dependency updates of that week.

## How this was measured

- Laptop: i7-12700H (6 P-cores, 8 E-cores, 20 threads), 32 GB, RTX 3050 4 GB, plugged in. Windows 11.
- **The machine was shared.** Other builds ran during most measurements, and the processor was throttled to about two thirds of its rated speed at times. Compare numbers within a table, not across tables.
- Clip: AMI ES2004a headset mix (17.5 min, CC BY 4.0) as the other participants, 5 min of AMI IS1009a as the microphone. Small model (`ggml-small-q5_1`) on the RTX 3050.

## 1. Recording first

**Claim.** A recording only stops new work from starting. Work already running carries on through it, and a local AI pass runs beside the next meeting's transcription.

**Check.** True in code: the scheduler asked "is a recording active?" only before starting a transcription or an AI pass, and the two have separate workers.

**Decision.** Built. Transcription stops after the batch in hand, speaker detection's sidecar finishes at idle priority, a local AI pass goes back in the queue. All resume from what was finished. Cloud work goes on.

Capture under load, 120 s each, alternating. "Before" lets a CPU transcription and back-to-back local model requests run through the recording. "After" applies the new rule. Other builds ran throughout, so the processor was near full in every run.

| Run | Microphone lost | Other side lost | Gaps over 10 ms | Processor (avg) |
|---|---|---|---|---|
| Before 1 | 539 ms | 70 ms | 5 | 95% |
| After 1 | 159 ms | 97 ms | 3 | 88% |
| Before 2 | 60 ms | 35 ms | 3 | 99% |
| After 2 | 0 | 0 | 0 | 96% |

In total 704 ms lost before and 256 ms after. Two rounds with this much spread point the right way but don't prove a size. The remaining loss is upstream: the app's own buffers never overflowed in any run, and the gaps were already there when Windows handed the audio over. That is where a full processor hurts, and the app can only reduce its own share of the load.

One limit showed up: with the processor full, the CPU decoder never finished its batch in hand within the 120 s, so it spent the whole recording at idle priority rather than stopped. A batch is at most 2 minutes of speech, but on a slow or full machine that can take much longer than 2 minutes.

In the running app (debug build, scratch data folder, driven through its own commands), a recording was started in the middle of a transcription and stopped 52 s later:

- The batch in hand finished after 29 s. The meeting's status became "Waiting for the recording to finish", and the speaker detection process went to idle priority.
- Transcription resumed as soon as the recording stopped. The transcript equals an undisturbed run's.
- A recording during the AI cleanup put it back in the queue, and it started again within 9 s of Stop.

## 2. Speaker detection beside transcription, and a quick Stop

**Claim.** Speaker detection needs only the audio, so it can run while a GPU or the cloud transcribes; 50-70% less time.

**Check.** The dependency claim is true. The gain is smaller, 14-29% in two rounds:

| Round | One after the other | Side by side | Change | Processor load |
|---|---|---|---|---|
| 1 | 255 s | 219 s | -14% | 54% / 60% |
| 2 | 388 s | 276 s | -29% | 63% / 81% |

In round 1 transcription took 78 s alone and 129 s beside speaker detection, and speaker detection 177 s alone and 219 s beside it. Both want the processor, also when the decoder is on the GPU. Memory of the app and its sidecars peaked at 0.6 GB instead of 0.4 GB.

Saved transcripts (text, words, times, speakers) were byte-identical in all runs, random ids aside.

The merged version was timed again against the serial one: 222 s against 291 s and 273 s, with nothing else seen running at the start or end of the 222 s run. Two more runs took 605 s and 1,188 s while other jobs used the same graphics card and the processor. There is no serial run under that load, so whether running side by side makes a busy machine worse is open.

**Decision.** Built, for runs that start on a GPU or in the cloud. On the CPU the two stay one after the other.

**Claim.** The two mixes written at Stop are never read. **Half true.** With two channels the transcription reads neither. The player does read the listening mix until compression deletes it, and a mic-only recording is transcribed from its mixdown. **Decision.** Two-channel recordings no longer get either; the player builds its mix on Play, as it already did for compressed recordings. Mic-only recordings are unchanged.

In the app, Stop took 0.3 s after a 52 s recording. How long the old Stop took on a long meeting was not measured.

## 3. Gentle background

| Claim | Check | Decision |
|---|---|---|
| Managed Ollama and the import's ffmpeg run at normal priority | True | Below normal now |
| The speaker refinement runs at normal priority inside the app | True | Own threads, below normal |
| ONNX Runtime's spinning threads burn processor time here | **False.** 8 threads, 600 pieces: 69.9 s of processor time spinning, 67.7 s not (second round 66.9 s and 69.6 s) | Not changed |
| Fewer ONNX threads | 8 threads 19.6 s and 23.2 s, 1 thread 25.2 s both times: one piece is too little work to share out | Several small sessions instead, below |
| Fewer sidecar threads everywhere | Not measured for the CPU decoder or speaker detection | Not changed |
| Efficiency mode for all sidecars | Not measured. By design it trades speed for power, also on an idle machine | Only while a recording runs |
| A hard processor cap | Would slow an idle machine by design | Rejected |

Embedding 600 pieces of 1.44 s, same machine and minute:

| Setup | Time | Processor time | Result |
|---|---|---|---|
| 1 session, 8 threads (before) | 46.2 s | 144 s | - |
| 4 sessions, 2 threads each | 16.2 s | 101 s | identical bits |
| 4 sessions, 1 thread each | 29.1 s | 80 s | differs by 5e-5 |

Two threads per session, not one, because one gives different last digits.

The Vulkan decoder's own thread count made no difference (110 s of audio, three rounds: 8 threads 7.2 / 8.1 / 11.0 s, 4 threads 7.0 / 7.8 / 8.7 s, 2 threads 7.2 / 8.4 / 10.2 s, same output). Not changed (see below).

The decoder's thread count stays at 8: later runs with a full processor contradicted each other (8 threads the slowest in one, the fastest in the next), because the graphics card was shared.

Ollama needed a second look. Started below normal, its server stayed there, but the process that runs the model came up **above** normal: Ollama asks for that itself. A Windows job object with a priority class holds it at below normal, checked with a real Ollama.

Whole pipeline on the clip, one run each, back to back under similar load: 300 s before, 265 s after, transcripts identical. One pair shows it isn't slower. It doesn't measure the gain.

## 4. Live captions

**Claim.** Captions compete with the recording and should be off by default.

**Check.** Four 120 s recordings on an overloaded machine (builds, plus local model requests every few seconds):

| Captions | Microphone lost | Other side lost | Captions shown | Typical delay |
|---|---|---|---|---|
| On | 3.2 s | 1.2 s | 2 | 195 s |
| Off | 17.3 s | 6.9 s | - | - |
| On | 6.4 s | 1.9 s | 2 | 137 s |
| Off | 9.7 s | 5.0 s | - | - |

More audio was lost without captions. The load varied too much between runs to clear them, but nothing here shows that they cause the loss, or that pausing them protects the audio.

**Decision.** They stay on by default. They pause when the processor averages 90% or more over 10 s, or when at least 50 ms of audio is lost in that time, and return after 30 s averaging under 75%: on a full processor captions come minutes late and help nobody. For the audio the pause is a precaution, not a proven fix. They can also be turned off, also during a recording in Settings › Recording, and the captions area says which of these is the case.

## 5. Release profile

**Claim.** Full link-time optimisation with one codegen unit makes the Rust code 15-25% smaller.

**Check.** Not measured. Only the current setting was built (64.2 MB, 26 minutes on the busy laptop); the other build was stopped. **Decision.** Dropped for now. It would lengthen every release build for four targets, and the gain is unknown.

## Not taken up

- Captions off by default: no measured benefit, see 4.
- A persistent speech server per recording, another diarization model, a leaner Ollama: larger projects with their own accuracy questions, outside this round.
- `panic = "abort"`: a panic in any background thread would end the app, and the recording with it.
