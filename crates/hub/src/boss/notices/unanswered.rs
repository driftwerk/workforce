//! The `waiting_after_minutes` rule for conversation bosses (DW-868 §5.3):
//! a session's question its boss leaves unanswered past the bound is given
//! to the person, saying the boss hasn't answered. Read from the boss's
//! `asked` notices, each looked past once across every replica
//! ([`BossStore::mark_waited`]) before it is given.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_desk::crew::{By, ItemQuestion};
use workforce_desk::line::Asked;
use workforce_desk::model::SessionView;
use workforce_desk::sight::lasted;

use super::Listener;
use crate::boss::store::{Notice, NoticeState};
use crate::boss::BossStore;
use crate::desk_crew::{CrewHub, Unanswered};

/// The most of one conversation's questions looked at in a sweep.
const ASKS_PER_SWEEP: usize = 50;

/// How long past its bound a question not yet the boss's (its session out
/// of reach, or the person's for now) waits before it is given the person
/// all the same.
const NOT_YET_MINUTES: u32 = 60;

/// How long a replica's claim on a question it gives the person holds: one
/// never marked given (its replica stopped mid-give) lapses then, for
/// another to give.
const CLAIM_MINUTES: u32 = 5;

/// What an `asked` notice's question was asked on, as the key
/// [`super::line_draft`] or [`super::session_drafts`] gave it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Asking {
    /// A session's ask on its line: the message.
    Line(Uuid),
    /// A session's turn ended on it: the session.
    Turn(Uuid),
    /// Something this hub's Desk can't show: a session on another machine,
    /// an engine behind a link, or a key of a form unknown here.
    Elsewhere,
}

impl Asking {
    pub(super) fn of(dedupe: &str) -> Self {
        dedupe
            .strip_prefix("asked:")
            .and_then(|asked| match asked.split_once(':') {
                None => asked.parse().ok().map(Self::Line),
                Some((session, _)) => session.parse().ok().map(Self::Turn),
            })
            .unwrap_or(Self::Elsewhere)
    }
}

/// A question still waiting on the boss.
enum Question {
    Line(Uuid),
    Turn(Box<SessionView>, ItemQuestion),
}

/// Gives the person what sessions asked the boss `l` that it left
/// unanswered past its bound, in its main conversation or one beside it;
/// with `waiting_after_minutes` 0, none is given, and what is settled is
/// still looked past.
pub(super) async fn pass_on(crew: &CrewHub, store: &dyn BossStore, l: &Listener) {
    passed_on(crew, store, l).await;
    match store.children(l.conversation, false).await {
        Ok(children) => {
            for child in children {
                let beside = Listener {
                    conversation: child.id,
                    ..l.clone()
                };
                passed_on(crew, store, &beside).await;
            }
        }
        Err(e) => tracing::warn!(
            conversation = %l.conversation,
            error = format!("{e:#}"),
            "the conversations beside a boss's main one couldn't be read: their questions wait"
        ),
    }
}

/// [`pass_on`] in `l`'s conversation.
async fn passed_on(crew: &CrewHub, store: &dyn BossStore, l: &Listener) {
    let looked = async {
        let asks = store.open_asks(l.conversation, ASKS_PER_SWEEP).await?;
        let now = store.now().await?;
        let bound = crew.waiting_bound(&l.agent, &l.oversight);
        let superseded = superseded(&asks);
        for n in &asks {
            let open = !superseded.contains(&n.seq);
            if let Err(e) = look_at(crew, store, l, n, open, now, bound).await {
                tracing::warn!(
                    conversation = %l.conversation,
                    notice = n.seq,
                    error = format!("{e:#}"),
                    "a question its boss left unanswered couldn't be given to the person"
                );
            }
        }
        eyre::Ok(())
    };
    if let Err(e) = looked.await {
        tracing::warn!(
            conversation = %l.conversation,
            error = format!("{e:#}"),
            "the questions waiting on a boss couldn't be read"
        );
    }
}

/// The seqs of the turn questions in `asks` a later one of the same
/// session's stands in for: it asked again since.
fn superseded(asks: &[Notice]) -> HashSet<i64> {
    let mut later = HashSet::new();
    asks.iter()
        .rev()
        .filter_map(|n| match Asking::of(&n.notice.dedupe) {
            Asking::Turn(s) => (!later.insert(s)).then_some(n.seq),
            _ => None,
        })
        .collect()
}

/// How long something the boss `agent` waits on that this hub's Desk can't
/// show is taken as waiting still.
pub(crate) fn patience(crew: &CrewHub, agent: &str) -> chrono::Duration {
    let bound = crew
        .overseer_named(agent)
        .map_or_else(chrono::Duration::zero, |(_, o)| {
            crew.waiting_bound(agent, &o)
        });
    bound + crew.minutes(NOT_YET_MINUTES)
}

