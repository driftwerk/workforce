//! The steps something reached, each as it was reached, told as how long
//! each took from the one before it.

use chrono::{DateTime, Utc};

/// The steps something reached, each as it was reached.
#[derive(Debug, Default, Clone)]
pub struct Marks(Vec<(&'static str, DateTime<Utc>)>);

impl Marks {
    /// `steps`, each reached when it says.
    pub fn of(steps: impl IntoIterator<Item = (&'static str, DateTime<Utc>)>) -> Self {
        Self(steps.into_iter().collect())
    }

    pub fn reached(&mut self, step: &'static str) {
        self.0.push((step, Utc::now()));
    }

    /// Those reached by `at`, and those after it: all of them while `at`
    /// hasn't come.
    pub fn parted(&self, at: Option<DateTime<Utc>>) -> [Self; 2] {
        let (by, after) = self
            .0
            .iter()
            .copied()
            .partition(|(_, reached)| at.is_none_or(|at| *reached <= at));
        [Self(by), Self(after)]
    }

    /// How long each took, each from the one before it and the first from
    /// `from`, as `step=ms`.
    pub fn taken(&self, from: DateTime<Utc>) -> String {
        self.0
            .iter()
            .scan(from, |last, (step, at)| {
                let ms = (*at - std::mem::replace(last, *at))
                    .num_milliseconds()
                    .max(0);
                Some(format!("{step}={ms}"))
            })
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_step_is_timed_from_the_one_before_it_and_parted_where_asked() {
        let at = |ms| DateTime::UNIX_EPOCH + chrono::Duration::milliseconds(ms);
        let marks = Marks::of([("live", at(120)), ("prompt", at(920)), ("tools", at(900))]);
        assert_eq!(marks.taken(at(0)), "live=120,prompt=800,tools=0");
        assert_eq!(Marks::default().taken(at(0)), "");
        let [by, after] = marks.parted(Some(at(900)));
        assert_eq!(by.taken(at(0)), "live=120,tools=780");
        assert_eq!(after.taken(at(900)), "prompt=20");
        let [all, none] = marks.parted(None);
        assert_eq!(all.taken(at(0)), marks.taken(at(0)));
        assert_eq!(none.taken(at(0)), "");
    }
}
