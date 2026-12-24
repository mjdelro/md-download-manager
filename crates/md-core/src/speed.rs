use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

const ETA_WINDOW: Duration = Duration::from_secs(12);
const ETA_WARMUP: Duration = Duration::from_millis(800);
const ETA_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const ETA_EWMA_ALPHA: f64 = 0.25;

struct EtaState {
    samples: VecDeque<(Instant, u64)>,
    smoothed_bps: f64,
}

/// Computes calm, averaged ETAs from a rolling throughput window + slow EWMA
/// so brief network bursts or stalls do not cause wild ETA swings.
#[derive(Default)]
pub struct EtaTracker {
    entries: HashMap<String, EtaState>,
}

impl EtaTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record progress for an active download and return the averaged ETA in seconds.
    pub fn update(
        &mut self,
        id: &str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        now: Instant,
    ) -> Option<u64> {
        let total = total_bytes?;
        if downloaded_bytes >= total {
            self.entries.remove(id);
            return None;
        }

        let state = self.entries.entry(id.to_string()).or_insert_with(|| EtaState {
            samples: VecDeque::new(),
            smoothed_bps: 0.0,
        });

        // Reset if download restarted (e.g. redownload or truncated resume).
        if let Some(&(_, last_bytes)) = state.samples.back()
            && downloaded_bytes < last_bytes
        {
            state.samples.clear();
            state.smoothed_bps = 0.0;
        }

        let should_push = match state.samples.back() {
            None => true,
            Some(&(last_t, _)) => now.duration_since(last_t) >= ETA_SAMPLE_INTERVAL,
        };
        if should_push {
            state.samples.push_back((now, downloaded_bytes));
        }

        let cutoff = now.checked_sub(ETA_WINDOW);
        if let Some(cutoff_t) = cutoff {
            while state.samples.len() > 2 && state.samples.front().is_some_and(|&(t, _)| t < cutoff_t)
            {
                state.samples.pop_front();
            }
        }

        let &(first_t, first_bytes) = state.samples.front()?;
        let elapsed = now.duration_since(first_t);
        if elapsed < ETA_WARMUP {
            return None;
        }

        let delta_bytes = downloaded_bytes.saturating_sub(first_bytes);
        // No bytes across the whole window means a stall; engine speed is stale then.
        if delta_bytes == 0 {
            return None;
        }
        let window_bps = delta_bytes as f64 / elapsed.as_secs_f64();

        if state.smoothed_bps == 0.0 {
            state.smoothed_bps = window_bps;
        } else if should_push {
            state.smoothed_bps =
                state.smoothed_bps * (1.0 - ETA_EWMA_ALPHA) + window_bps * ETA_EWMA_ALPHA;
        }

        let remaining = total.saturating_sub(downloaded_bytes) as f64;
        Some((remaining / state.smoothed_bps).ceil() as u64)
    }

    pub fn remove(&mut self, id: &str) {
        self.entries.remove(id);
    }

    pub fn prune(&mut self, active_ids: &HashSet<&str>) {
        self.entries.retain(|id, _| active_ids.contains(id.as_str()));
    }
}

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
        if let Ok(mut st) = self.state.try_lock() {
            st.tokens = st.tokens.max(0.0);
        }
    }

    pub fn limit_bps(&self) -> u64 {
        self.limit_bps.load(Ordering::Relaxed)
    }

    /// Consume `bytes` from the global allowance, sleeping until budget is available.
    pub async fn consume(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut remaining = bytes as f64;
        loop {
            let limit = self.limit_bps.load(Ordering::Relaxed);
            if limit == 0 || remaining <= 0.0 {
                return;
            }

            let sleep_dur = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(st.last_refill).as_secs_f64();
                st.last_refill = now;

                let max_burst = (limit as f64 * 0.25).max(64.0 * 1024.0);
                st.tokens = (st.tokens + elapsed * limit as f64).min(max_burst);

                if st.tokens >= remaining {
                    st.tokens -= remaining;
                    None
                } else {
                    if st.tokens > 0.0 {
                        remaining -= st.tokens;
                        st.tokens = 0.0;
                    }
                    let secs = (remaining / limit as f64).min(0.25);
                    Some(Duration::from_secs_f64(secs.max(0.001)))
                }
            };

            match sleep_dur {
                Some(d) => tokio::time::sleep(d).await,
                None => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta_tracker_smooths_bursts_and_resets_on_restart() {
        let mut tracker = EtaTracker::new();
        let t0 = Instant::now();
        let total = 100 * 1024 * 1024; // 100 MiB
        let ms = |n: u64| t0 + Duration::from_millis(n);

        assert_eq!(tracker.update("a", 0, Some(total), t0), None);
        assert_eq!(tracker.update("a", 512 * 1024, Some(total), ms(400)), None);

        for i in 1..=6 {
            tracker.update("a", i * 5 * 1024 * 1024, Some(total), ms(i * 500));
        }
        let steady = tracker
            .update("a", 30 * 1024 * 1024, Some(total), ms(3500))
            .expect("eta ready");
        assert!((6..=10).contains(&steady), "unexpected steady eta: {steady}");

        let after_stall = tracker
            .update("a", 30 * 1024 * 1024, Some(total), ms(4000))
            .expect("eta stays stable during brief stall");
        assert!((6..=14).contains(&after_stall), "unexpected stall eta: {after_stall}");

        // A stall longer than the window must not keep showing a stale ETA.
        let mut long_stall = Some(0);
        for n in (4500..=17_000).step_by(500) {
            long_stall = tracker.update("a", 30 * 1024 * 1024, Some(total), ms(n));
        }
        assert_eq!(long_stall, None);

        assert_eq!(tracker.update("a", 0, Some(total), ms(17_500)), None);
    }
}
