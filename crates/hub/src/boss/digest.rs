//! A session's turn kept once as a short card (DW-1180). Desk writes its
//! whole reply and the facts read from it by rule in the change's own
//! transaction; the light model makes its card off the person's path, on
//! any replica ([`Digester`]). A round shows the card in place of the
//! reply, the whole a `crew.read` away, and a channel tells main of it only
//! when it needs the person or changes the plan ([`escalation`]); Watch
//! acts on it itself.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use eyre::Result;
use regex::Regex;
use uuid::Uuid;
use workforce_common::oversight::Cadence;
use workforce_desk::boss_notice::{Happened, CLOSED_IN_TERMINAL};
use workforce_desk::model::SessionView;

use super::channels::Event;
use super::store::{
    BossStore, Digest, DigestState, Facts, NewDigest, NewNotice, Notice, NoticeKind, Outcome,
    TurnDigest,
};
use super::work::clip;
use crate::desk_crew::reported;

mod digester;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use digester::Carding;
pub(crate) use digester::{wake, Digester, HubCarding};

/// How long a round waits for a card on its way before it shows the facts.
pub(crate) const DIGEST_WAIT: Duration = Duration::from_secs(20);
/// The most characters of a card's own words: the rest is `crew.read`'s.
const CARD_BODY: usize = 420;
const HEADLINE_CHARS: usize = 160;
const CARD_HEADLINE_CHARS: usize = 120;
const QUESTIONS: usize = 5;
const QUESTION_CHARS: usize = 300;
const FILES: usize = 20;
const DID: usize = 5;
const CHANGED: usize = 8;
const LISTED: usize = 5;
const ITEM_CHARS: usize = 200;
/// The headline of a turn that ended with no words.
const NO_REPLY: &str = "no reply heard";
/// Said where a card lists nothing.
const NONE: &str = "—";

static SENTENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.!?](\s|$)").expect("sentence regex"));
static PR_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://github\.com/[\w.-]+/[\w.-]+/pull/\d+").expect("pull request url regex")
});
static PR_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:PR|pull request)\s*#(\d+)|#(\d+)\s+(?:PR|pull request)\b")
        .expect("pull request number regex")
});
static TICKET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Z][A-Z0-9]{1,9}-\d+\b").expect("ticket regex"));
static FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"`([^`\s]*[\w/]\.[A-Za-z0-9]{1,10})`").expect("backticked path regex")
});
static PERSON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(person|user|human)\b").expect("person regex"));

/// The outcome a change's `happened` ends its session's turn with, the most
/// telling first: none when it ended no turn.
pub(crate) fn outcome<'a>(happened: &'a [Happened]) -> Option<(Outcome, Option<&'a str>)> {
    let of = |h: &'a Happened| match h {
        Happened::Asked(_) => Some((0, Outcome::Asked, None)),
        Happened::Failed => Some((1, Outcome::Failed, None)),
        Happened::Stopped(why) => Some((2, Outcome::Stopped, Some(why.as_str()))),
        Happened::Finished => Some((3, Outcome::Finished, None)),
        Happened::PersonSaid(_) => None,
    };
    happened
        .iter()
        .filter_map(of)
        .min_by_key(|(rank, ..)| *rank)
        .map(|(_, outcome, why)| (outcome, why))
}

