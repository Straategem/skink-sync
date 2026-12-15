//! Global bandwidth limiter shared by every transfer (token bucket).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Throttle {
    /// Bytes per second. 0 = unlimited.
    limit: AtomicU64,
    bucket: Mutex<(f64, Instant)>,
    /// Total bytes that passed through, for throughput display.
    total: AtomicU64,
}

impl Default for Throttle {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Throttle {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self { limit: AtomicU64::new(bytes_per_sec), bucket: Mutex::new((0.0, Instant::now())), total: AtomicU64::new(0) }
    }

    pub fn set_limit(&self, bytes_per_sec: u64) {
        self.limit.store(bytes_per_sec, Ordering::Relaxed);
        *self.bucket.lock().unwrap() = (0.0, Instant::now());
    }

    pub fn limit(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Account for `n` bytes, sleeping as long as needed to respect the limit.
    pub fn consume(&self, n: u64, cancel: &AtomicBool) {
        self.total.fetch_add(n, Ordering::Relaxed);
        let limit = self.limit();
        if limit == 0 {
            return;
        }
        let wait = {
            let mut b = self.bucket.lock().unwrap();
            let now = Instant::now();
            let refill = now.duration_since(b.1).as_secs_f64() * limit as f64;
            // Allow at most a quarter second of burst.
            b.0 = (b.0 + refill).min(limit as f64 / 4.0);
            b.1 = now;
            b.0 -= n as f64;
            if b.0 < 0.0 { -b.0 / limit as f64 } else { 0.0 }
        };
        // Sleep in short steps so a cancel or a raised limit takes effect quickly.
        let end = Instant::now() + Duration::from_secs_f64(wait);
        while Instant::now() < end {
            if cancel.load(Ordering::Relaxed) || self.limit() == 0 {
                return;
            }
            std::thread::sleep((end - Instant::now()).min(Duration::from_millis(100)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_rate() {
        let t = Throttle::new(1024 * 1024); // 1 MB/s
        let c = AtomicBool::new(false);
        let start = Instant::now();
        for _ in 0..24 {
            t.consume(64 * 1024, &c); // 1.5 MB total
        }
        let s = start.elapsed().as_secs_f64();
        assert!(s > 1.1 && s < 2.0, "took {s}s");
    }
}
