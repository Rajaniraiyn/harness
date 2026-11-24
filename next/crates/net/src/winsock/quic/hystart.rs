//! `HyStart++` (RFC 9406): leave slow start when the round trip starts to
//! grow (a queue is building) instead of only on loss. Rounds are counted
//! in packet numbers: one ends when an ACK covers the first packet sent
//! after it began. A delay increase moves to Conservative Slow Start (a
//! quarter of slow start's growth) for [`CSS_ROUNDS`] rounds, then to
//! congestion avoidance; a round trip back under the baseline was a false
//! alarm and resumes slow start. Loss ends it all (`NewReno` takes over).

use std::time::Duration;

const MIN_RTT_THRESH: Duration = Duration::from_millis(4);
const MAX_RTT_THRESH: Duration = Duration::from_millis(16);
const MIN_RTT_DIVISOR: u32 = 8;
const N_RTT_SAMPLE: u32 = 8;
const CSS_GROWTH_DIVISOR: u64 = 4;
const CSS_ROUNDS: u32 = 5;
/// Growth cap per ACK in segments (`L`): we do not pace.
const L: u64 = 8;

#[derive(Debug, Default)]
pub(super) struct HyStart {
    /// The packet number whose acknowledgement ends the round.
    window_end: Option<u64>,
    last_min: Option<Duration>,
    cur_min: Option<Duration>,
    samples: u32,
    /// In Conservative Slow Start: (baseline RTT, rounds spent there).
    css: Option<(Duration, u32)>,
    /// Slow start is over (CSS ran its rounds, or a loss): congestion
    /// avoidance from here on.
    done: bool,
}

impl HyStart {
    /// An RTT sample (while in slow start or CSS).
    pub(super) fn on_rtt(&mut self, rtt: Duration) {
        if self.done {
            return;
        }
        self.cur_min = Some(self.cur_min.map_or(rtt, |m| m.min(rtt)));
        self.samples += 1;
        let (Some(cur), true) = (self.cur_min, self.samples >= N_RTT_SAMPLE) else {
            return;
        };
        match self.css {
            None => {
                let Some(last) = self.last_min else {
                    return;
                };
                let thresh = (last / MIN_RTT_DIVISOR).clamp(MIN_RTT_THRESH, MAX_RTT_THRESH);
                if cur >= last + thresh {
                    self.css = Some((cur, 0));
                }
            }
            Some((baseline, _)) if cur < baseline => self.css = None,
            Some(_) => {}
        }
    }

    /// An ACK whose largest acknowledged packet is `largest`; `next_pn` is
    /// the next packet number to be sent. Returns `true` when slow start
    /// just ended (CSS ran its rounds): the caller sets `ssthresh = cwnd`.
    pub(super) fn on_ack(&mut self, largest: u64, next_pn: u64) -> bool {
        if self.done {
            return false;
        }
        let Some(end) = self.window_end else {
            self.window_end = Some(next_pn);
            return false;
        };
        if largest < end {
            return false;
        }
        // A new round.
        self.window_end = Some(next_pn);
        self.last_min = self.cur_min.take();
        self.samples = 0;
        if let Some((_, rounds)) = &mut self.css {
            *rounds += 1;
            if *rounds >= CSS_ROUNDS {
                self.done = true;
                return true;
            }
        }
        false
    }

    /// Window growth for `acked` bytes newly acknowledged by one ACK in
    /// slow start or CSS (`mss` = datagram size).
    pub(super) fn increase(&self, acked: u64, mss: u64) -> u64 {
        let n = acked.min(L * mss);
        if self.css.is_some() {
            n / CSS_GROWTH_DIVISOR
        } else {
            n
        }
    }

    /// A loss ended slow start.
    pub(super) fn on_loss(&mut self) {
        self.done = true;
    }

    #[cfg(test)]
    fn in_css(&self) -> bool {
        self.css.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// One round: `n` RTT samples of `rtt`, then the ACK that ends it.
    /// Returns whether slow start ended. `pn` advances 10 per round.
    fn round(h: &mut HyStart, pn: &mut u64, rtt: Duration, n: u32) -> bool {
        for _ in 0..n {
            h.on_rtt(rtt);
        }
        *pn += 10;
        h.on_ack(*pn, *pn + 10)
    }

    fn started() -> (HyStart, u64) {
        let mut h = HyStart::default();
        assert!(!h.on_ack(0, 10), "the first ACK only opens the round");
        (h, 0)
    }

    #[test]
    fn steady_rtt_stays_in_slow_start() {
        let (mut h, mut pn) = started();
        for _ in 0..50 {
            assert!(!round(&mut h, &mut pn, 20 * MS, 12));
        }
        assert!(!h.in_css());
        assert_eq!(
            h.increase(100_000, 1200),
            8 * 1200,
            "capped at L segments per ACK"
        );
        assert_eq!(h.increase(2400, 1200), 2400);
    }

    #[test]
    fn delay_increase_enters_css_then_congestion_avoidance() {
        let (mut h, mut pn) = started();
        round(&mut h, &mut pn, 40 * MS, 8);
        // +5 ms against a 40 ms baseline: thresh = 40 / 8 = 5 ms.
        assert!(!round(&mut h, &mut pn, 45 * MS, 8));
        assert!(h.in_css());
        assert_eq!(
            h.increase(4800, 1200),
            1200,
            "a quarter of slow start's growth"
        );
        let ended: Vec<bool> = (0..CSS_ROUNDS)
            .map(|_| round(&mut h, &mut pn, 45 * MS, 8))
            .collect();
        assert_eq!(ended.iter().filter(|&&e| e).count(), 1);
        // The round CSS began in counts as its first.
        assert_eq!(ended.iter().position(|&e| e), Some(CSS_ROUNDS as usize - 2));
        assert!(!round(&mut h, &mut pn, 90 * MS, 8), "done: nothing more");
    }

    #[test]
    fn below_threshold_or_few_samples_do_not_exit() {
        let (mut h, mut pn) = started();
        round(&mut h, &mut pn, 40 * MS, 8);
        round(&mut h, &mut pn, 44 * MS, 8); // +4 ms < 5 ms
        assert!(!h.in_css());
        round(&mut h, &mut pn, 60 * MS, N_RTT_SAMPLE - 1); // too few samples
        assert!(!h.in_css());
        // Small RTTs (loopback): the 4 ms floor holds.
        let (mut h, mut pn) = started();
        round(&mut h, &mut pn, Duration::from_micros(100), 8);
        round(&mut h, &mut pn, Duration::from_micros(3_000), 8);
        assert!(!h.in_css());
        round(&mut h, &mut pn, Duration::from_micros(7_500), 8);
        assert!(h.in_css(), "4.5 ms over a 3 ms round");
    }

    #[test]
    fn rtt_back_under_baseline_resumes_slow_start() {
        let (mut h, mut pn) = started();
        round(&mut h, &mut pn, 40 * MS, 8);
        round(&mut h, &mut pn, 50 * MS, 8);
        assert!(h.in_css());
        round(&mut h, &mut pn, 41 * MS, 8);
        assert!(!h.in_css(), "a false alarm");
    }

    #[test]
    fn loss_ends_it() {
        let (mut h, mut pn) = started();
        h.on_loss();
        round(&mut h, &mut pn, 40 * MS, 8);
        assert!(!round(&mut h, &mut pn, 90 * MS, 8));
        assert!(!h.in_css());
    }
}
