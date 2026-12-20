use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

/// Shared token-bucket style global speed limiter (0 = unlimited).
#[derive(Clone, Default)]
pub struct SpeedLimiter {
    limit_bps: Arc<AtomicU64>,
    state: Arc<Mutex<BucketState>>,
}

struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

impl Default for BucketState {
    fn default() -> Self {
        Self {
            tokens: 0.0,
            last_refill: Instant::now(),
        }
    }
}

impl SpeedLimiter {
    pub fn new(limit_bps: u64) -> Self {
        Self {
            limit_bps: Arc::new(AtomicU64::new(limit_bps)),
            state: Arc::new(Mutex::new(BucketState::default())),
        }
    }

    pub fn set_limit_bps(&self, limit_bps: u64) {
        self.limit_bps.store(limit_bps, Ordering::Relaxed);
    }

    pub fn limit_bps(&self) -> u64 {
        self.limit_bps.load(Ordering::Relaxed)
    }

    /// Consume `bytes` from the global allowance, sleeping briefly if over budget.
    pub async fn consume(&self, bytes: u64) {
        let limit = self.limit_bps.load(Ordering::Relaxed);
        if limit == 0 || bytes == 0 {
            return;
        }

        let sleep_dur = {
            let mut st = self.state.lock().await;
            let now = Instant::now();
            let elapsed = now.duration_since(st.last_refill).as_secs_f64();
            st.last_refill = now;

            let max_burst = (limit as f64 * 0.25).max(64.0 * 1024.0);
            st.tokens = (st.tokens + elapsed * limit as f64).min(max_burst);
            st.tokens -= bytes as f64;

            if st.tokens < 0.0 {
                let deficit = -st.tokens;
                let secs = (deficit / limit as f64).min(0.25);
                Some(Duration::from_secs_f64(secs))
            } else {
                None
            }
        };

        if let Some(d) = sleep_dur {
            tokio::time::sleep(d).await;
        }
    }
}
