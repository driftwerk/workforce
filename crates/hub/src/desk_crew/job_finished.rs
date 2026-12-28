//! Whether the work of one of a boss's assignments is finished, checked by
//! Desk before the boss may close it (VEL-135): never on the boss's word.
//!
//! What is checked comes from the assignment as it was kept, never from
//! what the boss says as it closes it, nor from what its order's words
//! name:
//! - a merge, by its pull request: GitHub says it merged, read now, as the
//!   person;
//! - a job named by a ticket's key, or a ticket handed out: the ticket is
//!   in Done.
//!
//! Anything else (a release or a deploy that names no ticket), and what
//! can't be read just now, isn't known to be finished: the assignment stays
//! open, and the boss is told why.

use serde_json::json;
use uuid::Uuid;
use workforce_desk::assignment::{Assignment, Job};
use workforce_desk::board::{parse_key, TicketState};
use workforce_desk::crew::{one_line, Kind};

use super::tools::Bound;
use super::CrewHub;

/// The pull request a merge job names: its repository and number.
fn pull_of(job: &Job) -> Option<(&str, u64)> {
    (job.kind == "merge").then_some(())?;
    Some((job.target.as_str(), job.key.parse().ok()?))
}

/// The ticket whose work `a` is, by its key, with its id when that was
/// kept: the one a ticket job is, else the one it handed out, else one its
/// job's key names (a deploy's `build-12` only looks like one, so that comes
/// last).
fn ticket_of(a: &Assignment, job: Option<&Job>) -> Option<(String, Option<Uuid>)> {
    let named = job.and_then(|j| Some((ticket_key(&j.key)?, None)));
    match job {
        Some(j) if j.kind == "ticket" => named.or_else(|| handed_out(a)),
        _ => handed_out(a).or(named),
    }
}

/// The ticket `a` handed out, as its order was kept.
fn handed_out(a: &Assignment) -> Option<(String, Option<Uuid>)> {
    let sent = a.action.as_ref()?;
    if sent["tool"] != "crew.assign_ticket" {
        return None;
    }
    let input = &sent["input"];
    if let Some(key) = input["ticket"].as_str().and_then(ticket_key) {
        return Some((
            key,
            input["ticket_id"].as_str().and_then(|i| i.parse().ok()),
        ));
    }
    // A session started for a ticket: Desk's own words name it.
    let words = a.text.strip_prefix("Ticket ")?;
    Some((ticket_key(words.split_whitespace().next()?)?, None))
}

/// A ticket's key in its one form: `VEL-7` for `vel-7`.
fn ticket_key(key: &str) -> Option<String> {
    parse_key(key).map(|(prefix, n)| format!("{prefix}-{n}"))
}

/// Whether `a` names anything its work can be checked by, so that its boss
/// can close it: else only the person can.
pub(super) fn checkable(a: &Assignment) -> bool {
    let job = a.job_key.as_deref().and_then(Job::of_key);
    job.as_ref().and_then(pull_of).is_some() || ticket_of(a, job.as_ref()).is_some()
}

impl CrewHub {
    /// What shows the work of `a`, one of the boss `b`'s assignments, to be
    /// finished; or why Desk can't say it is.
    pub(super) async fn job_finished(&self, b: &Bound, a: &Assignment) -> Result<String, String> {
        let job = a.job_key.as_deref().and_then(Job::of_key);
        if let Some((repo, n)) = job.as_ref().and_then(pull_of) {
            let asked = json!({ "repo": repo, "number": n, "fresh": true });
            match self.pr_tool(&b.service, &asked).await {
                Ok(pr) if pr["merged"] == true => {
                    let at = pr["merged_at"]
                        .as_str()
                        .map(|t| format!(" at {}", one_line(t, 40)))
                        .unwrap_or_default();
                    return Ok(format!("GitHub says {repo}#{n} merged{at}"));
                }
                Ok(pr) => {
                    let state = match pr["state"].as_str() {
                        Some("open") => "still open",
                        Some("closed") => "closed without merging",
                        _ => "not merged",
                    };
                    return Err(format!("GitHub says {repo}#{n} is {state}"));
                }
                // Not by its ticket instead: that says nothing of a merge.
                Err(why) => return Err(format!("{repo}#{n} couldn't be checked: {why}")),
            }
        }
        let Some((key, id)) = ticket_of(a, job.as_ref()) else {
            return Err(
                "it names no pull request to merge and no ticket, so there is nothing Desk can check it by"
                    .into(),
            );
        };
        let t = self
            .ticket_named(&key, id, Some(&b.seen))
            .await
            .map_err(|why| format!("ticket {key} couldn't be checked: {why}"))?;
        match t.ticket.state {
            TicketState::Done => {
                let moved = self.moved_to_done(t.ticket.id).await;
                Ok(format!("ticket {key} is in Done{moved}"))
            }
            state => Err(format!("ticket {key} is in {}, not Done", state.title())),
        }
    }