/// What a turn of `view` that ended as `outcome` (stopped saying `why`),
/// on `reply`, says by rule, its ticket `ticket`; `persons` when the
/// person has been in it lately.
pub(crate) fn facts(
    view: &SessionView,
    reply: &str,
    ticket: Option<&(String, String)>,
    (outcome, why): (Outcome, Option<&str>),
    persons: bool,
) -> Facts {
    let failure = match outcome {
        Outcome::Failed => Some(
            view.failed
                .clone()
                .unwrap_or_else(|| "its turn failed".into()),
        ),
        Outcome::Stopped => why.map(str::to_string),
        Outcome::Finished | Outcome::Asked => None,
    };
    Facts {
        label: view.label().to_string(),
        headline: headline(reply),
        branch: view.branch.clone(),
        ticket: ticket.cloned(),
        prs: unique(
            PR_URL
                .find_iter(reply)
                .map(|m| m.as_str().to_string())
                .chain(PR_NUMBER.captures_iter(reply).filter_map(|c| {
                    c.get(1)
                        .or_else(|| c.get(2))
                        .map(|n| format!("#{}", n.as_str()))
                })),
            usize::MAX,
        ),
        tickets: unique(
            TICKET.find_iter(reply).map(|m| m.as_str().to_string()),
            usize::MAX,
        ),
        files: unique(
            FILE.captures_iter(reply)
                .filter_map(|c| c.get(1).map(|m| m.as_str().to_string())),
            FILES,
        ),
        questions: reply
            .lines()
            .map(str::trim)
            .filter(|l| l.ends_with('?'))
            .take(QUESTIONS)
            .map(|q| clip(q, QUESTION_CHARS))
            .collect(),
        waits_on: usize::try_from(view.waiting_on()).unwrap_or(usize::MAX),
        failure,
        persons,
        by_person: why == Some(CLOSED_IN_TERMINAL),
    }
}

/// The first sentence of `reply` with words in it.
fn headline(reply: &str) -> String {
    reply
        .lines()
        .map(|l| l.trim().trim_start_matches(['#', '*', '-', '>']).trim())
        .find(|l| !l.is_empty())
        .map_or_else(
            || NO_REPLY.to_string(),
            |line| {
                let end = SENTENCE.find(line).map_or(line.len(), |m| m.start() + 1);
                clip(&line[..end], HEADLINE_CHARS)
            },
        )
}

/// `found`, each once in the order first found, at most `most`.
fn unique(found: impl Iterator<Item = String>, most: usize) -> Vec<String> {
    found
        .fold(Vec::new(), |mut kept: Vec<String>, f| {
            if !kept.contains(&f) {
                kept.push(f);
            }
            kept
        })
        .into_iter()
        .take(most)
        .collect()
}

/// `card` held to what the light model may say: its headline and lists cut
/// to their bounds.
pub(crate) fn bounded(card: Digest) -> Digest {
    let listed = |items: Vec<String>, most: usize| -> Vec<String> {
        items
            .iter()
            .map(|i| clip(i, ITEM_CHARS))
            .filter(|i| !i.is_empty())
            .take(most)
            .collect()
    };
    Digest {
        headline: clip(&one_line(&card.headline), CARD_HEADLINE_CHARS),
        did: listed(card.did, DID),
        changed: listed(card.changed, CHANGED),
        asks: listed(card.asks, LISTED),
        blockers: listed(card.blockers, LISTED),
        failures: listed(card.failures, LISTED),
        next: card
            .next
            .map(|n| clip(&n, ITEM_CHARS))
            .filter(|n| !n.is_empty()),
    }
}

/// `text` on one line, its runs of whitespace one space each.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A notice's text for a turn kept as `d`, its own first lines `head`: the
/// facts' card and the way to the whole reply, which is never in it.
pub(crate) fn stub(head: &str, d: &NewDigest) -> String {
    [
        head.to_string(),
        card(&d.facts, None),
        whole(d.id, d.reply.chars().count()),
    ]
    .join("\n")
}

/// Notice `n`'s text as a round shows it, `d` the turn it tells of: its
/// facts' card replaced by the light model's once that is ready.
pub(crate) fn render(n: &Notice, d: &TurnDigest) -> String {
    let text = &n.notice.text;
    let plain = card(&d.turn.facts, None);
    match (d.state, d.digest.as_ref(), text.rfind(&plain)) {
        (DigestState::Ready, Some(made), Some(at)) => format!(
            "{}{}{}",
            &text[..at],
            card(&d.turn.facts, Some(made)),
            &text[at + plain.len()..]
        ),
        _ => text.clone(),
    }
}