/// Whether a question a session asked the boss `agent` in `conversation`
/// is still unanswered, as far as can be told: one whose session isn't on
/// this hub's Desk is, until its patience is up.
pub(crate) async fn unanswered_in(
    crew: &CrewHub,
    store: &dyn BossStore,
    agent: &str,
    conversation: Uuid,
) -> Result<bool> {
    let asks = store.open_asks(conversation, usize::MAX).await?;
    let superseded = superseded(&asks);
    let now = store.now().await?;
    let patience = patience(crew, agent);
    for n in asks.iter().filter(|n| !superseded.contains(&n.seq)) {
        let standing = waiting(crew, agent, n).await?;
        let waited = now - n.recorded_at;
        if !matches!(outwaited(standing, waited, patience), Unanswered::Settled) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The seqs of the questions sessions asked the boss `agent` in
/// `conversation` that are known to be answered. One that can't be looked
/// up isn't: whoever is asked it again looks past it once it is.
pub(crate) async fn settled_in(
    crew: &CrewHub,
    store: &dyn BossStore,
    agent: &str,
    conversation: Uuid,
) -> Result<Vec<i64>> {
    let asks = store.open_asks(conversation, usize::MAX).await?;
    let mut settled = superseded(&asks);
    for n in &asks {
        match waiting(crew, agent, n).await {
            Ok(Unanswered::Settled) => {
                settled.insert(n.seq);
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(
                %conversation,
                notice = n.seq,
                error = format!("{e:#}"),
                "whether a question in a channel being closed is answered couldn't be read: main is asked it"
            ),
        }
    }
    Ok(settled.into_iter().collect())
}

/// Looks past question `n` once it is settled or no longer `open`, or
/// gives it to the person once it has waited `bound` by `now` with no turn
/// of its boss's holding it: [`NOT_YET_MINUTES`] longer while it is not yet
/// the boss's or its session is on another hub's Desk. Given by the replica
/// that claims it, and marked once given.
async fn look_at(
    crew: &CrewHub,
    store: &dyn BossStore,
    l: &Listener,
    n: &Notice,
    open: bool,
    now: DateTime<Utc>,
    bound: chrono::Duration,
) -> Result<()> {
    let standing = match open {
        true => waiting(crew, &l.agent, n).await?,
        false => Unanswered::Settled,
    };
    let waited = now - n.recorded_at;
    let question = match outwaited(standing, waited, bound + crew.minutes(NOT_YET_MINUTES)) {
        Unanswered::Waiting(question) => question,
        Unanswered::NotYet(_) | Unanswered::Unseen => return Ok(()),
        Unanswered::Settled => {
            store.mark_waited(l.conversation, n.seq).await?;
            return Ok(());
        }
    };
    let lapsed = now - crew.minutes(CLAIM_MINUTES);
    if l.oversight.wake.waiting_after_minutes == 0
        || waited < bound
        || n.state == NoticeState::Given
        || !store.claim_ask(l.conversation, n.seq, lapsed).await?
    {
        return Ok(());
    }
    let why = format!(
        "{} hasn't answered it in {}, so it's yours to decide",
        crew.boss_name_of(&l.agent),
        lasted(waited)
    );
    match question {
        Question::Line(ask) => escalated(crew, &l.agent, ask, &why).await?,
        Question::Turn(view, q) => {
            crew.give_question_to_person(&l.agent, &view, q, n.notice.at, why)
                .await?
        }
    }
    store.mark_waited(l.conversation, n.seq).await?;
    Ok(())
}

/// Where what `n` asked the boss `agent` stands.
async fn waiting(crew: &CrewHub, agent: &str, n: &Notice) -> Result<Unanswered<Question>> {
    Ok(match Asking::of(&n.notice.dedupe) {
        Asking::Line(ask) => match crew.desk().store().line_message(ask).await? {
            Some(m) if m.asked == Some(Asked::Open) => Unanswered::Waiting(Question::Line(ask)),
            Some(_) => Unanswered::Settled,
            None => Unanswered::Unseen,
        },
        Asking::Turn(s) => crew
            .still_asks(agent, s, n.notice.at)
            .await?
            .map(|(view, q)| Question::Turn(view, q)),
        Asking::Elsewhere => Unanswered::Unseen,
    })
}

/// `standing` once it has waited `patience`: a question not yet the boss's
/// is taken as waiting on it, never dropped unanswered; one no replica's
/// Desk shows in that time is looked past.
pub(super) fn outwaited<T>(
    standing: Unanswered<T>,
    waited: chrono::Duration,
    patience: chrono::Duration,
) -> Unanswered<T> {
    match standing {
        Unanswered::NotYet(q) if waited >= patience => Unanswered::Waiting(q),
        Unanswered::Unseen if waited >= patience => Unanswered::Settled,
        standing => standing,
    }
}

/// Gives the person the line ask `ask` of the boss `agent`'s, saying `why`:
/// settled meanwhile, there is nothing to give.
async fn escalated(crew: &CrewHub, agent: &str, ask: Uuid, why: &str) -> Result<()> {
    let by = By::manager(agent, &crew.boss_name_of(agent), why);
    let Err(refused) = crew.escalate(ask, &by, why, Vec::new(), None).await else {
        return Ok(());
    };
    let open = crew
        .desk()
        .store()
        .line_message(ask)
        .await?
        .is_some_and(|m| m.asked == Some(Asked::Open));
    match open {
        true => Err(eyre!(refused)),
        false => Ok(()),
    }
}
