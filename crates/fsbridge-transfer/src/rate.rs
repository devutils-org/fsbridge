//! Shared token-bucket rate limiter.

use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct RateLimiter {
    rate: f64,
    state: Mutex<(f64, Instant)>,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Option<Self> {
        (bytes_per_sec > 0).then(|| Self {
            rate: bytes_per_sec as f64,
            state: Mutex::new((0.0, Instant::now())),
        })
    }

    /// Block until `n` bytes may pass. Burst is capped at 1/4 s worth.
    pub fn acquire(&self, n: usize) {
        let wait = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let elapsed = now.duration_since(s.1).as_secs_f64();
            s.0 = (s.0 + elapsed * self.rate).min(self.rate / 4.0);
            s.1 = now;
            s.0 -= n as f64;
            if s.0 < 0.0 {
                Some(Duration::from_secs_f64(-s.0 / self.rate))
            } else {
                None
            }
        };
        if let Some(w) = wait {
            std::thread::sleep(w);
        }
    }
}