    /// Who last moved ticket `id` to another column, and when, as its
    /// history (newest first) says: a boss moves tickets too, so the person
    /// sees whose word Done is. A reorder within Done isn't one.
    async fn moved_to_done(&self, id: Uuid) -> String {
        let history = self.desk.ticket_history(id, None, 100).await;
        let Some(e) = history.ok().and_then(|p| {
            p.events
                .into_iter()
                .find(|e| e.kind == Kind::TicketMoved && e.text.starts_with("moved "))
        }) else {
            return String::new();
        };
        let at = e.at.with_timezone(&self.desk.timezone());
        format!(
            " (last moved by {}, {})",
            one_line(&e.actor.name, 60),
            at.format("%-d %b %Y %H:%M")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(job: Option<(&str, &str)>, text: &str, action: serde_json::Value) -> Assignment {
        let mut a = Assignment::new("desk", Uuid::new_v4(), text);
        a.job_key = job.map(|(kind, key)| Job::new(kind, "acme/web", key).unwrap().as_key());
        a.action = Some(action);
        a
    }

    fn ticket(a: &Assignment) -> Option<String> {
        let job = a.job_key.as_deref().and_then(Job::of_key);
        ticket_of(a, job.as_ref()).map(|(key, _)| key)
    }

    #[test]
    fn a_ticket_is_the_jobs_own_or_the_one_handed_out_never_one_the_words_name() {
        let nudge = json!({ "tool": "crew.nudge", "input": {} });
        // As the record that held up two merges was kept.
        let a = kept(Some(("ticket", "VEL-7")), "Take VEL-7.", nudge.clone());
        assert_eq!(ticket(&a).as_deref(), Some("VEL-7"));
        let a = kept(
            Some(("release", "4")),
            "Dispatch release 4, as VEL-9 says.",
            nudge,
        );
        assert_eq!(ticket(&a), None);
        assert!(!checkable(&a), "only the person can close it");
        let handed = json!({ "tool": "crew.assign_ticket", "input": { "ticket": "ACM-3" } });
        let a = kept(
            Some(("release", "4")),
            "Ticket ACM-3 is yours to work on.",
            handed,
        );
        assert_eq!(ticket(&a).as_deref(), Some("ACM-3"));
        let deploy = json!({ "tool": "crew.assign_ticket", "input": { "ticket": "ACM-5" } });
        let a = kept(
            Some(("deploy", "build-12")),
            "Ticket ACM-5 is yours to work on.",
            deploy,
        );
        assert_eq!(ticket(&a).as_deref(), Some("ACM-5"));
        let started = json!({ "tool": "crew.assign_ticket" });
        let a = kept(None, "Ticket ACM-4 is yours to work on.", started);
        assert_eq!(ticket(&a).as_deref(), Some("ACM-4"));
    }

    #[test]
    fn only_a_merge_is_read_as_a_pull_request() {
        let of = |kind: &str, key: &str| {
            pull_of(&Job::new(kind, "acme/web", key).unwrap()).map(|(r, n)| (r.to_string(), n))
        };
        assert_eq!(of("merge", "PR #348"), Some(("acme/web".into(), 348)));
        assert_eq!(of("release", "4"), None);
        assert_eq!(of("merge", "the-big-one"), None);
    }
}
