# Discovery, December 2026

Experiments behind the next release. Each note has the question, how it was measured, the numbers, the decision and what was not verified. The changes themselves ship as small, separate pull requests.

| Question | Answer | Note |
|---|---|---|
| Why does transcription use the weaker GPU, and what is the right default? | The engine takes the first device it lists. Automatic now means: dedicated GPU, then built-in, then CPU. On the test laptop 8.0x realtime against 3.3x and 0.64x. | [asr-gpu-language.md](asr-gpu-language.md) |
| Can one meeting mix Hindi and English? | Not with one language setting: word error was 32-67% on a mixed clip. Detecting the language every 28 seconds or less brought it to 23%. | [asr-gpu-language.md](asr-gpu-language.md) |
| Should Parakeet replace Whisper for English? | Not in this release. It helps most on computers without a GPU and needs a side-by-side run first. | [asr-gpu-language.md](asr-gpu-language.md) |
| Must the volume be up to record computer audio? | Not on the laptop speakers tested: full level at 0% and muted. An app's own slider in the volume mixer does matter. Headphones were not tested. | [capture-volume.md](capture-volume.md) |
| What makes transcripts slow and recordings lose audio? | Earlier meetings competed with the recording, and speaker detection waited for the transcription. Both fixed: 14-29% faster with identical output. Live captions were not the cause of lost audio. | [performance.md](performance.md) |
| Which CI work is wasted? | Dependabot was 54% of CI minutes, rebases alone 20%. | [ci.md](ci.md) |

Design: [user stories](../../superpowers/specs/2026-12-12-transcription-settings-user-stories.md) and [design spec](../../superpowers/specs/2026-12-12-transcription-settings-design.md).
