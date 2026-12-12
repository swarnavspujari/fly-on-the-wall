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

use std::collections::VecDeque;
use std::time::Duration;

/// The processor counts as full when it averages this much…
const FULL_PCT: f32 = 90.0;
/// …over this long.
const FULL_FOR: Duration = Duration::from_secs(10);
/// On average below this there is room for captions again.
const CALM_PCT: f32 = 75.0;
/// How long to average before they come back, the first time…
const CALM_FOR: Duration = Duration::from_secs(30);
/// …and at most, after doubling with every pause.
const CALM_FOR_MAX: Duration = Duration::from_secs(5 * 60);
/// Captions that ran this long without a pause start again at the first wait.
const WELL_AFTER: Duration = Duration::from_secs(10 * 60);
/// Less lost audio than this isn't worth a pause: the recording bar doesn't
/// mention it either, and single gaps of a few milliseconds happen on a
/// healthy computer.
const LOST_MS: u64 = fly_audio::LOST_AUDIO_WARN_MS;

/// What the machine did since the last reading.
#[derive(Debug, Clone, Copy)]
pub struct Reading {
    pub over: Duration,
    /// Processor use of the whole machine, 0..=100. `None`: not known, and
    /// then only lost audio counts.
    pub cpu_pct: Option<f32>,
    /// Audio this recording has lost so far (a running total), ms.
    pub lost_ms: u64,
}

/// The last readings, as many as cover `len`.
#[derive(Debug, Default)]
struct Window {
    /// Duration, processor use, audio lost in it.
    readings: VecDeque<(Duration, Option<f32>, u64)>,
}

impl Window {
    fn push(&mut self, reading: (Duration, Option<f32>, u64), len: Duration) {
        self.readings.push_back(reading);
        while let Some(first) = self.readings.front() {
            if self.covers() - first.0 < len {
                break;
            }
            self.readings.pop_front();
        }
    }

    fn covers(&self) -> Duration {
        self.readings.iter().map(|r| r.0).sum()
    }

    fn lost_ms(&self) -> u64 {
        self.readings.iter().map(|r| r.2).sum()
    }

    /// Average processor use, over the time it was known.
    fn cpu_pct(&self) -> Option<f32> {
        let (mut use_, mut time) = (0.0, 0.0);
        for (over, pct) in self.readings.iter().filter_map(|r| Some((r.0, r.1?))) {
            use_ += pct * over.as_secs_f32();
            time += over.as_secs_f32();
        }
        (time > 0.0).then(|| use_ / time)
    }
}

#[derive(Debug)]
pub struct CaptionGuard {
    paused: bool,
    window: Window,
    calm_for: Duration,
    /// Time since captions last came back.
    running: Duration,
    lost_ms: u64,
}

impl Default for CaptionGuard {
    fn default() -> Self {
        Self {
            paused: false,
            window: Window::default(),
            calm_for: CALM_FOR,
            running: Duration::ZERO,
            lost_ms: 0,
        }
    }
}

impl CaptionGuard {
    /// Take in a reading. Returns whether captions should be paused.
    pub fn update(&mut self, r: Reading) -> bool {
        let lost = r.lost_ms.saturating_sub(self.lost_ms);
        self.lost_ms = r.lost_ms;
        let len = if self.paused { self.calm_for } else { FULL_FOR };
        self.window.push((r.over, r.cpu_pct, lost), len);
        let whole = self.window.covers() >= len;
        let cpu = self.window.cpu_pct();
        let losing = self.window.lost_ms() >= LOST_MS;
        if self.paused {
            if whole && !losing && cpu.is_none_or(|pct| pct < CALM_PCT) {
                self.paused = false;
                self.window = Window::default();
                self.running = Duration::ZERO;
                self.calm_for = (self.calm_for * 2).min(CALM_FOR_MAX);
            }
            return self.paused;
        }
        self.running += r.over;
        if self.running >= WELL_AFTER {
            self.calm_for = CALM_FOR;
        }
        if losing || (whole && cpu.is_some_and(|pct| pct >= FULL_PCT)) {
            self.paused = true;
            self.window = Window::default();
        }
        self.paused
    }
}

/// Tells a processor reading from a counter that is stuck: the OS's counters
/// can break, and then keep returning the last value.
#[derive(Debug, Default)]
pub struct CpuSignal {
    last: Option<f32>,
    same_for: Duration,
}

impl CpuSignal {
    /// Identical readings count for this long…
    const STUCK_AFTER: Duration = Duration::from_secs(10);
    /// …but 100% is what a full processor really reads, again and again.
    const STUCK_FULL_AFTER: Duration = Duration::from_secs(5 * 60);

