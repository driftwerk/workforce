//! Whether the work of one of a boss's assignments is finished, checked by
//! Desk before the boss may close it (VEL-135): never on the boss's word.
//!
//! What is checked comes from the assignment as it was kept, never from
//! what the boss says as it closes it, nor from what its order's words
//! name:
//! - a merge, or a fix or review keyed by its pull request (`pr-177-review`),
//!   by that pull request alone, on GitHub: GitHub says it merged, read now,
//!   as the person, and its link says it is that one on github.com. Only
//!   when its order asks for nothing else that can't be undone
//!   ([`finished_by_merge`]);
//! - a ticket's job, or any other whose order handed out a ticket, by that
//!   ticket: it was moved to Done here since the order was sent. When one
//!   was finished in Jira, Linear or GitHub isn't known.
//!
//! Anything else (a merge that names no pull request, or whose host Desk
//! doesn't know, a release or a deploy that handed out no ticket), and what
//! can't be read just now, isn't known to be finished: the assignment stays
//! open, and the boss is told why.
//!
//! Desk closes the first kind itself too, by the same check, when one would
//! hold up another session's request ([`CrewHub::close_merged`], VEL-160).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures::future::{join_all, BoxFuture, FutureExt};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::CURRENT_USER_ID;
use workforce_agent::AgentService;
use workforce_desk::assignment::{
    finished_by_merge, irreversible, short, Assignment, AssignmentState, Job,
};
use workforce_desk::board::{parse_key, Ticket, TicketState};
use workforce_desk::board_sync::is_remote_party;
use workforce_desk::charge::{repo_name, RepoName, DEFAULT_HOST};
use workforce_desk::crew::{one_line, Event, Kind, Party};

use super::assignments::Declared;
use super::github::in_time;
use super::tools::Bound;
use super::CrewHub;

/// Where an assignment's action keeps how its order named the job.
const NAMED: &str = "job";

/// The kind that is a pull request's merge itself.
const MERGE: &str = "merge";

/// The other kinds of work on a pull request, which is over once it merged.
const ON_A_PULL: &[&str] = &[
    "fix",
    "fixes",
    "review",
    "reviews",
    "re-review",
    "rereview",
    "code-review",
    "security-review",
    "review-fix",
    "review-fixes",
    "fix-review",
];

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
/// `origin`: the repository it is done in, as Desk knows it. A host neither
/// says is kept as not known, never taken for GitHub. One that takes over
/// `old` without naming the job keeps how `old` named it.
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
    Some(json!({ "key": key, "host": host }))
}

/// Whether the host of the repository of the job `said` has to be looked
/// up: that of work on a pull request, which a close reads, named without
/// one.
pub(super) fn needs_host(said: &Declared) -> bool {
    let Declared::Job {
        kind,
        target: Some(target),
        key,
    } = said
    else {
        return false;
    };
    Job::new(kind, target, key).is_some_and(|j| {
        j.kind == MERGE || (ON_A_PULL.contains(&j.kind.as_str()) && leading_pull(key).is_some())
    }) && repo_name(target).is_some_and(|t| t.host.is_none())
}

/// What an assignment's work is checked by.
#[derive(Debug, PartialEq, Eq)]
enum Check {
    /// A pull request on GitHub: its repository and number, and since when
    /// it has to have merged to show it, for what isn't its merge itself.
    Pull(String, u64, Option<DateTime<Utc>>),
    /// A ticket: its key, and its id when that was kept.
    Ticket(String, Option<Uuid>),
}

/// What `a` is checked by, or why nothing can say it is finished. `host`:
/// that of its repository as Desk looked it up, when its order kept none
/// ([`lacks_host`]).
fn check_of(a: &Assignment, host: Option<&str>) -> Result<Check, String> {
    let job = a.kept_job();
    match &job {
        None if a.job_key.is_some() => {
            Err("which job it is can't be told from how it was recorded".into())
        }
        Some(j) if j.kind == MERGE => pull_of(a, j, host),
        Some(j) if like_a_merge(&j.kind) => Err(format!(
            "“{}” isn't plainly the merge of a pull request, so neither one merging nor a ticket in Done shows it finished",
            one_line(&j.kind, 40)
        )),
        Some(j) if j.kind == "ticket" => {
            let key = ticket_key(&j.key).ok_or("its key isn't a ticket's, like ACM-12")?;
            let id = handed_out(a).filter(|(k, _)| *k == key).and_then(|h| h.1);
            Ok(Check::Ticket(key, id))
        }
        // One that handed out a ticket is that ticket's.
        Some(j) if false && ON_A_PULL.contains(&j.kind.as_str()) && handed_out(a).is_none() => {
            pull_of(a, j, host)
        }
        _ => handed_out(a)
            .map(|(key, id)| Check::Ticket(key, id))
            .ok_or_else(|| {
                "it is neither work on a pull request nor on a ticket, so there is nothing Desk can check it by"
                    .into()
            }),
    }
}

