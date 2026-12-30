//! What Desk knows of the model a session runs on: the one its record asks
//! for, and the one its last reply came from. A login held for one model is
//! closed to what runs on it, so each of the questions here is answered yes
//! only where it is known.

use workforce_common::model_limit::claude_family;

use crate::transcript::LastModel;

/// The model a session's record asks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Asks {
    /// None: Claude Code's own default.
    #[default]
    Default,
    Family(&'static str),
    /// A name of no one family, such as `opusplan`.
    Other,
}

/// What is known of the model a session runs on. By default nothing is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunsOn {
    asks: Asks,
    last: LastModel,
}

impl RunsOn {
    /// A session whose record asks for `model`, last heard on `last`.
    pub fn new(model: Option<&str>, last: LastModel) -> Self {
        let asks = match model {
            None => Asks::Default,
            Some(name) => claude_family(name).map_or(Asks::Other, Asks::Family),
        };
        Self { asks, last }
    }

    /// A session about to start on `model`.
    pub fn starting(model: Option<&str>) -> Self {
        Self::new(model, LastModel::Unsaid)
    }

    /// Whether it is known to run on `family` now: by its last reply, or,
    /// where none says, by its record.
    pub fn on(self, family: &str) -> bool {
        match self.last {
            LastModel::On(last) => last == family,
            LastModel::Unsaid => matches!(self.asks, Asks::Family(asked) if asked == family),
            LastModel::Changed => false,
        }
    }

    /// Whether it is known to run on a model other than `family` now, whatever
    /// a start of it would ask for: what a message typed in goes by.
    pub fn now_on_another(self, family: &str) -> bool {
        match self.last {
            LastModel::On(last) => last != family,
            LastModel::Unsaid => matches!(self.asks, Asks::Family(asked) if asked != family),
            LastModel::Changed => false,
        }
    }

    /// Whether a start of it may well run on `family`, as far as is known: a
    /// start goes by its record, else its conversation's last model.
    pub fn starts_on(self, family: &str) -> bool {
        matches!(self.asks, Asks::Family(asked) if asked == family)
            || matches!(self.last, LastModel::On(last) if last == family)
    }

    /// Whether it is known to run on a model other than `family`, started
    /// again too: neither its record, which a start goes by, nor its last
    /// reply says `family`, and what they do say leaves no doubt.
    pub fn on_another(self, family: &str) -> bool {
        let asks = match self.asks {
            Asks::Default => None,
            Asks::Family(asked) => Some(asked),
            Asks::Other => return false,
        };
        let last = match self.last {
            LastModel::Unsaid => None,
            LastModel::On(last) => Some(last),
            LastModel::Changed => return false,
        };
        (asks.is_some() || last.is_some()) && asks != Some(family) && last != Some(family)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_on_a_model_or_on_another_only_where_that_is_known() {
        use LastModel::{Changed, On, Unsaid};
        // (its record, its last reply, on Fable, on another than Fable)
        for (record, last, fable, another) in [
            (Some("fable"), Unsaid, true, false),
            (Some("claude-fable-5-2[1m]"), Unsaid, true, false),
            (Some("opus"), Unsaid, false, true),
            (Some("opus"), On("opus"), false, true),
            // On Claude Code's default, which its replies show.
            (None, On("opus"), false, true),
            (None, On("fable"), true, false),
            // Started on Fable, on Opus since: started again it asks for
            // Fable, so it is never taken for one on another model.
            (Some("fable"), On("opus"), false, false),
            // The other way round, it runs on Fable now.
            (Some("opus"), On("fable"), true, false),
            // Not known.
            (None, Unsaid, false, false),
            (Some("opusplan"), Unsaid, false, false),
            (Some("opusplan"), On("opus"), false, false),
            (Some("opus"), Changed, false, false),
            (None, Changed, false, false),
        ] {
            let runs = RunsOn::new(record, last);
            assert_eq!(runs.on("fable"), fable, "{record:?} {last:?}");
            assert_eq!(runs.on_another("fable"), another, "{record:?} {last:?}");
        }
    }

    #[test]
    fn what_a_session_runs_on_now_is_its_last_replys_model_else_its_records() {
        use LastModel::{Changed, On, Unsaid};
        for (record, last, another) in [
            (Some("fable"), On("opus"), true),
            (Some("opusplan"), On("opus"), true),
            (Some("opus"), Unsaid, true),
            (Some("opus"), On("fable"), false),
            (Some("fable"), Unsaid, false),
            // Not known.
            (Some("opus"), Changed, false),
            (Some("opusplan"), Unsaid, false),
            (None, Unsaid, false),
        ] {
            let runs = RunsOn::new(record, last);
            assert_eq!(runs.now_on_another("fable"), another, "{record:?} {last:?}");
        }
    }

    #[test]
    fn a_start_may_run_on_what_its_record_or_its_last_reply_says() {
        use LastModel::{On, Unsaid};
        for (record, last, may) in [
            (Some("fable"), On("opus"), true),
            (Some("opus"), On("fable"), true),
            (None, On("fable"), true),
            (Some("opus"), On("opus"), false),
            (None, Unsaid, false),
        ] {
            let runs = RunsOn::new(record, last);
            assert_eq!(runs.starts_on("fable"), may, "{record:?} {last:?}");
        }
    }
}
