//! What a diarization has finished, kept next to its input wav (like
//! fly-asr's batch checkpoints): the sidecar's turns, which take minutes, and
//! then the refined ones. A run that was paused or interrupted picks up from
//! there. Derived data: losing the file only costs doing the work again.

use std::path::{Path, PathBuf};

use fly_core::SpeakerTurn;
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
struct Data {
    key: String,
    /// The sidecar's own turns, before refinement.
    sidecar: Option<Vec<SpeakerTurn>>,
    /// The turns the engine returned.
    finished: Option<Vec<SpeakerTurn>>,
}

pub struct DiarizeCheckpoint {
    path: PathBuf,
    data: Data,
}

/// Where the checkpoint for `wav` lives (`system.16k.wav` →
/// `system.16k.diarpart.json`, in the same folder).
pub fn checkpoint_path_for(wav: &Path) -> PathBuf {
    wav.with_extension("diarpart.json")
}

impl DiarizeCheckpoint {
    /// Open the checkpoint for `wav`. `settings` is everything else that
    /// decides the result (engine, models, speaker count…); it and the audio
    /// itself must match, or the file counts as empty.
    pub fn open(wav: &Path, settings: &str) -> std::io::Result<Self> {
        let key = format!("{settings}|{:016x}", fnv1a(&std::fs::read(wav)?));
        let path = checkpoint_path_for(wav);
        let data = std::fs::read_to_string(&path)
            .ok()
            .and_then(|json| serde_json::from_str::<Data>(&json).ok())
            .filter(|d| d.key == key)
            .unwrap_or_else(|| Data {
                key,
                ..Data::default()
            });
        Ok(Self { path, data })
    }

    pub fn sidecar(&self) -> Option<Vec<SpeakerTurn>> {
        self.data.sidecar.clone()
    }

    pub fn finished(&self) -> Option<Vec<SpeakerTurn>> {
        self.data.finished.clone()
    }

    pub fn save_sidecar(&mut self, turns: &[SpeakerTurn]) {
        self.data.sidecar = Some(turns.to_vec());
        self.write();
    }

    pub fn save_finished(&mut self, turns: &[SpeakerTurn]) {
        self.data.finished = Some(turns.to_vec());
        self.write();
    }

    /// Best-effort, through a temp file so a crash can't leave half a file.
    fn write(&self) {
        let tmp = self.path.with_extension("json.tmp");
        let written = serde_json::to_string(&self.data)
            .map_err(std::io::Error::other)
            .and_then(|json| std::fs::write(&tmp, json))
            .and_then(|()| std::fs::rename(&tmp, &self.path));
        if let Err(e) = written {
            tracing::warn!(error = %e, "couldn't save the diarization checkpoint");
        }
    }
}

/// Change detection, not security. Eight bytes at a time: the input is the
/// whole recording.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let (words, tail) = bytes.as_chunks::<8>();
    for w in words {
        h = (h ^ u64::from_le_bytes(*w)).wrapping_mul(0x1000_0000_01b3);
    }
    for b in tail {
        h = (h ^ u64::from(*b)).wrapping_mul(0x1000_0000_01b3);
    }
    h ^ bytes.len() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turns(n: u64) -> Vec<SpeakerTurn> {
        (0..n)
            .map(|i| SpeakerTurn {
                speaker_key: format!("spk_{i}"),
                start_ms: i * 1000,
                end_ms: i * 1000 + 500,
            })
            .collect()
    }

    #[test]
    fn finished_steps_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("system.16k.wav");
        std::fs::write(&wav, b"audio bytes").unwrap();
        let mut c = DiarizeCheckpoint::open(&wav, "a").unwrap();
        assert!(c.sidecar().is_none() && c.finished().is_none());
        c.save_sidecar(&turns(3));

        let mut c = DiarizeCheckpoint::open(&wav, "a").unwrap();
        assert_eq!(c.sidecar(), Some(turns(3)));
        assert!(c.finished().is_none());
        c.save_finished(&turns(2));
        let c = DiarizeCheckpoint::open(&wav, "a").unwrap();
        assert_eq!(c.finished(), Some(turns(2)));
    }

    #[test]
    fn other_audio_or_settings_start_over() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("t.16k.wav");
        std::fs::write(&wav, b"audio bytes").unwrap();
        DiarizeCheckpoint::open(&wav, "speakers=2")
            .unwrap()
            .save_sidecar(&turns(1));
        let other = DiarizeCheckpoint::open(&wav, "speakers=3").unwrap();
        assert!(other.sidecar().is_none());
        std::fs::write(&wav, b"audio bytez").unwrap();
        let other = DiarizeCheckpoint::open(&wav, "speakers=2").unwrap();
        assert!(other.sidecar().is_none());
    }

    #[test]
    fn a_damaged_file_counts_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("t.16k.wav");
        std::fs::write(&wav, b"audio").unwrap();
        std::fs::write(checkpoint_path_for(&wav), b"{\"key\":").unwrap();
        assert!(DiarizeCheckpoint::open(&wav, "a")
            .unwrap()
            .sidecar()
            .is_none());
    }
}