    /// The reading, or `None` when there is none to trust.
    pub fn take(&mut self, over: Duration, pct: Option<f32>) -> Option<f32> {
        let pct = pct.filter(|p| p.is_finite());
        self.same_for = if pct.is_some() && pct == self.last {
            self.same_for + over
        } else {
            Duration::ZERO
        };
        self.last = pct;
        let pct = pct?;
        let limit = if pct >= 99.9 {
            Self::STUCK_FULL_AFTER
        } else {
            Self::STUCK_AFTER
        };
        (self.same_for < limit).then_some(pct)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One reading a second, as the caption loop takes them.
    fn second(g: &mut CaptionGuard, cpu_pct: f32, lost_ms: u64) -> bool {
        g.update(Reading {
            over: Duration::from_secs(1),
            cpu_pct: Some(cpu_pct),
            lost_ms,
        })
    }

    /// Seconds until captions are paused (or back), with the processor use
    /// `cpu(second)` gives; `None` if that takes over 20 minutes.
    fn until(
        g: &mut CaptionGuard,
        paused: bool,
        lost_ms: u64,
        cpu: impl Fn(u32) -> f32,
    ) -> Option<u32> {
        (1..=1200).find(|&s| second(g, cpu(s), lost_ms) == paused)
    }

    /// What a computer in a call does: 55% on average, a spike past 75% every
    /// few seconds.
    fn call(s: u32) -> f32 {
        [40.0, 45.0, 95.0, 40.0, 55.0][s as usize % 5]
    }

    #[test]
    fn a_busy_stretch_pauses_and_spikes_do_not() {
        let mut g = CaptionGuard::default();
        assert_eq!(until(&mut g, true, 0, call), None);
        assert_eq!(until(&mut g, true, 0, |_| 99.0), Some(9));
        // a full processor that dips for a second is still full
        let mut g = CaptionGuard::default();
        let dips = |s: u32| if s.is_multiple_of(5) { 70.0 } else { 99.0 };
        assert_eq!(until(&mut g, true, 0, dips), Some(10));
    }

    /// The review's case: with one reading a second, a single spike used to
    /// start the wait over, so on an ordinary computer captions stayed away.
    #[test]
    fn captions_come_back_on_a_computer_with_ordinary_spikes() {
        let mut g = CaptionGuard::default();
        until(&mut g, true, 0, |_| 99.0);
        assert_eq!(until(&mut g, false, 0, call), Some(30));
        // and not on one that is busy on average
        until(&mut g, true, 0, |_| 99.0);
        let busy = |s: u32| if s.is_multiple_of(2) { 99.0 } else { 60.0 };
        assert_eq!(until(&mut g, false, 0, busy), None);
    }

    #[test]
    fn lost_audio_pauses_from_the_amount_the_recording_bar_warns_at() {
        // 5 to 10 ms now and then, on a healthy computer: an hour of that
        let mut g = CaptionGuard::default();
        for s in 0..3600u64 {
            assert!(!second(&mut g, 30.0, s / 60 * 8), "at {s} s");
        }
        // the same amount in one go is another matter
        let total = 59 * 8;
        assert!(!second(&mut g, 30.0, total + LOST_MS - 1));
        assert!(second(&mut g, 30.0, total + LOST_MS));
    }

    #[test]
    fn captions_stay_away_while_audio_is_still_being_lost() {
        let mut g = CaptionGuard::default();
        assert!(second(&mut g, 20.0, 60));
        let mut lost = 60;
        for s in 1..=120 {
            lost += if s % 20 == 0 { 60 } else { 0 };
            assert!(second(&mut g, 20.0, lost), "at {s} s");
        }
        assert_eq!(until(&mut g, false, lost, |_| 20.0), Some(30));
    }

    #[test]
    fn every_pause_makes_the_next_wait_longer_until_things_go_well() {
        let mut g = CaptionGuard::default();
        let mut waits = Vec::new();
        for _ in 0..6 {
            until(&mut g, true, 0, |_| 99.0);
            waits.push(until(&mut g, false, 0, call).unwrap());
        }
        assert_eq!(waits, [30, 60, 120, 240, 300, 300]);
        // ten minutes without a pause: the next one starts small again
        assert_eq!(until(&mut g, true, 0, call), None);
        until(&mut g, true, 0, |_| 99.0);
        assert_eq!(until(&mut g, false, 0, call), Some(30));
    }

    #[test]
    fn without_a_processor_reading_only_lost_audio_counts() {
        let mut g = CaptionGuard::default();
        let mut blind = |lost_ms| {
            g.update(Reading {
                over: Duration::from_secs(1),
                cpu_pct: None,
                lost_ms,
            })
        };
        assert!((0..60).all(|_| !blind(0)));
        assert!(blind(80));
        let back = (1..100).find(|_| !blind(80));
        assert_eq!(back, Some(30));
    }

    #[test]
    fn a_stuck_counter_is_not_believed_and_a_full_processor_is() {
        let sec = Duration::from_secs(1);
        let mut cpu = CpuSignal::default();
        assert_eq!(cpu.take(sec, None), None);
        assert_eq!(cpu.take(sec, Some(f32::NAN)), None);
        let trusted = |cpu: &mut CpuSignal, pct: f32| {
            (0..1000)
                .take_while(|_| cpu.take(sec, Some(pct)).is_some())
                .count()
        };
        assert_eq!(trusted(&mut cpu, 93.5), 10);
        assert_eq!(trusted(&mut cpu, 100.0), 300);
        // it moves again: believed again
        assert_eq!(cpu.take(sec, Some(41.0)), Some(41.0));
    }
}