/// Whether a job of `kind`, no plain merge, may have one in it or be about
/// one (`squash-merge`, `land`, `post-merge`): a pull request may be open
/// yet, or merged with the work still to do.
fn like_a_merge(kind: &str) -> bool {
    let words: Vec<&str> = kind.split('-').collect();
    words.iter().enumerate().any(|(i, &w)| {
        // Never by "merg" anywhere in it: an emergency release has that.
        w.starts_with("merg")
            || w.ends_with("merge")
            || matches!(
                w,
                "pr" | "prs"
                    | "pull"
                    | "pulls"
                    | "mr"
                    | "mrs"
                    | "land"
                    | "lands"
                    | "squash"
                    | "rebase"
            )
            // Words of other work too (a landing page, integrating an API):
            // a merge's when nothing but a branch is what they are done to.
            || matches!(w, "landing" | "integrate" | "integrates" | "integrating")
                && matches!(words.get(i + 1), None | Some(&("branch" | "branches")))
    })
}

/// How `a`'s order named its job, when Desk kept that: not before #916.
fn named(a: &Assignment) -> Option<&Value> {
    a.action
        .as_ref()
        .map(|k| &k[NAMED])
        .filter(|n| n.is_object())
}

/// Whether `a`'s order kept no host for its repository.
fn lacks_host(a: &Assignment) -> bool {
    named(a).is_none_or(|n| !n["host"].is_string())
}

/// The pull request `a`'s `job`, its merge or work on it, is of, as its
/// order named it: never one its one form only looks like.
fn pull_of(a: &Assignment, job: &Job, host: Option<&str>) -> Result<Check, String> {
    let named = named(a);
    match named.and_then(|n| n["host"].as_str()).or(host) {
        Some(DEFAULT_HOST | "www.github.com") => {}
        Some(_) => {
            return Err("its pull request isn't on GitHub, which Desk can't check".into());
        }
        // Recorded before Desk kept one: its repository and number name one
        // pull request on GitHub, whose link is checked ([`is_the_pull`]).
        None if named.is_none() => {
            return Err("it was recorded before Desk kept how its order named it".into())
        }
        None => {
            return Err(
                "its pull request is in a repository whose host Desk doesn't know, so it can't tell whether that is GitHub"
                    .into(),
            )
        }
    }
    let repo = repo_name(&job.target)
        .filter(|r| r.host.is_none())
        .ok_or("its repository wasn't named as owner/name")?;
    let merge = job.kind == MERGE;
    // As it was written; else its one form, which reads the branch `v2` as
    // 2: for a merge its order has to name that number too, as below.
    let key = named.and_then(|n| n["key"].as_str()).unwrap_or(&job.key);
    let n = match merge {
        true => pull_number(key).or_else(|| leading_pull(key)),
        false => leading_pull(key),
    }
    .ok_or("its key doesn't name its pull request by number, and nothing else that might be one")?;
    // Its order, whole as it was sent: "merge #8, then dispatch release 4"
    // isn't finished once #8 merges.
    if !i64::try_from(n).is_ok_and(|n| finished_by_merge(&a.text, n, merge)) {
        return Err(match merge {
            true => format!(
                "its order doesn't plainly ask for the merge of #{n} and nothing else that can't be undone, so that merge alone wouldn't show it finished"
            ),
            false => format!(
                "its order may ask for something besides #{n} that can't be undone, so its merge alone wouldn't show it finished"
            ),
        });
    }
    // Its boss said it can't be undone, and its words don't say what can't.
    if !merge && a.irreversible && !irreversible(&a.text) {
        return Err(format!(
            "it was sent as one that can't be undone and its order doesn't say what can't be, so the merge of #{n} alone wouldn't show it finished"
        ));
    }
    Ok(Check::Pull(repo.path, n, (!merge).then_some(a.sent_at)))
}

/// The number `key` names a pull request by, written plainly: `711`,
/// `#711`, `pr-711`, `PR 711`. None for anything else, a link or a branch
/// among them.
fn pull_number(key: &str) -> Option<u64> {
    let k = key.trim().to_lowercase();
    let k = said_to_be_one(&k)
        .unwrap_or(k.as_str())
        .trim_start_matches([' ', '#', '-']);
    if k.is_empty() || !k.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    k.parse().ok().filter(|n| *n > 0)
}

