//! The last three minutes of a reading, for the cell sparklines and the popup
//! charts.
//!
//! The cpu, memory and gpu samplers already poll every two seconds, and a
//! sample used to be dropped as soon as the next one arrived, so a spike you
//! looked away from was gone. Each module now keeps its readings in fixed rings
//! of [`LEN`] slots, one per poll: no new timer, no allocation per sample, and
//! no work at all on a tick nobody sampled.
//!
//! The rings live in the module's state on the UI side, not in the sampler,
//! because a sampler is restarted whenever its popup opens or closes and the
//! history has to outlive that. The bar is also not sent every poll: a sampler
//! keeps back a reading that would paint the same cell, and the amdgpu backend
//! skips reading an idle device. [`Ticks`] makes up for both by counting how
//! many poll periods have passed since the last reading arrived, so a gap is
//! filled with the reading that was standing over it rather than squeezing
//! three minutes of history into fewer slots.

use std::time::{Duration, Instant};

/// The samplers' poll period, which is also one slot of history.
pub const PERIOD: Duration = Duration::from_secs(2);

/// Three minutes of two-second slots.
pub const LEN: usize = 90;

/// How a reading lines up with the slot before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Within the same poll period as the newest slot: a restarted sampler's
    /// first reading, say. It replaces that slot rather than adding one, so
    /// time on the chart keeps its scale.
    Same,
    /// A new slot, after this many slots nobody was sent a reading for.
    Next { missed: usize },
}

/// Turns arrival times into [`Step`]s. One per module, shared by all of its
/// series, so they stay aligned slot for slot.
#[derive(Debug, Default)]
pub struct Ticks {
    last: Option<Instant>,
}

impl Ticks {
    /// Measured from the previous arrival rather than against a fixed grid,
    /// so a sampler's phase (and a restart that shifts it) does not matter,
    /// only that its period is [`PERIOD`]: a reading that arrives late by
    /// less than half a period still lands in its own slot.
    pub fn advance(&mut self, now: Instant) -> Step {
        let Some(last) = self.last.replace(now) else {
            return Step::Next { missed: 0 };
        };
        let elapsed = now.saturating_duration_since(last);
        let slots = (elapsed.as_secs_f64() / PERIOD.as_secs_f64()).round() as usize;
        match slots {
            0 => {
                // Keep the slot's original time, so a run of early readings
                // cannot drag the grid along with it.
                self.last = Some(last);
                Step::Same
            }
            slots => Step::Next {
                missed: (slots - 1).min(LEN),
            },
        }
    }
}

/// A fixed ring of the last [`LEN`] readings of one series, oldest first.
/// `NaN` is a slot with no reading (the device was asleep or gone), which
/// a plot draws as a gap.
///
/// Every reading is written twice, `LEN` slots apart, so the newest `n`
/// readings are always one contiguous slice: a plot (or anything else that
/// takes `&[f32]`) borrows them in place, with no copy and no seam to walk
/// around. It costs one extra store per reading and 360 bytes per series.
#[derive(Debug, Clone)]
pub struct History {
    values: [f32; 2 * LEN],
    /// Where the next reading goes, in `0..LEN`.
    head: usize,
    len: usize,
}

impl Default for History {
    fn default() -> Self {
        Self {
            values: [f32::NAN; 2 * LEN],
            head: 0,
            len: 0,
        }
    }
}

impl History {
    /// Record `value` at `step`. Missed slots repeat the newest reading,
    /// because a sampler only keeps one back when it reads the same as the
    /// last one it sent.
    pub fn record(&mut self, step: Step, value: f32) {
        match step {
            Step::Same if self.len > 0 => {
                let newest = (self.head + LEN - 1) % LEN;
                self.values[newest] = value;
                self.values[newest + LEN] = value;
            }
            Step::Same => self.push(value),
            Step::Next { missed } => {
                let held = self.latest().unwrap_or(f32::NAN);
                for _ in 0..missed.min(LEN) {
                    self.push(held);
                }
                self.push(value);
            }
        }
    }

    fn push(&mut self, value: f32) {
        self.values[self.head] = value;
        self.values[self.head + LEN] = value;
        self.head = (self.head + 1) % LEN;
        self.len = (self.len + 1).min(LEN);
    }

    /// The newest reading, `NaN` included; `None` before the first.
    pub fn latest(&self) -> Option<f32> {
        self.last(1).first().copied()
    }

    /// The newest `count` readings (or all of them, if fewer), oldest first.
    pub fn last(&self, count: usize) -> &[f32] {
        let count = count.min(self.len);
        // `head + LEN` is one past the newest reading's mirror, and the
        // `count` slots before it are the newest readings in order.
        let end = self.head + LEN;
        &self.values[end - count..end]
    }

