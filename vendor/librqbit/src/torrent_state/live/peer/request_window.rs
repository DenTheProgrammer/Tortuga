use std::time::{Duration, Instant};

// 128 full blocks are 2 MiB. Only expand this window if the peer explicitly
// advertises a larger queue and delivers enough data to make use of it.
const DEFAULT: usize = 128;
const MAX: usize = 512;
const SAMPLE: Duration = Duration::from_millis(250);
const TARGET: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub(super) struct RequestWindow {
    limit: usize,
    size: usize,
    sample_start: Instant,
    blocks: usize,
}

impl Default for RequestWindow {
    fn default() -> Self {
        Self {
            limit: DEFAULT,
            size: DEFAULT,
            sample_start: Instant::now(),
            blocks: 0,
        }
    }
}

impl RequestWindow {
    pub(super) fn available(&self, pending: usize) -> bool {
        pending < self.size
    }

    pub(super) fn set_limit(&mut self, reqq: usize) {
        self.limit = reqq.min(MAX);
        self.size = self.size.max(DEFAULT).min(self.limit);
    }

    pub(super) fn reset(&mut self) {
        self.size = self.limit.min(DEFAULT);
        self.sample_start = Instant::now();
        self.blocks = 0;
    }

    pub(super) fn on_block(&mut self, now: Instant) {
        if self.limit <= DEFAULT {
            return;
        }
        self.blocks += 1;
        let elapsed = now.duration_since(self.sample_start);
        if elapsed < SAMPLE {
            return;
        }
        // Keep about half a second of work in flight to cover latency.
        // Shrink gradually so one quiet sample doesn't drain the pipeline.
        let target = self.blocks as u128 * TARGET.as_millis() / elapsed.as_millis();
        self.size = (target.min(self.limit as u128) as usize)
            .max(self.size * 3 / 4)
            .max(DEFAULT);
        self.blocks = 0;
        self.sample_start = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deliver(w: &mut RequestWindow, blocks: usize) {
        let start = w.sample_start;
        for _ in 1..blocks {
            w.on_block(start);
        }
        w.on_block(start + SAMPLE);
    }

    #[test]
    fn respects_advertised_limits_and_resets_on_choke() {
        let mut w = RequestWindow::default();
        deliver(&mut w, 250);
        assert_eq!(w.size, DEFAULT);
        w.set_limit(16);
        assert!(w.available(15));
        assert!(!w.available(16));
        w.set_limit(300);
        assert_eq!(w.size, DEFAULT);
        deliver(&mut w, 250);
        assert_eq!(w.size, 300);
        w.reset();
        assert_eq!(w.size, DEFAULT);
        deliver(&mut w, 250);
        assert_eq!(w.size, 300);
        w.set_limit(2);
        assert!(!w.available(2));
    }

    #[test]
    fn fast_peers_ramp_up_but_quiet_peers_return_to_the_base_window() {
        let mut w = RequestWindow::default();
        w.set_limit(usize::MAX);
        deliver(&mut w, 1);
        assert_eq!(w.size, DEFAULT);
        deliver(&mut w, 100);
        assert_eq!(w.size, 200);
        deliver(&mut w, 500);
        assert_eq!(w.size, MAX);
        deliver(&mut w, 1);
        assert_eq!(w.size, MAX * 3 / 4);
        for _ in 0..6 {
            deliver(&mut w, 1);
        }
        assert_eq!(w.size, DEFAULT);
    }
}
