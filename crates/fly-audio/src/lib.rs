//! fly-audio: the `AudioCapture` trait and platform backends.
//!
//! System loopback per OS: WASAPI loopback (Windows), the Pulse/PipeWire
//! monitor source (Linux), Core Audio process taps (macOS 14.2+). Mobile
//! impls are future work — see docs/PORTING.md. UI and domain code must
//! only ever see the trait.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
mod coreaudio_tap;
pub mod cpal_backend;
pub mod derive;
pub mod flac;
mod gaps;
pub mod mix;
pub mod null;
#[cfg(target_os = "linux")]
mod pulse_loopback;
mod sink;
pub mod tap_messages;
/// Bench-only (a cpal output player + analyzer): not in the shipped app.
#[cfg(any(test, feature = "testtone"))]
pub mod testtone;
pub mod vad;
#[cfg(target_os = "windows")]
mod win_volume;

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("audio device not found: {0}")]
    DeviceNotFound(String),
    #[error("system loopback capture is not supported on this platform/backend")]
    LoopbackUnsupported,
    #[error("capture is not in a state that allows this operation: {0}")]
    InvalidState(String),
    #[error("audio backend error: {0}")]
    Backend(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, AudioError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureConfig {
    /// `None` = system default microphone.
    pub mic_device_id: Option<String>,
    /// Capture system output (the other meeting participants) as its own channel.
    pub capture_system: bool,
    /// Directory the WAV files are written into.
    pub out_dir: PathBuf,
    /// File stem; the backend appends `.mic.wav`, `.system.wav`, `.mixed.wav`.
    pub base_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureState {
    Recording,
    Paused,
    Stopped,
}

/// What a finished capture produced. Paths are absolute. With both channels
/// that is all: their mixes are derived on demand ([`derive`]). A mic-only
/// capture also has `mixed_path`, the 16 kHz mono input of the ASR pipeline,
/// and `playback_path`, the file to listen to (the mic's own).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureOutput {
    pub mic_path: Option<PathBuf>,
    pub system_path: Option<PathBuf>,
    pub mixed_path: Option<PathBuf>,
    pub playback_path: Option<PathBuf>,
    pub duration_ms: u64,
    /// Per-channel capture accounting: how much audio went missing (and was
    /// replaced by silence), and why.
    #[serde(default)]
    pub health: CaptureHealthReport,
}

pub use sink::ChannelReport;

/// Lost audio below this total isn't worth a warning (one WASAPI period is
/// 10 ms; a syllable ~200 ms). Every frame is still counted in the report.
pub const LOST_AUDIO_WARN_MS: u64 = 50;

/// What a capture lost, per channel (`None`: the channel wasn't recorded).
/// The app stores it next to the recording as `recording.capture.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CaptureHealthReport {
    pub mic: Option<ChannelReport>,
    pub system: Option<ChannelReport>,
}

impl CaptureHealthReport {
    /// Audio that went missing on any channel, ms.
    pub fn audio_lost_ms(&self) -> u64 {
        [&self.mic, &self.system]
            .into_iter()
            .flatten()
            .map(ChannelReport::audio_lost_ms)
            .sum()
    }
}

/// A live recording. Obtained from [`AudioCapture::start`].
pub trait CaptureSession: Send {
    fn pause(&mut self) -> Result<()>;
    fn resume(&mut self) -> Result<()>;
    fn stop(self: Box<Self>) -> Result<CaptureOutput>;
    fn state(&self) -> CaptureState;
    /// Recorded time, excluding paused stretches.
    fn elapsed_ms(&self) -> u64;
    /// Conditions degrading THIS session: startup ones (system loopback
    /// failed to build, so only the mic is being recorded) and live ones
    /// (audio was lost, or the output is muted and nothing has been heard
    /// since). Surfaced alongside
    /// [`AudioCapture::capture_warnings`].
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
    /// Lost-audio accounting so far (what `stop` returns in
    /// [`CaptureOutput::health`]).
    fn health(&self) -> CaptureHealthReport {
        CaptureHealthReport::default()
    }
    /// Whether each channel was heard in the last ~1.5 s, for the live
    /// You / Others chips. `None` where the session doesn't measure it.
    fn activity(&self) -> Option<CaptureActivity> {
        None
    }
}

/// Which channels carried sound just now. `None` for a channel that isn't
/// being recorded (or can't be measured), so the UI shows "unknown", not
/// "quiet".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureActivity {
    pub mic: Option<bool>,
    pub system: Option<bool>,
}

/// Outcome of the macOS system-audio consent probe: a short throwaway tap
/// run BEFORE a meeting so the stale-TCC-grant hazard (signed build denied
/// while the Settings toggle shows allowed — tap delivers only zeros)
/// surfaces while there is still time to fix it, not mid-meeting.
/// `verdict` strings are a UI contract — see the serde test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", content = "detail", rename_all = "snake_case")]
pub enum SystemAudioPreflight {
    /// Real samples captured — the tap is entitled and consented.
    Ok,
    /// The output device is rendering yet every sample is digital zero:
    /// macOS is denying this build system-audio capture.
    SilentWhilePlaying,
    /// Nothing was playing (or a recording is active), so silence proves
    /// nothing either way.
    Inconclusive,
    /// No tap support (not macOS, or macOS < 14.2).
    Unsupported,
    /// The tap could not even be built.
    Error(String),
}

/// Run the consent probe for ~`duration_ms`. Only meaningful on macOS; a
/// cheap constant everywhere else.
pub fn preflight_system_audio(duration_ms: u64) -> SystemAudioPreflight {
    #[cfg(target_os = "macos")]
    {
        coreaudio_tap::preflight(duration_ms)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = duration_ms;
        SystemAudioPreflight::Unsupported
    }
}

/// Platform audio capture. One impl per OS; selected in src-tauri at
/// composition time.
pub trait AudioCapture: Send + Sync {
    fn list_mic_devices(&self) -> Result<Vec<AudioDevice>>;
    /// Whether this backend can capture system output audio at all.
    fn supports_system_loopback(&self) -> bool;
    fn start(&self, cfg: CaptureConfig) -> Result<Box<dyn CaptureSession>>;
    /// Human-readable conditions outside any session that will silently
    /// degrade a capture. Cheap — polled while recording. (The muted-output
    /// warning is per session: see [`CaptureSession::warnings`].)
    fn capture_warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod preflight_serde_tests {
    use super::SystemAudioPreflight;

    #[test]
    fn verdict_tags_are_the_ui_contract() {
        let json = |v: &SystemAudioPreflight| serde_json::to_string(v).unwrap();
        assert_eq!(json(&SystemAudioPreflight::Ok), r#"{"verdict":"ok"}"#);
        assert_eq!(
            json(&SystemAudioPreflight::SilentWhilePlaying),
            r#"{"verdict":"silent_while_playing"}"#
        );
        assert_eq!(
            json(&SystemAudioPreflight::Inconclusive),
            r#"{"verdict":"inconclusive"}"#
        );
        assert_eq!(
            json(&SystemAudioPreflight::Unsupported),
            r#"{"verdict":"unsupported"}"#
        );
        assert_eq!(
            json(&SystemAudioPreflight::Error("boom".into())),
            r#"{"verdict":"error","detail":"boom"}"#
        );
    }
}
