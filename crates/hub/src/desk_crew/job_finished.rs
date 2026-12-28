//! Whether the work of one of a boss's assignments is finished, checked by
//! Desk before the boss may close it (VEL-135): never on the boss's word.
//!
//! What is checked comes from the assignment as it was kept, never from
//! what the boss says as it closes it, nor from what its order's words
//! name:
//! - a merge, by its pull request alone, on GitHub, as its order named it:
//!   GitHub says it merged, read now, as the person;
//! - a ticket's job, or any other whose order handed out a ticket, by that
//!   ticket: it went to Done since the order was sent.
//!
//! Anything else (a merge that names no pull request, a release or a deploy
//! that handed out no ticket), and what can't be read just now, isn't known
//! to be finished: the assignment stays open, and the boss is told why.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_desk::assignment::{Assignment, Job};
use workforce_desk::board::{parse_key, TicketState};
use workforce_desk::charge::{repo_name, RepoName, DEFAULT_HOST};
use workforce_desk::crew::{one_line, Kind};

use super::assignments::Declared;
use super::tools::Bound;
use super::CrewHub;

/// Where an assignment's action keeps how its order named the job.
const NAMED: &str = "job";

/// `action`, as an assignment keeps it, with how its order named the job
/// (`named`, of [`named_as`]).
pub(super) fn with_named(mut action: Value, named: Option<&Value>) -> Value {
    if let (Some(o), Some(named)) = (action.as_object_mut(), named) {
        o.insert(NAMED.into(), named.clone());
    }
    action
}

/// How an order named the job it hands out (`said`): its key as it was
/// written, and the host its repository is on. A job's one form
/// ([`Job::new`]) drops both, and reads the branch `v2` as the number 2.
/// `origin`: its session's repository. One that takes over `old` without
/// naming the job keeps how `old` named it.
pub(super) fn named_as(
    said: &Declared,
    origin: Option<&RepoName>,
    old: Option<&Assignment>,
) -> Option<Value> {
    let Declared::Job { target, key, .. } = said else {
        let kept = &old?.action.as_ref()?[NAMED];
        return kept.is_object().then(|| kept.clone());
    };
    let host = match target.as_deref().map(repo_name) {
        // Named with its host, or as the session's own repository is.
        Some(Some(t)) => t.host.or_else(|| {
            origin
                .filter(|o| o.path == t.path)
                .and_then(|o| o.host.clone())
        }),
        Some(None) => None,
        None => origin.and_then(|o| o.host.clone()),
    };
    Some(json!({ "key": key, "host": host.unwrap_or_else(|| DEFAULT_HOST.into()) }))
}

/// What an assignment's work is checked by.
#[derive(Debug, PartialEq, Eq)]
enum Check {
    /// A pull request on GitHub: its repository and number.
    Pull(String, u64),
    /// A ticket: its key, and its id when that was kept.
    Ticket(String, Option<Uuid>),
}

/// What `a` is checked by, or why nothing can say it is finished.
fn check_of(a: &Assignment) -> Result<Check, String> {
    let job = a.kept_job();
    match &job {
        None if a.job_key.is_some() => {
            Err("which job it is can't be told from how it was recorded".into())
        }
        Some(j) if merges(j) => pull_of(a, j),
        Some(j) if j.kind == "ticket" => {
            let key = ticket_key(&j.key).ok_or("its key isn't a ticket's, like ACM-12")?;
            let id = handed_out(a).filter(|(k, _)| *k == key).and_then(|h| h.1);
            Ok(Check::Ticket(key, id))
        }
        _ => handed_out(a)
            .map(|(key, id)| Check::Ticket(key, id))
            .ok_or_else(|| {
                "it is neither the merge of a pull request nor work on a ticket, so there is nothing Desk can check it by"
                    .into()
            }),
    }
}

/// Whether `job` is a merge, whichever word it was given for it.
fn merges(job: &Job) -> bool {
    job.kind.split('-').any(|w| {
        matches!(
            w,
            "merge" | "merges" | "merging" | "pr" | "prs" | "pull" | "mr"
        )
    })
}

