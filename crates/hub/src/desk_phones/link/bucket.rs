use tokio::time::Instant;

/// How many more of something may be done now: so many at once, and then so
/// many a second.
pub(super) struct Bucket {
    most: f64,
    a_second: f64,
    left: f64,
    at: Instant,
}

impl Bucket {
    pub(super) fn new(most: u32, a_second: u32, now: Instant) -> Self {
        Self {
            most: most.into(),
            a_second: a_second.into(),
            left: most.into(),
            at: now,
        }
    }

    pub(super) fn one_more(&mut self, now: Instant) -> bool {
        let since = now.duration_since(self.at).as_secs_f64();
        self.left = (self.left + since * self.a_second).min(self.most);
        self.at = now;
        let one = self.left >= 1.0;
        if one {
            self.left -= 1.0;
        }
        one
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn so_many_at_once_and_then_so_many_a_second() {
        let start = Instant::now();
        let mut bucket = Bucket::new(128, 20, start);
        let taken = |bucket: &mut Bucket, now| (0..500).filter(|_| bucket.one_more(now)).count();
        assert_eq!(taken(&mut bucket, start), 128);
        assert_eq!(taken(&mut bucket, start + Duration::from_secs(1)), 20);
        assert_eq!(taken(&mut bucket, start + Duration::from_secs(3600)), 128);
    }
}
