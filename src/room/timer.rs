//! 同一个决策窗口共享免费时间，四个座位分别消耗整局储备。
use std::time::{Duration, Instant};

#[derive(Clone)]
pub(super) struct DecisionClock {
    free: Duration,
    free_until: Instant,
    reserve: [Duration; 4],
}

impl DecisionClock {
    pub fn new(now: Instant, free: Duration, reserve: Duration) -> Self {
        Self {
            free,
            free_until: now + free,
            reserve: [reserve; 4],
        }
    }
    pub fn restart(&mut self, now: Instant) {
        self.free_until = now + self.free;
    }
    pub fn deadline(&self, seat: usize) -> Instant {
        self.free_until + self.reserve[seat]
    }
    pub fn consume(&mut self, seat: usize, now: Instant) {
        self.reserve[seat] =
            self.reserve[seat].saturating_sub(now.saturating_duration_since(self.free_until));
    }
    pub fn free_ms(&self) -> u32 {
        millis(self.free)
    }
    pub fn reserve_ms(&self) -> Vec<u32> {
        self.reserve.map(millis).to_vec()
    }
}

pub(super) fn millis(d: Duration) -> u32 {
    d.as_millis().min(u128::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn responders_spend_only_their_own_overtime() {
        let t = Instant::now();
        let s = Duration::from_secs;
        let mut clock = DecisionClock::new(t, s(10), s(20));
        clock.consume(0, t + s(9));
        clock.consume(1, t + s(14));
        clock.consume(2, t + s(70));
        clock.restart(t + s(75));
        assert_eq!(clock.reserve_ms(), [20000, 16000, 0, 20000]);
        assert_eq!(clock.deadline(2), t + s(85));
        assert_eq!(clock.deadline(1), t + s(101));
    }

    #[test]
    fn zero_reserve_clock_never_underflows_and_restarts_cleanly() {
        let t = Instant::now();
        let s = Duration::from_secs;
        let mut clock = DecisionClock::new(t, s(20), Duration::ZERO);
        assert_eq!(clock.free_ms(), 20_000);
        assert_eq!(clock.reserve_ms(), [0; 4]);
        assert_eq!(clock.deadline(0), t + s(20));
        clock.consume(0, t + s(35));
        assert_eq!(clock.reserve_ms(), [0; 4]);
        clock.restart(t + s(40));
        assert_eq!(clock.deadline(0), t + s(60));
    }
}
