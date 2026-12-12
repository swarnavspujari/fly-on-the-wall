//! Windows-only: read the default render endpoint's master volume + mute.
//!
//! Whether a muted or 0 % output silences WASAPI loopback depends on the
//! device. One with hardware volume can apply it after the point loopback
//! copies, so the capture stays at full level (measured); elsewhere the
//! "them" channel may be silence, and the user would only find out after the
//! meeting. No property tells the two apart reliably, so [`OutputWatch`]
//! warns until the recording itself has heard sound while the output was
//! silenced (polled once a second by the status command).

use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

/// `(volume_scalar 0..1, muted)` of the default output device, or `None` if
/// anything in the COM chain fails (no default device, service down, …).
pub fn default_output_volume() -> Option<(f32, bool)> {
    unsafe {
        // Fine if COM is already initialized on this thread in another mode:
        // we only need it to not be torn down while we hold the interfaces.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).ok()?;
        let scalar = volume.GetMasterVolumeLevelScalar().ok()?;
        let muted = volume.GetMute().ok()?.as_bool();
        Some((scalar, muted))
    }
}

/// Why the output device is making no sound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Silenced {
    Muted,
    ZeroVolume,
}

impl Silenced {
    /// `frontend/src/recordingBar.ts` keys on "muted" and "volume is at 0%".
    pub(crate) fn warning(self) -> &'static str {
        match self {
            Silenced::Muted => {
                "System output is muted — the other participants' audio may record as silence. \
                 Unmute your speakers."
            }
            Silenced::ZeroVolume => {
                "System volume is at 0% — the other participants' audio may record as silence. \
                 Raise your system volume."
            }
        }
    }
}

pub(crate) fn silenced_by(volume: f32, muted: bool) -> Option<Silenced> {
    if muted {
        Some(Silenced::Muted)
    } else if volume < 0.01 {
        Some(Silenced::ZeroVolume)
    } else {
        None
    }
}

/// Sound this soon after the output was first seen silenced may still be
/// from before it.
const SETTLE_MS: u64 = 500;

/// Decides whether a silenced output deserves a warning in this recording:
/// yes, until the system channel hears sound while it is silenced, which
/// proves that this device's loopback ignores the volume.
#[derive(Debug, Default)]
pub(crate) struct OutputWatch {
    /// Recording time at which the output was first seen silenced.
    since_ms: Option<u64>,
    unaffected: bool,
}

impl OutputWatch {
    /// `now_ms` is recording time (it stands still while paused, like the
    /// channel's own "last heard" time); `heard_since(t)` is whether the
    /// system channel heard sound at or after `t`.
    pub(crate) fn observe(
        &mut self,
        silenced: Option<Silenced>,
        now_ms: u64,
        heard_since: impl Fn(u64) -> bool,
    ) -> Option<Silenced> {
        let Some(why) = silenced else {
            self.since_ms = None;
            return None;
        };
        let since = *self.since_ms.get_or_insert(now_ms);
        self.unaffected |= heard_since(since + SETTLE_MS);
        (!self.unaffected).then_some(why)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MUTED: Option<Silenced> = Some(Silenced::Muted);

    /// The system channel last heard sound at `last` ms.
    fn heard(last: u64) -> impl Fn(u64) -> bool {
        move |at| last >= at
    }

    #[test]
    fn mute_outranks_zero_volume_and_audible_output_is_fine() {
        assert_eq!(silenced_by(0.0, true), MUTED);
        assert_eq!(silenced_by(0.0, false), Some(Silenced::ZeroVolume));
        assert_eq!(silenced_by(0.01, false), None);
    }

    #[test]
    fn warnings_match_the_recording_bar_classifier() {
        let (muted, zero) = (Silenced::Muted.warning(), Silenced::ZeroVolume.warning());
        assert!(muted.contains("muted") && !muted.contains("volume is at 0%"));
        assert!(zero.contains("volume is at 0%"));
        for w in [muted, zero] {
            assert!(!w.contains("microphone"), "{w}");
        }
    }

    #[test]
    fn warns_while_nothing_is_heard() {
        let mut w = OutputWatch::default();
        assert_eq!(w.observe(None, 1_000, heard(1_000)), None);
        // muted mid-call: sound from before the mute proves nothing
        for now in (2_000..60_000).step_by(1_000) {
            assert_eq!(w.observe(MUTED, now, heard(2_300)), MUTED);
        }
    }

    #[test]
    fn sound_heard_while_silenced_ends_the_warning_for_the_recording() {
        let mut w = OutputWatch::default();
        assert_eq!(w.observe(MUTED, 1_000, heard(0)), MUTED);
        assert_eq!(w.observe(MUTED, 4_000, heard(3_900)), None);
        // a quiet stretch or a second mute doesn't bring it back
        assert_eq!(w.observe(MUTED, 60_000, heard(3_900)), None);
        assert_eq!(w.observe(None, 61_000, heard(3_900)), None);
        assert_eq!(w.observe(MUTED, 62_000, heard(3_900)), None);
    }

    #[test]
    fn a_pause_is_not_proof() {
        // sound at 5.0 s, muted and paused at once: recording time stands
        // still however long the pause lasts
        let mut w = OutputWatch::default();
        for _ in 0..30 {
            assert_eq!(w.observe(MUTED, 5_000, heard(5_000)), MUTED);
        }
        assert_eq!(w.observe(MUTED, 6_000, heard(5_000)), MUTED);
    }
}
