use std::time::{Duration, Instant};

use parcel_torrent::{MAX_WINDOW, PIECE_LEN};

#[derive(Clone, Copy, PartialEq)]
enum Path {
    Direct,
    Private,
    Shared,
}

pub(crate) struct Pacing {
    max: usize,
    window: usize,
    path: Option<Path>,
    rtt: Duration,
    since: Instant,
    bytes: usize,
    pieces_per_rtt: f64,
}

impl Pacing {
    pub(crate) fn new(max: usize) -> Self {
        let max = max.clamp(1, MAX_WINDOW);
        Self {
            max,
            window: max.min(2),
            path: None,
            rtt: Duration::ZERO,
            since: Instant::now(),
            bytes: 0,
            pieces_per_rtt: 0.0,
        }
    }

    pub(crate) fn window(&mut self, rtt: Duration, relayed: bool, private_relay: bool) -> usize {
        if self.max <= 2 {
            return self.max;
        }
        let path = match (relayed, private_relay) {
            (false, _) => Path::Direct,
            (true, true) => Path::Private,
            (true, false) => Path::Shared,
        };
        if self.path != Some(path) {
            self.path = Some(path);
            self.reset(Instant::now());
        }
        self.rtt = rtt.clamp(Duration::from_millis(1), Duration::from_secs(2));
        self.window
    }

    fn reset(&mut self, now: Instant) {
        self.since = now;
        self.bytes = 0;
        self.pieces_per_rtt = 0.0;
        self.window = self.max.min(2);
    }

    pub(crate) fn record(&mut self, bytes: usize) {
        self.record_at(bytes, Instant::now());
    }

    fn record_at(&mut self, bytes: usize, now: Instant) {
        if self.max <= 2 {
            return;
        }
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed > Duration::from_secs(3).max(self.rtt * 3) {
            self.reset(now);
            return;
        }
        self.bytes = self.bytes.saturating_add(bytes);
        let interval = self
            .rtt
            .clamp(Duration::from_millis(25), Duration::from_millis(500));
        if elapsed < interval {
            return;
        }
        let sample = (self.bytes as f64 / PIECE_LEN as f64 * self.rtt.div_duration_f64(elapsed))
            .min(self.max as f64);
        self.since = now;
        self.bytes = 0;
        self.pieces_per_rtt = if self.pieces_per_rtt == 0.0 {
            sample
        } else {
            0.5 * (self.pieces_per_rtt + sample)
        };

        // Cover the return trip of a replacement request plus the piece being verified.
        let (margin, limit) = if self.path == Some(Path::Shared) {
            (1.1, self.max.min(8))
        } else {
            (1.5, self.max)
        };
        let demand = 1.0 + (self.pieces_per_rtt * margin).ceil();
        self.window = (demand as usize).clamp(2, limit.min(self.window * 2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTT: Duration = Duration::from_millis(100);

    fn tick(pacing: &mut Pacing, pieces: usize, elapsed: Duration) {
        pacing.record_at(pieces * PIECE_LEN, pacing.since + elapsed);
    }

    #[test]
    fn negotiated_and_protocol_bounds() {
        for (max, expected) in [(0, 1), (1, 1), (2, 2), (5, 5), (usize::MAX, 16)] {
            let mut p = Pacing::new(max);
            assert_eq!(p.window(RTT, false, false), expected.min(2));
            for _ in 0..5 {
                tick(&mut p, 32, RTT);
            }
            assert_eq!(p.window(RTT, false, false), expected);
        }
    }

    #[test]
    fn fills_a_fast_path_and_backs_off_when_delivery_slows() {
        let mut p = Pacing::new(16);
        for _ in 0..8 {
            let active = p.window(RTT, false, false);
            tick(&mut p, active, RTT);
        }
        assert_eq!(p.window(RTT, false, false), 16);
        for _ in 0..6 {
            tick(&mut p, 1, RTT * 4);
        }
        assert_eq!(p.window(RTT, false, false), 2);
    }

    #[test]
    fn route_changes_discard_stale_rates_and_pending_bytes() {
        let mut p = Pacing::new(16);
        p.window(RTT, false, true);
        for _ in 0..4 {
            tick(&mut p, 12, RTT);
        }
        tick(&mut p, 8, RTT / 2);
        assert_eq!(p.window(RTT, true, false), 2);
        tick(&mut p, 1, RTT * 2);
        assert_eq!(p.window(RTT, true, false), 2);
        for _ in 0..6 {
            tick(&mut p, 12, RTT);
        }
        assert_eq!(p.window(RTT, true, false), 8);
        assert_eq!(p.window(RTT, true, true), 2);
        for _ in 0..4 {
            tick(&mut p, 12, RTT);
        }
        assert_eq!(p.window(RTT, true, true), 16);
        assert_eq!(p.window(RTT, false, true), 2);
    }

    #[test]
    fn aggregates_bursts_and_restarts_after_pause() {
        let mut p = Pacing::new(16);
        p.window(RTT, false, false);
        for i in 1..10 {
            tick(&mut p, 1, RTT * i / 10);
            assert_eq!(p.window(RTT, false, false), 2);
        }
        tick(&mut p, 1, RTT);
        assert_eq!(p.window(RTT, false, false), 4);
        tick(&mut p, 1, Duration::from_secs(30));
        assert_eq!(p.window(RTT, false, false), 2);
    }
}
