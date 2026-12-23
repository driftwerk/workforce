//! The unattended work a turn is part of: a scheduled job, a monitor, a
//! workflow a webhook or monitor started, a heartbeat, a boss's wake, or a
//! skill's own call, which can't prompt the person in the turn. Set
//! where that work starts ([`with_run_source`]) and carried into what the
//! turn spawns, so an approval it asks for says where it came from.

use serde::{Deserialize, Serialize};

tokio::task_local! {
    /// The unattended work the current turn is part of; `None` or unset
    /// for a person's own turn.
    pub static CURRENT_RUN_SOURCE: Option<RunSource>;
}

/// What started an unattended run, by kind, id and the name it is shown by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSource {
    pub kind: RunKind,
    pub id: String,
    pub name: String,
    /// Who approved what the run writes to a connected service when they
    /// set it up: a scheduled job's, set up before the hub asked first, so
    /// the hub's defaults don't ask again (`DefaultsLifted::ApprovedBy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes_approved_by: Option<String>,
}

/// The kind of work that starts an unattended run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Job,
    Monitor,
    Webhook,
    Workflow,
    Heartbeat,
    Wake,
    /// A WASM skill's inner call, which can't prompt anyone.
    Skill,
    /// One a newer hub names, read by one that doesn't know it.
    #[serde(other)]
    Other,
}

impl RunSource {
    pub fn new(kind: RunKind, id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
            name: name.into(),
            writes_approved_by: None,
        }
    }

    /// This source, its writes approved by `who` when they set it up.
    pub fn writes_approved_by(self, who: Option<String>) -> Self {
        Self {
            writes_approved_by: who,
            ..self
        }
    }

    /// Where an ask came from, in words: "the job “Daily books”".
    pub fn said(&self) -> String {
        let named = |kind: &str| match self.name.trim() {
            "" => format!("a {kind}"),
            name => format!("the {kind} “{name}”"),
        };
        match self.kind {
            RunKind::Job => named("scheduled job"),
            RunKind::Monitor => named("monitor"),
            RunKind::Webhook => named("webhook workflow"),
            RunKind::Workflow => named("workflow"),
            RunKind::Heartbeat => "its heartbeat check".into(),
            RunKind::Wake => "its boss's wake".into(),
            RunKind::Skill => named("skill"),
            RunKind::Other => named("run"),
        }
    }
}

/// The run source in scope, if any.
pub fn current_run_source() -> Option<RunSource> {
    CURRENT_RUN_SOURCE.try_with(Clone::clone).ok().flatten()
}

/// Run `fut` as part of `source`, or of no unattended work.
pub async fn with_run_source<F: std::future::Future>(
    source: Option<RunSource>,
    fut: F,
) -> F::Output {
    CURRENT_RUN_SOURCE.scope(source, fut).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_says_where_an_ask_came_from() {
        assert_eq!(
            RunSource::new(RunKind::Job, "j1", "Daily books").said(),
            "the scheduled job “Daily books”"
        );
        assert_eq!(
            RunSource::new(RunKind::Monitor, "m1", " ").said(),
            "a monitor"
        );
        assert_eq!(
            RunSource::new(RunKind::Heartbeat, "agent", "").said(),
            "its heartbeat check"
        );
        assert_eq!(
            RunSource::new(RunKind::Skill, "triage", "triage").said(),
            "the skill “triage”"
        );
        let read: RunSource =
            serde_json::from_str(r#"{"kind":"tomorrow","id":"x","name":"y"}"#).unwrap();
        assert_eq!(read.kind, RunKind::Other);
    }

    #[tokio::test]
    async fn the_source_in_scope_is_the_innermost() {
        assert_eq!(current_run_source(), None);
        let job = RunSource::new(RunKind::Job, "j1", "Daily books");
        let seen = with_run_source(Some(job.clone()), async {
            let inner = with_run_source(None, async { current_run_source() }).await;
            (current_run_source(), inner)
        })
        .await;
        assert_eq!(seen, (Some(job), None));
    }
}
