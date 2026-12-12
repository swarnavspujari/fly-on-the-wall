//! When live captions pause on a busy computer.
//!
//! With the processor full they are of no use: in a test they came more than
//! two minutes late. And they are a convenience, while the recording can't be
//! made again, so they also go when the capture loses audio. (That it loses
//! less without them is a precaution, not a measurement: in the same test it
//! did not.) Two signs pause them: lost audio, or a processor that has been
//! full for a while. They come back once it has been calm for a while, and every pause
//! makes the next wait longer, so a computer that can't keep up isn't put to
//! the test again every half minute.

use std::time::Duration;

/// The processor counts as full from here…
const FULL_PCT: f32 = 90.0;
/// …and pauses captions after this long.
const FULL_FOR: Duration = Duration::from_secs(10);
/// Below this there is room for captions again.
const CALM_PCT: f32 = 75.0;
/// How long it must stay calm before they come back, the first time…
const CALM_FOR: Duration = Duration::from_secs(30);
/// …and at most, after doubling with every pause.
const CALM_FOR_MAX: Duration = Duration::from_secs(5 * 60);

/// What the machine did since the last reading.
#[derive(Debug, Clone, Copy)]
pub struct Reading {
    pub over: Duration,
    /// Processor use of the whole machine, 0..=100.
    pub cpu_pct: f32,
    /// Audio this recording has lost so far (a running total), ms.
    pub lost_ms: u64,
}

#[derive(Debug)]
pub struct CaptionGuard {
    paused: bool,
    /// How long the processor has been full (running) or calm (paused).
    held: Duration,
    calm_for: Duration,
    lost_ms: u64,
}

impl Default for CaptionGuard {
    fn default() -> Self {
        Self {
            paused: false,
            held: Duration::ZERO,
            calm_for: CALM_FOR,
            lost_ms: 0,
        }
    }
}

impl CaptionGuard {
    /// Take in a reading. Returns whether captions should be paused.
    pub fn update(&mut self, r: Reading) -> bool {
        let lost = r.lost_ms > self.lost_ms;
        self.lost_ms = r.lost_ms;
        let holds = if self.paused {
            !lost && r.cpu_pct < CALM_PCT
        } else {
            r.cpu_pct >= FULL_PCT
        };
        self.held = if holds {
            self.held + r.over
        } else {
            Duration::ZERO
        };
        if self.paused {
            if self.held >= self.calm_for {
                self.paused = false;
                self.held = Duration::ZERO;
                self.calm_for = (self.calm_for * 2).min(CALM_FOR_MAX);
            }
        } else if lost || self.held >= FULL_FOR {
            self.paused = true;
            self.held = Duration::ZERO;
        }
        self.paused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Five-second readings, as the caption loop takes them.
    fn feed(g: &mut CaptionGuard, readings: &[(f32, u64)]) -> Vec<bool> {
        readings
            .iter()
            .map(|&(cpu_pct, lost_ms)| {
                g.update(Reading {
                    over: Duration::from_secs(5),
                    cpu_pct,
                    lost_ms,
                })
            })
            .collect()
    }

    /// Calm readings until captions come back.
    fn readings_until_back(g: &mut CaptionGuard, lost_ms: u64) -> usize {
        (1..200)
            .find(|_| !feed(g, &[(20.0, lost_ms)])[0])
            .expect("they come back")
    }

    #[test]
    fn a_busy_moment_is_fine_a_busy_stretch_pauses() {
        let mut g = CaptionGuard::default();
        assert_eq!(
            feed(&mut g, &[(99.0, 0), (60.0, 0), (99.0, 0), (99.0, 0)]),
            [false, false, false, true]
        );
    }

    #[test]
    fn lost_audio_pauses_at_once_whatever_the_processor_does() {
        let mut g = CaptionGuard::default();
        assert_eq!(feed(&mut g, &[(20.0, 0), (20.0, 40)]), [false, true]);
    }

    /// The running total only says something when it grows.
    #[test]
    fn captions_return_after_a_calm_half_minute() {
        let mut g = CaptionGuard::default();
        feed(&mut g, &[(20.0, 40)]);
        // calm, then busy again, then one more loss: the wait starts over
        assert_eq!(
            feed(&mut g, &[(20.0, 40), (80.0, 40), (20.0, 60)]),
            [true; 3]
        );
        assert_eq!(readings_until_back(&mut g, 60), 6);
    }

    #[test]
    fn every_pause_makes_the_next_wait_longer_up_to_a_limit() {
        let mut g = CaptionGuard::default();
        let waits: Vec<usize> = (1..=6)
            .map(|n| {
                feed(&mut g, &[(20.0, n * 100)]);
                readings_until_back(&mut g, n * 100)
            })
            .collect();
        assert_eq!(waits, [6, 12, 24, 48, 60, 60]);
    }
}