/// The pull request `a`'s merge `job` is of, as its order named it: never
/// one its one form only looks like.
fn pull_of(a: &Assignment, job: &Job) -> Result<Check, String> {
    let named = a.action.as_ref().map(|k| &k[NAMED]);
    let Some(named) = named.filter(|n| n.is_object()) else {
        return Err(
            "it is a merge recorded before Desk kept how its pull request was named, so Desk can't tell which one it is"
                .into(),
        );
    };
    if !matches!(
        named["host"].as_str(),
        Some(DEFAULT_HOST | "www.github.com")
    ) {
        return Err("it is a merge that isn't on GitHub, which Desk can't check".into());
    }
    let repo = repo_name(&job.target)
        .filter(|r| r.host.is_none())
        .ok_or("it is a merge whose repository wasn't named as owner/name")?;
    let n = named["key"]
        .as_str()
        .and_then(pull_number)
        .ok_or("it is a merge that doesn't name its pull request by number")?;
    Ok(Check::Pull(repo.path, n))
}

/// The number `key` names a pull request by, written plainly: `711`,
/// `#711`, `pr-711`, `PR 711`. None for anything else, a link or a branch
/// among them.
fn pull_number(key: &str) -> Option<u64> {
    let k = key.trim().to_lowercase();
    let k = ["pull request", "pull-request", "pr"]
        .iter()
        .find_map(|w| k.strip_prefix(w))
        .unwrap_or(k.as_str())
        .trim_start_matches([' ', '#', '-']);
    if k.is_empty() || !k.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    k.parse().ok().filter(|n| *n > 0)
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
    check_of(a).is_ok()
}

/// Whether a ticket's history line says it went to Done, whatever a title
/// it quotes says.
fn says_to_done(text: &str) -> bool {
    let after = text.rsplit_once('”').map_or(text, |(_, after)| after);
    after.contains("to Done")
}

/// What Desk found that shows an assignment's work finished.
#[derive(Debug)]
pub(super) struct Finished {
    /// In words, as the person reads it.
    pub found: String,
    /// The ticket in Done that shows it, when one does.
    pub ticket: Option<Uuid>,
}

impl CrewHub {
    /// What shows the work of `a`, one of the boss `b`'s assignments, to be
    /// finished; or why Desk can't say it is.
    pub(super) async fn job_finished(&self, b: &Bound, a: &Assignment) -> Result<Finished, String> {
        match check_of(a)? {
            Check::Pull(repo, n) => {
                let found = self.pull_merged(b, &repo, n).await?;
                Ok(Finished {
                    found,
                    ticket: None,
                })
            }
            Check::Ticket(key, id) => self.ticket_finished(b, a, &key, id).await,
        }
    }

    /// That GitHub says `repo`#`n` merged, read now; or why it doesn't.
    async fn pull_merged(&self, b: &Bound, repo: &str, n: u64) -> Result<String, String> {
        let asked = json!({ "repo": repo, "number": n, "fresh": true });
        let pr = self
            .pr_tool(&b.service, &asked)
            .await
            .map_err(|why| format!("{repo}#{n} couldn't be checked: {why}"))?;
        // What Desk last read, GitHub not answering now.
        if let Some(as_of) = pr["as_of"].as_str() {
            return Err(format!(
                "{repo}#{n} couldn't be read from GitHub just now, only as Desk last saw it ({as_of})"
            ));
        }
        if pr["merged"] == true {
            let at = pr["merged_at"]
                .as_str()
                .map(|t| format!(" at {}", one_line(t, 40)))
                .unwrap_or_default();
            return Ok(format!("GitHub says {repo}#{n} merged{at}"));
        }
        let state = match pr["state"].as_str() {
            Some("open") => "still open",
            Some("closed") => "closed without merging",
            _ => "not merged",
        };
        Err(format!("GitHub says {repo}#{n} is {state}"))
    }