/// What each main conversation made before turns were kept as cards is
/// owed, once, its context given afresh with it.
pub(crate) const CARDS: &str = "cards:v1";

/// The line [`CARDS`] says.
pub(crate) fn cards_said(_: &Cadence) -> String {
    "Desk now keeps each session's turn as a short card. The sessions your channels hold report \
there, the rest to Watch beside you, which acts on them itself: your board shows how each \
stands. crew.read with a turn's digest_id gives its whole reply."
        .into()
}

/// The turns kept that `notices` tell of, by id.
async fn kept_of(store: &dyn BossStore, notices: &[Notice]) -> Result<HashMap<Uuid, TurnDigest>> {
    let ids: Vec<Uuid> = notices.iter().filter_map(|n| n.notice.digest).collect();
    match ids.is_empty() {
        true => Ok(HashMap::new()),
        false => Ok(store
            .digests(&ids)
            .await?
            .into_iter()
            .map(|d| (d.turn.id, d))
            .collect()),
    }
}

/// `batch` as a round shows it: each notice of a kept turn with its card.
pub(crate) async fn carded(store: &dyn BossStore, batch: Vec<Notice>) -> Result<Vec<Notice>> {
    let kept = kept_of(store, &batch).await?;
    Ok(batch
        .into_iter()
        .map(|n| match n.notice.digest.and_then(|id| kept.get(&id)) {
            Some(d) => {
                let text = render(&n, d);
                Notice {
                    notice: NewNotice { text, ..n.notice },
                    ..n
                }
            }
            None => n,
        })
        .collect())
}

/// How much longer a round of `pending` waits for the cards on their way
/// of the turns it tells of, as the store's clock reads: none once each has
/// waited [`DIGEST_WAIT`], or when any of `pending` needs the person.
pub(crate) async fn awaiting(
    store: &dyn BossStore,
    pending: &[Notice],
) -> Result<Option<Duration>> {
    let kept = kept_of(store, pending).await?;
    if kept.values().all(|d| !d.awaited()) {
        return Ok(None);
    }
    Ok(waited_for(pending, &kept, store.now().await?))
}

/// [`awaiting`], `kept` the turns `pending` tells of, at `now`.
fn waited_for(
    pending: &[Notice],
    kept: &HashMap<Uuid, TurnDigest>,
    now: DateTime<Utc>,
) -> Option<Duration> {
    let turn = |n: &Notice| n.notice.digest.and_then(|id| kept.get(&id));
    let needs_person = |n: &Notice| match n.notice.kind {
        NoticeKind::Person | NoticeKind::Request => true,
        NoticeKind::Asked => turn(n).is_none_or(|d| d.turn.facts.persons),
        _ => false,
    };
    if pending.iter().any(needs_person) {
        return None;
    }
    pending
        .iter()
        .filter(|n| turn(n).is_some_and(TurnDigest::awaited))
        .filter_map(|n| {
            let waited = (now - n.recorded_at).to_std().unwrap_or_default();
            DIGEST_WAIT
                .checked_sub(waited)
                .filter(|left| !left.is_zero())
        })
        .min()
}

/// The card of the turn kept as `d`: the light model's once it is ready,
/// else its facts'.
pub(crate) fn card_of(d: &TurnDigest) -> String {
    card(
        &d.turn.facts,
        d.digest.as_ref().filter(|_| d.state == DigestState::Ready),
    )
}

