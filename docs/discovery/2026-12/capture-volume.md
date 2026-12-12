# Does system volume change what we record? (Windows)

**Question.** Users may feel they must turn the computer up for the other participants to be captured well. Does the recorded level follow the device volume, the per-app volume or mute? Can we record at full level regardless?

**Short answer.** On the one device measured, device volume and mute made no difference: at 0% *and* muted, the capture was at full level. The per-app volume (Windows volume mixer, or a slider inside the app that uses it) did lower the recording, and no capture method tested avoids that. Other outputs (Bluetooth, USB, HDMI, wired headphones) were not measured and may behave differently.

## Method

- Windows 11 laptop, built-in speakers. The driver reports hardware volume, mute and meter (`QueryHardwareSupport` = 0x7). 48 kHz float mix.
- A 1 kHz tone at -40 dBFS or quieter, captured by two paths at once: endpoint loopback (what the app uses) and process loopback (`ActivateAudioInterfaceAsync`, `PROCESS_LOOPBACK_MODE_*`).
- The device was at 0% and muted, and stayed there for every run. Higher device volumes were **not** swept. The other volumes tested were per-app ones.
- Level tests used a raw render stream (`AUDCLNT_STREAMOPTIONS_RAW`). With the driver's effects on, its loudness processing raised the same tone by about 23 dB, which hides the volume law.

## Level

Tone played at -40.0 dBFS, device at 0% and muted:

| Per-app volume | Endpoint loopback | Process loopback (other apps) | Process loopback excluding the player |
|---|---|---|---|
| 100% | -38.0 dBFS | -40.0 dBFS | silence |
| 50% | -50.1 | -52.0 | silence |
| 10% | -78.0 | -80.0 | silence |
| app muted | silence | silence | silence |

Per-app volume followed a square law here (50% = -12 dB, 10% = -40 dB).

## Process loopback reliability

A steady tone, with a second silent stream started and stopped three times in 10 s, 8 runs:

| | Endpoint loopback | Process loopback |
|---|---|---|
| Runs with a dropout | 0 of 8 | 2 of 8 (200 ms of zeros each) |
| Discontinuity flag at the dropout | - | none |
| Timestamp jump at the dropout | - | none |
| Delay from capture time to read | about 12 ms | about 11 ms |

When sound started from idle and stopped again, process loopback also showed two timestamp jumps of about 200 ms. It kept delivering zeros while nothing played; endpoint loopback delivered nothing. `GetMixFormat` and `GetStreamLatency` return "not implemented", so the format must be chosen by the caller.

## When does a quiet recording hurt?

Synthetic speech, scaled so 0 dB is a typical recorded level (-22.5 dBFS mean), through the app's own speech detection and normalisation:

| Attenuation | Speech kept | Peak after normalisation |
|---|---|---|
| 0 to -24 dB | 96-100% | about -1 dBFS |
| -30 dB | 92% | -1.4 |
| -34 dB | 90% | -4.5 |
| -40 dB | **0%** | -10.5 |

The cliff comes from the detector's -55 dBFS minimum threshold. By the law above it is an app volume of roughly 10-14%. Above that, transcription input is already compensated (up to +30 dB). Live captions and the listening mix are not normalised, so they do get quieter. The "Others" chip needs a -42 dBFS peak: at -40 dB it still read "heard" although the detector kept nothing. This measured speech detection, not word error rate.

## Decision

1. **Keep endpoint loopback.**
2. **Do not adopt process loopback now.** It gained nothing on this device and loses audio without any signal our gap reporting could use. It would also leave out sound played by this app itself.
3. **Do not compensate with the device volume.** Where loopback already ignores it, at 0% the correction would be +65 dB on a full-level signal. A truly muted signal has nothing to amplify.
4. **Correct the warning.** "Output is muted: the others will record as silence" was false here. It now says "may", and goes away for that recording once system audio is heard while the output is silenced. Checked on the real capture path: shown while nothing played, gone once the tone was heard, output still muted.

## Limits

- One machine, one output, one Windows build (26300). Microsoft says WASAPI uses a hardware loopback pin when the device has one and otherwise copies the engine's output, and that devices without hardware volume get software volume. So results can differ by device; users elsewhere report loopback levels that follow the volume with headphones.
- The cause of the original complaint is therefore not proven. Candidates: a low per-app volume, or an output whose loopback is after the volume.
- Not tested: device change during process loopback, protected (DRM) audio, WebView2 audio specifically, isolated CPU cost, Windows 10. Microsoft lists build 20348 as the minimum for process loopback.
- macOS was only read: the app uses a global process tap and never reads the output volume. Whether that tap ignores volume and mute was not confirmed.

## Next check

Record the same clip on the headphones in question at 100% and at 20% device volume with the app's mixer volume at 100%, and compare the two `.system` files. If the 20% one is quieter, that device applies volume before loopback, and process loopback is worth another look.

## Sources

- [Loopback Recording](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording)
- [Endpoint Volume Controls](https://learn.microsoft.com/en-us/windows/win32/coreaudio/endpoint-volume-controls)
- [PROCESS_LOOPBACK_MODE](https://learn.microsoft.com/en-us/windows/win32/api/audioclientactivationparams/ne-audioclientactivationparams-process_loopback_mode)
- [Audacity forum: recording level and system volume with headphones](https://forum.audacityteam.org/t/2-3-1-wasapi-inconsistent-recording-volume-dependent-on-system-volume/52752)
