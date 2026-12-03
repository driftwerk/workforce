//! At most one log line per interval for an event a flood can repeat, the
//! next line let through saying how many were held back.

use std::time::{Duration, Instant};

use parking_lot::Mutex;

#[derive(Debug)]
struct Window {
    last: Option<Instant>,
    held: u64,
}

/// Lets one line through per `every`.
#[derive(Debug)]
pub struct LogThrottle {
    every: Duration,
    window: Mutex<Window>,
}

impl LogThrottle {
    pub const fn new(every: Duration) -> Self {
        Self {
            every,
            window: Mutex::new(Window {
                last: None,
                held: 0,
            }),
        }
    }

    /// Whether a line may be written at `now`: the number held back since
    /// the last one written when it may, else `None`, counting this one.
    pub fn admit(&self, now: Instant) -> Option<u64> {
        let mut window = self.window.lock();
        match window.last {
            Some(last) if now.saturating_duration_since(last) < self.every => {
                window.held += 1;
                None
            }
            _ => {
                window.last = Some(now);
                Some(std::mem::take(&mut window.held))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_per_interval_and_the_next_says_how_many_were_held() {
        let throttle = LogThrottle::new(Duration::from_secs(10));
        let start = Instant::now();
        assert_eq!(throttle.admit(start), Some(0));
        assert_eq!(throttle.admit(start + Duration::from_secs(1)), None);
        assert_eq!(throttle.admit(start + Duration::from_secs(9)), None);
        assert_eq!(throttle.admit(start + Duration::from_secs(10)), Some(2));
        assert_eq!(throttle.admit(start + Duration::from_secs(15)), None);
        assert_eq!(throttle.admit(start + Duration::from_secs(60)), Some(1));
        assert_eq!(throttle.admit(start + Duration::from_secs(70)), Some(0));
    }

    #[test]
    fn a_clock_read_out_of_order_is_held_not_written() {
        let throttle = LogThrottle::new(Duration::from_secs(10));
        let start = Instant::now() + Duration::from_secs(5);
        assert_eq!(throttle.admit(start), Some(0));
        assert_eq!(throttle.admit(start - Duration::from_secs(5)), None);
    }
}