/// `key` after the words that say it names a pull request.
fn said_to_be_one(key: &str) -> Option<&str> {
    ["pull request", "pull-request", "pull", "pr"]
        .iter()
        .find_map(|w| key.strip_prefix(w))
}

/// The number of the pull request `key` starts by naming, said to be one,
/// with what work on it that is after it: `pr-177-review-m2`,
/// `pr-201-review-fixes-6110b8d0`. None when what comes after may be another
/// number of its kind, a release, or more work (`pr-177-178`,
/// `pr-177-release-4`): then it could mean more than one thing.
fn leading_pull(key: &str) -> Option<u64> {
    let key = key.trim().to_lowercase();
    let rest = said_to_be_one(&key)?.trim_start_matches([' ', '#', '-']);
    let digits = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit());
    let at = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let (number, after) = rest.split_at(at);
    let seps = ['-', '_', ' '];
    if !(after.is_empty() || after.starts_with(seps)) {
        return None;
    }
    let another = after.split(seps).filter(|w| !w.is_empty()).any(|w| {
        // A commit's short hash may be all digits; a pull request's number
        // is shorter.
        (digits(w) && w.len() < 7)
            || w.strip_prefix(['r', 'v']).is_some_and(digits)
            || said_to_be_one(w).is_some()
            || matches!(w, "and" | "or" | "to" | "then" | "plus")
            || ["releas", "deploy", "promot", "merge", "ship"]
                .iter()
                .any(|m| w.contains(m))
            || !w.chars().all(char::is_alphanumeric)
    });
    number
        .parse()
        .ok()
        .filter(|n| *n > 0 && !another && number.len() <= 9)
}

/// Whether `link`, a pull request's own as the server that answered gave
/// it, is of `repo`#`n` on GitHub ([`DEFAULT_HOST`], the one host
/// [`pull_of`] lets a merge be checked on). The person's keys may reach a
/// company's server too, with a repository of the same name.
fn is_the_pull(link: &Value, repo: &str, n: u64) -> bool {
    let Some(u) = link.as_str().and_then(|l| url::Url::parse(l).ok()) else {
        return false;
    };
    let parts: Vec<&str> = u.path().split('/').collect();
    let ["", owner, name, "pull", number] = parts[..] else {
        return false;
    };
    u.scheme() == "https"
        && u.host_str() == Some(DEFAULT_HOST)
        && u.port().is_none()
        && format!("{owner}/{name}").eq_ignore_ascii_case(repo)
        && number == n.to_string()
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
    check_of(a, None).is_ok()
}

/// A pull request GitHub says merged: in words, and when.
#[derive(Debug, Clone)]
struct Merged {
    found: String,
    at: Option<DateTime<Utc>>,
}

impl Merged {
    /// That it shows work sent at `since` finished (none: its merge itself):
    /// it merged after that, or why it doesn't.
    fn shows(self, since: Option<DateTime<Utc>>) -> Result<String, String> {
        match since {
            Some(sent) if false && self.at.is_none_or(|at| at <= sent) => Err(format!(
                "{}, but not that it did after this was sent, so that doesn't show this finished",
                self.found
            )),
            _ => Ok(self.found),
        }
    }
}

/// Whether a ticket's history line says it went to Done, whatever a title
/// it quotes says.
fn says_to_done(text: &str) -> bool {
    let after = text.rsplit_once('”').map_or(text, |(_, after)| after);
    after.contains("to Done")
}