/// The card of a turn whose facts are `facts`, from the light model's
/// `made` when there is one, fenced as the session's.
fn card(facts: &Facts, made: Option<&Digest>) -> String {
    let body = match made {
        Some(d) => [
            d.headline.clone(),
            format!(
                "Did: {}  Changed: {}  Asks: {}  Blockers: {}  Failures: {}  Next: {}",
                listed(&d.did),
                listed(&d.changed),
                listed(&d.asks),
                listed(&d.blockers),
                listed(&d.failures),
                d.next.as_deref().unwrap_or(NONE)
            ),
        ],
        None => [
            facts.headline.clone(),
            format!(
                "Changed: {}  Questions: {}  Failure: {}",
                listed(
                    &facts
                        .prs
                        .iter()
                        .chain(&facts.tickets)
                        .chain(&facts.files)
                        .cloned()
                        .collect::<Vec<_>>()
                ),
                listed(&facts.questions),
                facts.failure.as_deref().unwrap_or(NONE)
            ),
        ],
    };
    reported(
        &clip(&body.join("\n"), CARD_BODY),
        &format!("session {}", facts.label),
    )
}

fn listed(items: &[String]) -> String {
    match items.is_empty() {
        true => NONE.into(),
        false => items.join("; "),
    }
}

/// The way to a turn's whole reply of `chars` characters, kept as `id`.
fn whole(id: uuid::Uuid, chars: usize) -> String {
    match chars {
        0 => "It ended with no reply Desk heard.".into(),
        n => format!("Whole reply: {n} characters, crew.read {{\"digest_id\":\"{id}\"}}."),
    }
}

/// The headline a turn kept as `d` is told by: its card's once made, else
/// its facts'.
pub(crate) fn headline_of(d: &TurnDigest) -> &str {
    d.digest
        .as_ref()
        .filter(|_| d.state == DigestState::Ready)
        .map_or(&d.turn.facts.headline, |made| &made.headline)
}

/// What a boss's family knows of the person and the session a turn is of,
/// beside the turn itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Heed {
    /// The person asked to be told of the session or its work.
    pub followed: bool,
    /// The work the session held is closed, and it says nothing comes next.
    pub done: bool,
}

/// What a turn kept as `d` tells main, the channel or Watch that heard of
/// it standing as `heed`: only what needs the person or changes the plan.
pub(crate) fn escalation(d: &TurnDigest, heed: Heed) -> Option<Event> {
    let facts = &d.turn.facts;
    let made = d.digest.as_ref().filter(|_| d.state == DigestState::Ready);
    let of = |list: fn(&Digest) -> &Vec<String>| made.map_or(&[][..], |m| list(m).as_slice());
    let outcome = d.turn.outcome;
    let plain_question =
        d.state == DigestState::Plain && facts.persons && !facts.questions.is_empty();
    let needs = (outcome == Outcome::Asked && facts.persons)
        || plain_question
        || of(|m| &m.asks).iter().any(|a| PERSON.is_match(a));
    let failing = !of(|m| &m.failures).is_empty()
        || outcome == Outcome::Failed
        || (outcome == Outcome::Stopped && !facts.by_person);
    let done = heed.done && made.is_none_or(|m| m.next.is_none());
    [
        (needs, Event::Needs),
        (failing, Event::Failing),
        (!of(|m| &m.blockers).is_empty(), Event::Blocked),
        (heed.followed, Event::Followed),
        (done, Event::Closed),
    ]
    .into_iter()
    .find_map(|(holds, event)| holds.then_some(event))
}

/// What main is told of a turn kept as `d`, as `event`, by the child named
/// `name` that heard of it: the way to its whole reply, and its headline
/// fenced as the session's words.
pub(crate) fn escalated(d: &TurnDigest, event: Event, name: &str) -> String {
    let did = match event {
        Event::Needs => "needs the person",
        Event::Failing => "failed",
        Event::Blocked => "is blocked",
        Event::Closed => "finished its work",
        _ => "has news the person asked to hear",
    };
    let label = &d.turn.facts.label;
    format!(
        "{name}, beside you, heard that session “{label}” {did} (crew.read {{\"digest_id\":\"{}\"}} for the whole):\n{}",
        d.turn.id,
        reported(headline_of(d), &format!("session {label}"))
    )
}
