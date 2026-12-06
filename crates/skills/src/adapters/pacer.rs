use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

/// Admits at most `burst` calls per sliding `window`; a caller over the
/// limit sleeps until the oldest call in the window ages out.
pub struct Pacer {
    burst: usize,
    window: Duration,
    sent: tokio::sync::Mutex<VecDeque<Instant>>,
}

impl Pacer {
    pub fn new(burst: usize, window: Duration) -> Self {
        Self {
            burst,
            window,
            sent: tokio::sync::Mutex::new(VecDeque::with_capacity(burst)),
        }
    }

    pub async fn admit(&self) {
        let mut sent = self.sent.lock().await;
        let now = Instant::now();
        while sent
            .front()
            .is_some_and(|t| now.duration_since(*t) >= self.window)
        {
            sent.pop_front();
        }
        if sent.len() >= self.burst {
            if let Some(oldest) = sent.pop_front() {
                tokio::time::sleep_until(oldest + self.window).await;
            }
        }
        sent.push_back(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_pacer_spreads_a_burst_over_its_window() {
        let pacer = Pacer::new(3, Duration::from_secs(10));
        let start = Instant::now();
        for _ in 0..3 {
            pacer.admit().await;
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
        pacer.admit().await;
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        pacer.admit().await;
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        tokio::time::advance(Duration::from_secs(4)).await;
        pacer.admit().await;
        assert_eq!(start.elapsed(), Duration::from_secs(14));
        pacer.admit().await;
        assert_eq!(start.elapsed(), Duration::from_secs(20));
    }
}
