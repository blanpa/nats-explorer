/// The window a subject's rate is averaged over.
const WINDOW: i64 = 10;

/// Messages per second over the last [`WINDOW`] seconds: one integer per
/// second instead of one timestamp per message.
#[derive(Default)]
pub struct RateBuckets {
    buckets: [u32; WINDOW as usize],
    /// The newest second counted; 0 before the first hit.
    sec: i64,
}

impl RateBuckets {
    /// Moves the window to `sec`, zeroing the seconds it skipped.
    fn advance(&mut self, sec: i64) {
        if self.sec == 0 {
            self.sec = sec;
        }
        if sec - self.sec >= WINDOW {
            self.buckets = Default::default();
        } else {
            for s in self.sec + 1..=sec {
                self.buckets[(s % WINDOW) as usize] = 0;
            }
        }
        self.sec = self.sec.max(sec);
    }

    pub fn hit(&mut self, now_ms: i64) {
        // Recorded messages may carry any time; the window has none before 0.
        let sec = (now_ms / 1000).max(0);
        self.advance(sec);
        if sec >= self.sec {
            self.buckets[(sec % WINDOW) as usize] += 1;
        }
    }

    /// Messages per second over the window ending at `now_ms`.
    pub fn value(&mut self, now_ms: i64) -> f64 {
        if self.sec == 0 {
            return 0.0;
        }
        self.advance(now_ms / 1000);
        f64::from(self.buckets.iter().sum::<u32>()) / WINDOW as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_decays() {
        let mut r = RateBuckets::default();
        for i in 0..20 {
            r.hit(100_000 + i * 100);
        }
        assert_eq!(r.value(101_999), 2.0);
        assert_eq!(r.value(110_000), 1.0);
        assert_eq!(r.value(200_000), 0.0);
    }
}