    /// Every slot recorded so far, oldest first.
    pub fn all(&self) -> &[f32] {
        self.last(LEN)
    }

    /// Whether any of the newest `count` readings passes `test`. A cell uses
    /// it to keep a detail on screen for a few polls after the reading that
    /// called for it, so a value hovering at a threshold does not make the
    /// cell grow and shrink every two seconds.
    pub fn any_recent(&self, count: usize, test: impl Fn(f32) -> bool) -> bool {
        self.last(count)
            .iter()
            .any(|&value| !value.is_nan() && test(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(window: &[f32]) -> Vec<f32> {
        window.to_vec()
    }

    fn filled(values: impl IntoIterator<Item = f32>) -> History {
        let mut history = History::default();
        for value in values {
            history.record(Step::Next { missed: 0 }, value);
        }
        history
    }

    #[test]
    fn readings_come_back_oldest_first() {
        let history = filled([1.0, 2.0, 3.0]);
        assert_eq!(collect(history.all()), [1.0, 2.0, 3.0]);
        assert_eq!(collect(history.last(2)), [2.0, 3.0]);
        assert_eq!(history.latest(), Some(3.0));
        assert!(History::default().latest().is_none());
        assert!(History::default().all().is_empty());
    }

    #[test]
    fn the_ring_keeps_the_newest_len_readings_across_the_wrap() {
        let history = filled((0..LEN as u32 + 25).map(|value| value as f32));
        assert_eq!(history.all().len(), LEN);
        let all = collect(history.all());
        assert_eq!(all.len(), LEN);
        assert_eq!(all[0], 25.0);
        assert_eq!(all[LEN - 1], (LEN + 24) as f32);
        assert!(all.windows(2).all(|pair| pair[1] == pair[0] + 1.0));
        // A window that straddles the seam comes back in order too.
        let tail = collect(history.last(30));
        assert_eq!(tail.first(), Some(&((LEN - 5) as f32)));
        assert_eq!(tail.last(), Some(&((LEN + 24) as f32)));
    }

    #[test]
    fn a_reading_in_the_same_period_replaces_the_newest_slot() {
        let mut history = filled([1.0, 2.0]);
        history.record(Step::Same, 5.0);
        assert_eq!(collect(history.all()), [1.0, 5.0]);
        let mut empty = History::default();
        empty.record(Step::Same, 7.0);
        assert_eq!(collect(empty.all()), [7.0]);
    }

    #[test]
    fn missed_slots_hold_the_reading_that_stood_over_them() {
        let mut history = filled([1.0, 4.0]);
        history.record(Step::Next { missed: 2 }, 9.0);
        assert_eq!(collect(history.all()), [1.0, 4.0, 4.0, 4.0, 9.0]);
        // A gap after nothing at all is a gap, not a made-up reading.
        let mut empty = History::default();
        empty.record(Step::Next { missed: 1 }, 3.0);
        let all = collect(empty.all());
        assert!(all[0].is_nan());
        assert_eq!(all[1], 3.0);
        // A gap longer than the ring cannot loop more than once around it.
        let mut history = filled([1.0]);
        history.record(Step::Next { missed: usize::MAX }, 2.0);
        assert_eq!(history.latest(), Some(2.0));
        assert_eq!(history.all().len(), LEN);
    }

    #[test]
    fn ticks_count_whole_periods_between_arrivals() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut ticks = Ticks::default();
        assert_eq!(ticks.advance(at(0)), Step::Next { missed: 0 });
        assert_eq!(ticks.advance(at(2_050)), Step::Next { missed: 0 });
        // A sampler restarted with its popup reads again almost at once.
        assert_eq!(ticks.advance(at(2_300)), Step::Same);
        // Measured from the slot, not from the early reading.
        assert_eq!(ticks.advance(at(4_000)), Step::Next { missed: 0 });
        // Three readings kept back as unchanged.
        assert_eq!(ticks.advance(at(12_100)), Step::Next { missed: 3 });
        // Late by most of a period still lands in the next slot.
        assert_eq!(ticks.advance(at(14_900)), Step::Next { missed: 0 });
        assert_eq!(
            ticks.advance(at(14_900 + 3_600_000)),
            Step::Next { missed: LEN }
        );
    }

    #[test]
    fn a_recent_reading_holds_a_detail_on_screen() {
        let history = filled([80.0, 95.0, 97.0, 99.0]);
        assert!(history.any_recent(4, |util| util < 90.0));
        assert!(!history.any_recent(3, |util| util < 90.0));
        let gap = filled([f32::NAN, 99.0]);
        assert!(!gap.any_recent(2, |util| util < 90.0));
    }
}