    /// That ticket `key` went to Done since `a` was sent; or why that isn't
    /// known.
    async fn ticket_finished(
        &self,
        b: &Bound,
        a: &Assignment,
        key: &str,
        id: Option<Uuid>,
    ) -> Result<Finished, String> {
        let unread = |why: String| format!("ticket {key} couldn't be checked: {why}");
        if id.is_none() {
            let alike = self.desk.tickets_with_key(key, |g| b.seen.sees(g)).await;
            if alike.map_err(|e| unread(e.to_string()))? > 1 {
                return Err(format!(
                    "more than one ticket has the key {key}, so Desk can't tell which it is"
                ));
            }
        }
        let t = self
            .ticket_named(key, id, Some(&b.seen))
            .await
            .map_err(unread)?
            .ticket;
        if t.state != TicketState::Done {
            return Err(format!("ticket {key} is in {}, not Done", t.state.title()));
        }
        if t.state_at <= a.sent_at {
            return Err(format!(
                "ticket {key} was in Done already when this was sent, so that doesn't show this finished"
            ));
        }
        let moved = self.moved_to_done(t.id, t.state_at).await;
        Ok(Finished {
            found: format!("ticket {key} is in Done{moved}"),
            ticket: Some(t.id),
        })
    }

    /// Who moved ticket `id` to Done at `since`, when it went there, as its
    /// history says: a boss moves tickets too, so the person sees whose
    /// word Done is. The first move kept from then on, never a later
    /// reorder, rename or change of board; nobody when that isn't known.
    async fn moved_to_done(&self, id: Uuid, since: DateTime<Utc>) -> String {
        let Ok(page) = self.desk.ticket_history(id, None, 100).await else {
            return String::new();
        };
        // Newest first: the last one not before it is the move itself.
        let moved = page
            .events
            .iter()
            .rfind(|e| e.kind == Kind::TicketMoved && e.at >= since)
            .filter(|e| says_to_done(&e.text));
        let Some(e) = moved else {
            return String::new();
        };
        let at = e.at.with_timezone(&self.desk.timezone());
        format!(
            " (moved there by {}, {})",
            one_line(&e.actor.name, 60),
            at.format("%-d %b %Y %H:%M")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A job as an order of `tool` with `input` declared it.
    fn kept(kind: &str, target: &str, key: &str, tool: &str, input: Value) -> Assignment {
        let said = Declared::Job {
            kind: kind.into(),
            target: Some(target.into()),
            key: key.into(),
        };
        let job = Job::new(kind, target, key).unwrap();
        let mut a = Assignment::new("desk", Uuid::new_v4(), "Take VEL-9 and merge #9.");
        a.job = Some(job.said());
        a.job_key = Some(job.as_key());
        let action = json!({ "tool": tool, "input": input });
        a.action = Some(with_named(action, named_as(&said, None, None).as_ref()));
        a
    }

    fn sent(kind: &str, target: &str, key: &str) -> Result<Check, String> {
        check_of(&kept(kind, target, key, "crew.nudge", json!({})))
    }

    fn handing_out(kind: &str, key: &str) -> Result<Check, String> {
        let ticket = json!({ "ticket": "ACM-3" });
        check_of(&kept(kind, "acme/web", key, "crew.assign_ticket", ticket))
    }

    #[test]
    fn a_merge_is_checked_by_its_pull_request_number_and_nothing_else() {
        let pull = |n| Ok(Check::Pull("acme/web".into(), n));
        for key in ["348", "#348", "pr-348", "PR 348", "pull request #348"] {
            assert_eq!(sent("merge", "acme/web", key), pull(348), "{key}");
        }
        for (kind, key) in [
            ("merge", "VEL-135"),
            ("merge", "the-big-one"),
            ("merge", "feat/vel-135"),
            ("merge", "https://github.com/acme/web/pull/3"),
            ("squash-merge", "VEL-135"),
            // Its one form is a number; the branch it names isn't one.
            ("merge", "v2"),
            ("merge", "r4"),
        ] {
            // Whether or not its order handed out a ticket.
            for check in [sent(kind, "acme/web", key), handing_out(kind, key)] {
                let why = check.unwrap_err();
                assert!(why.contains("by number"), "{kind} {key}: {why}");
            }
        }
    }

    #[test]
    fn a_merge_off_github_or_not_kept_as_it_was_named_is_checked_by_nothing() {
        for target in ["https://gitlab.com/acme/web", "git@gitlab.com:acme/web.git"] {
            let why = sent("merge", target, "5").unwrap_err();
            assert!(why.contains("isn't on GitHub"), "{target}: {why}");
        }
        assert!(sent("merge", "git@github.com:acme/web.git", "5").is_ok());
        assert!(sent("merge", "web", "5").is_err(), "whose isn't said");
        let mut before = kept("merge", "acme/web", "5", "crew.nudge", json!({}));
        before.action = Some(json!({ "tool": "crew.nudge", "input": {} }));
        let why = check_of(&before).unwrap_err();
        assert!(why.contains("recorded before"), "{why}");
        assert!(!checkable(&before));
        // A slash in a key makes a release no merge, and no ticket's job.
        assert!(sent("release", "acme", "merge/5").is_err());
        assert!(sent("release", "acme/web", "ticket/vel-7").is_err());
    }

    #[test]
    fn the_host_is_the_one_named_or_the_sessions_own() {
        let origin = repo_name("git@gitlab.com:acme/web.git");
        let host = |target: Option<&str>| {
            let said = Declared::Job {
                kind: "merge".into(),
                target: target.map(str::to_string),
                key: "#5".into(),
            };
            let named = named_as(&said, origin.as_ref(), None).unwrap();
            assert_eq!(named["key"], "#5");
            named["host"].as_str().unwrap().to_string()
        };
        assert_eq!(host(None), "gitlab.com");
        assert_eq!(host(Some("acme/web")), "gitlab.com", "its own repository");
        assert_eq!(host(Some("acme/api")), "github.com");
        assert_eq!(host(Some("https://github.com/acme/web")), "github.com");
        // Moved without naming it again: as the first order named it.
        let old = kept("merge", "acme/web", "PR 7", "crew.nudge", json!({}));
        let moved = named_as(&Declared::Unsaid, None, Some(&old)).unwrap();
        assert_eq!(moved["key"], "PR 7");
    }

    #[test]
    fn only_a_move_to_done_says_so() {
        for said in [
            "moved VEL-1 to Done",
            "moved VEL-1 to Done: it shipped",
            "renamed it “Ship it” and moved it to Done on VEL-1",
        ] {
            assert!(says_to_done(said), "{said}");
        }
        for said in [
            "reordered VEL-1 in Done",
            "moved VEL-1 to another group's board",
            "brought VEL-1 here from another board",
            "renamed it “Move it to Done” on VEL-1",
        ] {
            assert!(!says_to_done(said), "{said}");
        }
    }

    #[test]
    fn a_ticket_is_a_ticket_jobs_key_or_the_one_handed_out() {
        let ticket = |key: &str| Ok(Check::Ticket(key.into(), None));
        assert_eq!(sent("ticket", "acme/web", "vel-7"), ticket("VEL-7"));
        // Only a ticket job's key is read as one, however it looks.
        assert!(sent("deploy", "acme/web", "build-12").is_err());
        assert!(sent("release", "acme/web", "VEL-7").is_err());
        assert_eq!(handing_out("deploy", "build-12"), ticket("ACM-3"));
        assert!(handing_out("ticket", "the big one").is_err());
        // A session started for a ticket, whose order holds no other job.
        let mut a = Assignment::new("desk", Uuid::new_v4(), "Ticket ACM-4 is yours to work on.");
        a.action = Some(json!({ "tool": "crew.assign_ticket" }));
        assert_eq!(check_of(&a), ticket("ACM-4"));
    }
}