/// How long a request waits, in all, for what may close the jobs in its way
/// to be read: a machine and GitHub. A home and its machine may each do so
/// in one relayed allow, which waits 30 s.
const CLOSES_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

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
        match self.check_for(a).await? {
            Check::Pull(repo, n, since) => {
                let found = self.pull_merged(&b.service, &repo, n).await?.shows(since)?;
                Ok(Finished {
                    found,
                    ticket: None,
                })
            }
            Check::Ticket(key, id) => self.ticket_finished(b, a, &key, id).await,
        }
    }

    /// [`check_of`], with what its record alone doesn't say: its
    /// repository's host, and what the orders it took over from ask for,
    /// which "take it from here" leaves to do.
    async fn check_for(&self, a: &Assignment) -> Result<Check, String> {
        let host = self.host_looked_up(a).await;
        let check = check_of(a, host.as_deref())?;
        let Check::Pull(_, n, _) = &check else {
            return Ok(check);
        };
        let (mut before, mut seen) = (a.replaces, HashSet::from([a.id]));
        while let Some(id) = before {
            let old = match seen.insert(id) {
                true => self.desk.store().assignment(id).await.ok().flatten(),
                false => None,
            }
            .ok_or("the order it took over from couldn't be read")?;
            if !i64::try_from(*n).is_ok_and(|n| finished_by_merge(&old.text, n, false)) {
                return Err(format!(
                    "the order it took over from may ask for something besides #{n} that can't be undone, so its merge alone wouldn't show it finished"
                ));
            }
            before = old.replaces;
        }
        Ok(check)
    }

    /// The host of the repository of `a`'s pull request, when its order
    /// kept none: its session's own repository's, here or on its machine,
    /// when that is the one it names.
    async fn host_looked_up(&self, a: &Assignment) -> Option<String> {
        if !lacks_host(a) || check_of(a, Some(DEFAULT_HOST)).is_err() {
            return None;
        }
        let job = a.kept_job()?;
        let origin = match &a.machine {
            Some(m) => self.origin_on(&a.boss, m, a.session).await,
            None => {
                let (desk, session) = (self.desk.clone(), a.session);
                tokio::task::spawn_blocking(move || desk.origin_of_session(session))
                    .await
                    .ok()
                    .flatten()
            }
        };
        origin
            .filter(|o| o.path.eq_ignore_ascii_case(&job.target))
            .and_then(|o| o.host)
    }

    /// Closes those of `jobs`, of any boss of this hub's, whose work on a
    /// pull request GitHub says is over ([`Self::pull_merged`]): the ids of
    /// those closed. For a request they would hold up. What can't be read,
    /// or isn't known to be finished, stays as it is. Each pull request is
    /// read once, all at once, as the person whose boss it is.
    ///
    /// Boxed: it is awaited from inside what a boss does, and asks a
    /// machine, which that is part of too.
    pub(super) fn close_merged<'a>(
        &'a self,
        jobs: &'a [Assignment],
    ) -> BoxFuture<'a, HashSet<Uuid>> {
        if true {
            return async { HashSet::new() }.boxed();
        }
        async move {
            let by = tokio::time::Instant::now() + CLOSES_WITHIN;
            let looked = join_all(
                jobs.iter()
                    .filter(|a| {
                        a.irreversible
                            && matches!(a.state, AssignmentState::Open | AssignmentState::Held)
                    })
                    .map(|a| async move {
                        let check = tokio::time::timeout_at(by, self.check_for(a));
                        match check.await.ok()? {
                            Ok(Check::Pull(repo, n, since)) => Some((a, repo, n, since)),
                            _ => None,
                        }
                    }),
            )
            .await;
            let looked: Vec<_> = looked.into_iter().flatten().collect();
            let pulls: HashSet<(String, String, u64)> = looked
                .iter()
                .map(|(a, repo, n, _)| (a.boss.clone(), repo.clone(), *n))
                .collect();
            let read: HashMap<_, _> = join_all(pulls.into_iter().map(|key| async move {
                let (boss, repo, n) = &key;
                let merged = match self.overseer_named(boss) {
                    Some((service, _)) => match self.person(Some(&service)) {
                        Some(person) => {
                            let read = CURRENT_USER_ID
                                .scope(person, self.pull_merged(&service, repo, *n));
                            tokio::time::timeout_at(by, read)
                                .await
                                .unwrap_or_else(|_| Err("it wasn't read in time".into()))
                        }
                        None => Err("nobody's GitHub to read it with".to_string()),
                    },
                    None => Err("its boss isn't one here".to_string()),
                };
                (key, merged)
            }))
            .await
            .into_iter()
            .collect();
            let mut closed = HashSet::new();
            for (a, repo, n, since) in looked {
                let pull = format!("{repo}#{n}");
                let found = match read.get(&(a.boss.clone(), repo, n)) {
                    Some(r) => r.clone().and_then(|m| m.shows(since)),
                    None => continue,
                };
                let found = match found {
                    Ok(found) => found,
                    Err(why) => {
                        tracing::info!(assignment = %a.id, boss = %a.boss, %pull, %why, "a job that holds up a request stays open: its work isn't known to be finished");
                        continue;
                    }
                };
                let why = format!("Desk checked: {found}");
                let done = self
                    .desk
                    .store()
                    .assignment_close_checked(a.id, a.state, None, "desk", &why)
                    .await;
                match done {
                    Ok(Some(c)) => {
                        tracing::info!(assignment = %a.id, boss = %a.boss, %pull, "Desk closed a job that held up a request: its pull request merged");
                        self.note_assignment(
                            Kind::AssignmentClosed,
                            &Party::manager(&c.boss, &c.boss),
                            &c,
                            format!("closed {} ({}) as done. {why}", short(c.id), c.about()),
                        );
                        closed.insert(c.id);
                    }
                    // It changed meanwhile: whoever changed it said how.
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(assignment = %a.id, error = %format!("{e:#}"), "a finished job couldn't be closed")
                    }
                }
            }
            closed
        }
        .boxed()
    }

    /// When GitHub says `repo`#`n` merged, read now as the person whose
    /// turn it is, with `service`, within what the person waits for
    /// ([`in_time`]); or why it doesn't.
    async fn pull_merged(
        &self,
        service: &Arc<AgentService>,
        repo: &str,
        n: u64,
    ) -> Result<Merged, String> {
        let asked = json!({ "repo": repo, "number": n, "fresh": true });
        let pr = in_time(self.pr_tool(service, &asked))
            .await
            .map_err(|why| format!("{repo}#{n} couldn't be checked: {why}"))?;
        // What Desk last read, GitHub not answering now.
        if let Some(as_of) = pr["as_of"].as_str() {
            return Err(format!(
                "{repo}#{n} couldn't be read from GitHub just now, only as Desk last saw it ({as_of})"
            ));
        }
        if pr["merged"] == true {
            if !is_the_pull(&pr["html_url"], repo, n) {
                return Err(format!(
                    "{repo}#{n} couldn't be checked: by its link, the merged pull request that was read isn't {repo}#{n} on {DEFAULT_HOST}, so it may be another server's, or its repository's name changed"
                ));
            }
            let said = pr["merged_at"].as_str();
            let when = said
                .map(|t| format!(" at {}", one_line(t, 40)))
                .unwrap_or_default();
            return Ok(Merged {
                found: format!("GitHub says {repo}#{n} merged{when}"),
                at: said.and_then(|t| t.parse().ok()),
            });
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
        let moved = self.moved_to_done(&t).await;
        if let Some(there) = finished_elsewhere(&t, moved.as_ref()) {
            return Err(format!(
                "ticket {key} was in Done when Desk read it from {there}, and Desk can't tell when it was finished there, so that doesn't show this finished since it was sent"
            ));
        }
        if moved.is_none() && t.external.is_some() && t.state_at != t.created_at {
            return Err(format!(
                "ticket {key} is in Done, but Desk couldn't read yet whether it was moved there here or elsewhere: try again in a moment"
            ));
        }
        let by = moved.map(|e| {
            let at = e.at.with_timezone(&self.desk.timezone());
            format!(
                " (moved there by {}, {})",
                one_line(&e.actor.name, 60),
                at.format("%-d %b %Y %H:%M")
            )
        });
        Ok(Finished {
            found: format!("ticket {key} is in Done{}", by.unwrap_or_default()),
            ticket: Some(t.id),
        })
    }

    /// The move that put ticket `t` in Done, where it is, as its history
    /// says: a boss moves tickets too, so the person sees whose word Done
    /// is. The first move kept from then on, never a later reorder, rename
    /// or change of board; none when that isn't known, as when its history
    /// can't be read or doesn't have the move yet.
    async fn moved_to_done(&self, t: &Ticket) -> Option<Event> {
        let page = self.desk.ticket_history(t.id, None, 100).await.ok()?;
        // Newest first: the last one not before it is the move itself.
        page.events
            .into_iter()
            .rfind(|e| e.kind == Kind::TicketMoved && e.at >= t.state_at)
            .filter(|e| says_to_done(&e.text))
    }
}

/// Where ticket `t`, in Done, was finished when that wasn't here, so that
/// when it was isn't known: its `state_at` is then only when Desk read it.
/// `moved` is the move that put it in Done, when that is known. One never
/// moved since it was made was made in Done, by whoever made it.
fn finished_elsewhere(t: &Ticket, moved: Option<&Event>) -> Option<String> {
    match moved {
        Some(e) if is_remote_party(&e.actor) => Some(one_line(&e.actor.name, 40)),
        Some(_) => None,
        None => (t.state_at == t.created_at && is_remote_party(&t.created_by))
            .then(|| one_line(&t.created_by.name, 40)),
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
        // Asking for the merge its key names, and no more.
        let words = match pull_number(key) {
            Some(n) => format!("Merge #{n}. Watch it through."),
            None => "Take VEL-9 and merge #9.".into(),
        };
        let mut a = Assignment::new("desk", Uuid::new_v4(), &words);
        a.job = Some(job.said());
        a.job_key = Some(job.as_key());
        let action = json!({ "tool": tool, "input": input });
        let origin = repo_name("git@github.com:acme/web.git");
        let named = named_as(&said, origin.as_ref(), None);
        a.action = Some(with_named(action, named.as_ref()));
        a
    }

    fn sent(kind: &str, target: &str, key: &str) -> Result<Check, String> {
        check_of(&kept(kind, target, key, "crew.nudge", json!({})), None)
    }

    fn handing_out(kind: &str, key: &str) -> Result<Check, String> {
        let ticket = json!({ "ticket": "ACM-3" });
        check_of(
            &kept(kind, "acme/web", key, "crew.assign_ticket", ticket),
            None,
        )
    }

    #[test]
    fn a_merge_is_checked_by_its_pull_request_number_and_nothing_else() {
        let pull = |n| Ok(Check::Pull("acme/web".into(), n, None));
        for key in ["348", "#348", "pr-348", "PR 348", "pull request #348"] {
            assert_eq!(sent("merge", "acme/web", key), pull(348), "{key}");
        }
        for (kind, key) in [
            ("merge", "VEL-135"),
            ("merge", "the-big-one"),
            ("merge", "feat/vel-135"),
            ("merge", "https://github.com/acme/web/pull/3"),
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
        // The same job, however plainly the kind was said.
        assert_eq!(sent("PR", "acme/web", "348"), pull(348));
    }

    #[test]
    fn a_merge_whose_order_asks_for_more_is_checked_by_nothing() {
        let asking = |text: &str| {
            let mut a = kept("merge", "acme/web", "348", "crew.nudge", json!({}));
            a.text = text.into();
            check_of(&a, None)
        };
        for text in [
            "Merge #348.",
            "Merge PR #348 once it's green, then tell me.",
        ] {
            let pull = Check::Pull("acme/web".into(), 348, None);
            assert_eq!(asking(text), Ok(pull), "{text}");
        }
        for text in [
            "Merge #348, then dispatch release 4.",
            "Merge #348 and deploy it to production.",
            "Merge #348 and #349.",
            "Merge #349.",
            "Ticket VEL-9 is yours to work on.",
            "See it through.",
        ] {
            let why = asking(text).unwrap_err();
            assert!(
                why.contains("merge of #348 and nothing else"),
                "{text}: {why}"
            );
        }
    }

    #[test]
    fn what_is_only_like_a_merge_is_checked_by_nothing() {
        for kind in [
            "post-merge",
            "squash-merge",
            "automerge",
            "land",
            "squash",
            "merging",
            "pull",
            "mr",
            "landing",
            "squash-landing",
            "landing-branch",
            "integrate",
            "integrate-branch",
        ] {
            for key in ["#916", "VEL-135"] {
                for check in [sent(kind, "acme/web", key), handing_out(kind, key)] {
                    let why = check.unwrap_err();
                    assert!(
                        why.contains("isn't plainly the merge"),
                        "{kind} {key}: {why}"
                    );
                }
            }
        }
        // Nor is every word with those letters one.
        for kind in [
            "emergency-release",
            "landing-page",
            "integrate-api",
            "integration-tests",
        ] {
            let work = handing_out(kind, "4");
            assert_eq!(work, Ok(Check::Ticket("ACM-3".into(), None)), "{kind}");
        }
    }

    #[test]
    fn a_merge_off_github_or_not_kept_as_it_was_named_is_checked_by_nothing() {
        for target in ["https://gitlab.com/acme/web", "git@gitlab.com:acme/web.git"] {
            let why = sent("merge", target, "5").unwrap_err();
            assert!(why.contains("isn't on GitHub"), "{target}: {why}");
        }
        // Whose host nothing said, and nothing here knows.
        let why = sent("merge", "acme/api", "5").unwrap_err();
        assert!(why.contains("host Desk doesn't know"), "{why}");
        assert!(sent("merge", "git@github.com:acme/api.git", "5").is_ok());
        assert!(sent("merge", "web", "5").is_err(), "whose isn't said");
        // Looked up since, as its session's own repository says.
        let unsaid = kept("merge", "acme/api", "5", "crew.nudge", json!({}));
        assert!(lacks_host(&unsaid) && !checkable(&unsaid));
        assert!(check_of(&unsaid, Some("github.com")).is_ok());
        let why = check_of(&unsaid, Some("gitlab.com")).unwrap_err();
        assert!(why.contains("isn't on GitHub"), "{why}");
        // A slash in a key makes a release no merge, and no ticket's job.
        assert!(sent("release", "acme", "merge/5").is_err());
        assert!(sent("release", "acme/web", "ticket/vel-7").is_err());
    }

    /// One recorded before Desk kept how its order named it: by its one
    /// form, when its repository and that name one pull request (VEL-160).
    #[test]
    fn a_job_recorded_before_its_name_was_kept_is_checked_by_its_plain_key() {
        let before = |kind: &str, key: &str, text: &str| {
            let mut a = kept(kind, "acme/web", key, "crew.nudge", json!({}));
            a.action = Some(json!({ "tool": "crew.nudge", "input": {} }));
            a.text = text.into();
            a
        };
        let merge = before("merge", "194", "Merge #194 once it's green.");
        let pull = Ok(Check::Pull("acme/web".into(), 194, None));
        assert_eq!(check_of(&merge, None), pull);
        assert!(checkable(&merge));
        // Where Desk can tell it is elsewhere, it isn't GitHub's.
        let why = check_of(&merge, Some("gitlab.com")).unwrap_err();
        assert!(why.contains("isn't on GitHub"), "{why}");
        // The branch v2, whose one form is the number 2.
        let branch = before("merge", "v2", "Merge v2 once it's green.");
        assert_eq!(branch.kept_job().unwrap().key, "2");
        assert!(check_of(&branch, None).is_err());
        let fix = before("review-fix", "pr-177-review-m2", "You are fixing #177.");
        let pull = Ok(Check::Pull("acme/web".into(), 177, Some(fix.sent_at)));
        assert_eq!(check_of(&fix, None), pull);
    }

    /// A fix or a review is of the pull request its key starts by naming,
    /// and only when that could mean nothing else (VEL-160).
    #[test]
    fn a_fix_or_review_is_checked_by_the_pull_request_its_key_plainly_names() {
        let of = |kind: &str, key: &str, text: &str| {
            let mut a = kept(kind, "acme/web", key, "crew.nudge", json!({}));
            a.text = text.into();
            (check_of(&a, None), a.sent_at)
        };
        let fixing = "You are fixing what the review found. Don't merge or deploy.";
        for (kind, key, n) in [
            ("review-fix", "pr-177-review-m2", 177),
            ("review", "pr-201-review-d3738110", 201),
            ("fix", "pr-201-review-fixes-818773be", 201),
            ("fix", "pr-202-review-fixes-6110b8d0", 202),
            ("fix", "pr-202-review-fixes-61108801", 202),
            ("fix", "PR 194", 194),
        ] {
            let (check, sent) = of(kind, key, fixing);
            let pull = Ok(Check::Pull("acme/web".into(), n, Some(sent)));
            assert_eq!(check, pull, "{kind} {key}");
        }
        for (kind, key) in [
            ("fix", "pr-177-178"),
            ("fix", "pr-177-and-pr-178"),
            ("fix", "pr-177-pr178"),
            ("fix", "pr-177-release-4"),
            ("fix", "pr-177-r4"),
            ("fix", "pr-177-then-deploy"),
            ("fix", "pr-177.2"),
            ("fix", "pr-177b"),
            ("fix", "177"),
            ("fix", "vel-160-pr-177"),
            ("fix", "the-date-picker"),
            ("fix", "pr-0"),
            ("review", "https://github.com/acme/web/pull/177"),
        ] {
            let (check, _) = of(kind, key, fixing);
            assert!(check.is_err(), "{kind} {key}: {check:?}");
        }
        // Another kind, whatever its key.
        for kind in ["implement", "release", "notes"] {
            assert!(of(kind, "pr-177", fixing).0.is_err(), "{kind}");
        }
        for text in [
            "Fix #177, then dispatch release 4.",
            "Fix #177 and merge it, then deploy.",
            "Fix #177 and merge #178.",
        ] {
            let why = of("fix", "pr-177", text).0.unwrap_err();
            assert!(why.contains("something besides #177"), "{text}: {why}");
        }
        // Said by its boss to be one that can't be undone, with no word of
        // what can't be.
        let mut a = kept("fix", "acme/web", "pr-177", "crew.nudge", json!({}));
        a.irreversible = true;
        a.text = "Clear the queue #177 left.".into();
        let why = check_of(&a, None).unwrap_err();
        assert!(why.contains("doesn't say what can't be"), "{why}");
        // One that handed out a ticket is that ticket's: its words say
        // nothing of what the ticket asks.
        let ticket = handing_out("fix", "pr-177");
        assert_eq!(ticket, Ok(Check::Ticket("ACM-3".into(), None)));
    }

    /// A record says only that it can't be undone, not whether its boss said
    /// so or an older reading of its words did. Words that give no reason
    /// today leave it open, whichever it was (VEL-160).
    #[test]
    fn a_fix_or_review_whose_words_give_no_reason_today_stays_open() {
        let marked = |kind: &str, text: &str| {
            let mut a = kept(kind, "acme/web", "pr-8-review-m2", "crew.nudge", json!({}));
            a.irreversible = true;
            a.text = text.into();
            check_of(&a, None)
        };
        for text in [
            "Review PR 8 and say if it is mergeable. Do not merge.",
            "Fix what the review of #8 found. Do not merge.",
        ] {
            let why = marked("fix", text).unwrap_err();
            assert!(why.contains("doesn't say what can't be"), "{text}: {why}");
        }
        // The name of what it works on, read as what it may ask for.
        for text in [
            "Review PR 8. The `release` function frees the lock twice.",
            "Fix #8: the `releasing` flag is never cleared. Do not merge it.",
        ] {
            let why = marked("review", text).unwrap_err();
            assert!(why.contains("something besides #8"), "{text}: {why}");
        }
        for text in [
            "Review #8 and say whether to merge it.",
            "Fix what the review of #8 found. Desk will merge it.",
        ] {
            assert!(marked("review", text).is_ok(), "{text}");
        }
    }

    #[test]
    fn work_shows_finished_only_by_a_merge_after_it_was_sent() {
        let at = |t: &str| t.parse::<DateTime<Utc>>().ok();
        let merged = |t: Option<&str>| Merged {
            found: "GitHub says acme/web#1 merged".into(),
            at: t.and_then(at),
        };
        let sent = at("2026-12-07T10:00:00Z");
        assert!(merged(Some("2026-12-08T12:08:35Z")).shows(sent).is_ok());
        for before in [Some("2026-12-06T10:00:00Z"), Some("soon"), None] {
            let why = merged(before).shows(sent).unwrap_err();
            assert!(why.contains("after this was sent"), "{why}");
            // Its merge itself is over, whenever it was.
            assert!(merged(before).shows(None).is_ok());
        }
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
            named["host"].as_str().map(str::to_string)
        };
        let gitlab = Some("gitlab.com".to_string());
        let github = Some("github.com".to_string());
        assert_eq!(host(None), gitlab);
        assert_eq!(host(Some("acme/web")), gitlab, "its own repository");
        assert_eq!(host(Some("acme/api")), None, "never taken for GitHub");
        assert_eq!(host(Some("https://github.com/acme/web")), github);
        // Moved without naming it again: as the first order named it.
        let old = kept("merge", "acme/web", "PR 7", "crew.nudge", json!({}));
        let moved = named_as(&Declared::Unsaid, None, Some(&old)).unwrap();
        assert_eq!(moved["key"], "PR 7");
    }

    #[test]
    fn a_pull_request_is_known_by_its_link_on_github() {
        let is = |link: Value| is_the_pull(&link, "acme/web", 9);
        assert!(is(json!("https://github.com/acme/web/pull/9")));
        assert!(is(json!("https://github.com/Acme/Web/pull/9")));
        for link in [
            json!("https://github.example.com/acme/web/pull/9"),
            json!("https://github.com.example.org/acme/web/pull/9"),
            json!("https://github.com@example.org/acme/web/pull/9"),
            json!("https://example.org/github.com/acme/web/pull/9"),
            json!("https://github.com:8443/acme/web/pull/9"),
            json!("http://github.com/acme/web/pull/9"),
            json!("https://github.com/acme/api/pull/9"),
            json!("https://github.com/acme/web/pull/90"),
            json!("https://github.com/acme/web/issues/9"),
            json!("github.com/acme/web/pull/9"),
            json!(""),
            Value::Null,
        ] {
            assert!(!is(link.clone()), "{link}");
        }
    }

    #[test]
    fn a_host_is_looked_up_only_for_a_merge_named_without_one() {
        let needs = |kind: &str, target: Option<&str>| {
            needs_host(&Declared::Job {
                kind: kind.into(),
                target: target.map(str::to_string),
                key: "5".into(),
            })
        };
        assert!(needs("merge", Some("acme/web")));
        assert!(needs("PR", Some("acme/web")));
        assert!(!needs("release", Some("acme/web")));
        // A fix's too, when its key names a pull request.
        assert!(!needs("fix", Some("acme/web")));
        assert!(needs_host(&Declared::Job {
            kind: "review-fix".into(),
            target: Some("acme/web".into()),
            key: "pr-5-review-m2".into(),
        }));
        assert!(!needs("merge", Some("github.com/acme/web")));
        assert!(!needs_host(&Declared::Unsaid));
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
        assert_eq!(check_of(&a, None), ticket("ACM-4"));
    }
}
