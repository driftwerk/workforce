//! The lines a boss's person gets about their words marked [`LEFT`]: one for
//! each message, in their DM, asking them to send it again, or to check
//! first when a round had it.
//!
//! - Sent again, taken back or deleted by them: closed with no line.
//! - A round has them: they wait until it is over.
//! - Passed to main by a child: the line is about main's copy.
//!
//! The line is kept first, under an id of its own, and the words closed
//! after, so there is one line however often this runs. Until it is kept
//! they stay open, for the next sweep. A boss switched back stays paused
//! until none are left.
//!
//! A phone's message its person is told of is over for that phone too, as
//! one its agent has: its app doesn't send it again by itself.
//!
//! A follow-up kept in a DM that was over before a turn took it up has the
//! same line, under the same id ([`CrewHub::tell_unread`]).

use std::sync::Arc;
use std::time::{Duration, Instant};

use eyre::Result;
use uuid::Uuid;
use workforce_agent::security::external_content::{in_last_fence, unfenced};
use workforce_common::channels::desk::DeskMark;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{
    estimate_tokens, MessageRole, Session, SessionMessage, DELETED_MESSAGE_NOTE,
};
use workforce_desk::crew;
use workforce_desk::goal::YOU_ANSWERED;
use workforce_desk::open_item::{OpenItem, OpenState};
use workforce_desk::phone_message_store::{MessageState, Named};

use super::deliver::sent_from;
use super::CrewHub;
use crate::boss::again_id;
use crate::boss::channels::{
    answered_at, answered_item, answered_key, answered_key_undated, child_of, own_key,
};
use crate::boss::person::Via;
use crate::boss::resent::{turn_has, RESENT, TOLD};
use crate::boss::store::{Conversation, Notice, NoticeState, LEFT};
use crate::boss::turns_claim::TurnsClaim;
use crate::boss::work::asks;
use crate::boss::{dm, slack, Bosses};
use crate::desk_surface::message_in_chain;
use crate::serve::AgentService;
use crate::turn_loop::unanswered_question;

/// The note of words their person edited since: the line is of the edit.
const EDITED: &str = "edited by its person since";
/// The note of words their person deleted, which no round had.
const DELETED: &str = "deleted by its person since";
/// The note of an answer its person took back.
pub(super) const TAKEN_BACK: &str = "taken back by its person since";

/// How long words wait for their line before each sweep logs an error.
const DRAGS_AFTER: Duration = Duration::from_secs(5 * 60);

/// How long a line about words no turn took up is tried for, and how often.
pub(super) const UNREAD_WITHIN: Duration = Duration::from_secs(10 * 60);
pub(super) const UNREAD_AGAIN: Duration = Duration::from_secs(1);

/// What the person is told of their `words`, which a round `had` or not.
fn said_of(had: bool, words: &str) -> String {
    match had {
        true => format!(
            "I was switched over while I had this, and may have acted on it. Check before you send it again:\n\n{words}"
        ),
        false => format!(
            "I was switched over before this reached me, so I did nothing about it. If you still need it, send it again:\n\n{words}"
        ),
    }
}

/// What the person is told of their answer to `item` that a round had.
fn answer_had(item: &OpenItem) -> String {
    let asked = crew::one_line(&item.text, 200);
    format!(
        "I was switched over while I had your answer to “{asked}”, and may have acted on it. Check before you tell me again."
    )
}

/// What the person is told of a message they deleted that a round had.
const DELETED_READ: &str = "You deleted a message in Slack that I may have acted on before I was \
    switched over. I haven't undone anything: tell me if you want something undone.";

/// The Slack message the words of `n` are, or are an edit or a deletion of.
fn slack_message(n: &Notice) -> Option<&str> {
    let key = own_key(&n.notice.dedupe);
    matches!(Via::of_dedupe(key), Some((Via::Slack, _))).then(|| slack::first_key(key))
}

/// Whether `n` tells of the same message in Slack as `last`.
fn same_message(n: &Notice, last: &Notice) -> bool {
    n.notice.conversation == last.notice.conversation
        && slack_message(last).is_some_and(|key| slack_message(n) == Some(key))
}

/// The line `text` in the person's DM, under `id`, which no turn reads.
fn line(id: String, text: &str) -> SessionMessage {
    SessionMessage {
        id,
        role: MessageRole::Assistant,
        tokens: estimate_tokens(text),
        content: text.to_string(),
        desk: Some(DeskMark {
            told: true,
            noticed: true,
            ..DeskMark::default()
        }),
        ..SessionMessage::user("", None, None, None)
    }
}

impl CrewHub {
    /// Tells the person, once, of each of their follow-ups `kept` in
    /// `session`, a DM on `channel` that is over, which no turn took up or
    /// will: in the DM they have now. Tried again until it is kept.
    pub(crate) async fn tell_unread(
        &self,
        service: &Arc<AgentService>,
        session: &str,
        channel: &str,
        kept: &[String],
    ) {
        let until = Instant::now() + UNREAD_WITHIN;
        let mut failed = None;
        loop {
            match self.unread_told(service, session, channel, kept).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => {
                    let e = format!("{e:#}");
                    if failed.is_none() {
                        tracing::warn!(session, error = %e, "the person's line about a follow-up no turn took up couldn't be kept: tried again");
                    }
                    failed = Some(e);
                }
            }
            if Instant::now() >= until || self.stopping().is_cancelled() {
                tracing::error!(
                    session,
                    error = failed,
                    "the person wasn't told of a follow-up no turn took up"
                );
                return;
            }
            tokio::select! {
                () = self.stopping().cancelled() => {}
                () = tokio::time::sleep(UNREAD_AGAIN) => {}
            }
        }
    }

    /// [`Self::tell_unread`], tried once: false while another hub tells of
    /// words of that DM.
    async fn unread_told(
        &self,
        service: &Arc<AgentService>,
        session: &str,
        channel: &str,
        kept: &[String],
    ) -> Result<bool> {
        let sessions = service.sessions.as_ref();
        let Some(over) = sessions.get(session)?.filter(|dm| dm.is_sealed()) else {
            return Ok(true);
        };
        // A main conversation has its DM's id: a sweep tells of its words
        // under this claim too.
        let teller = match self.bosses() {
            Some(bosses) => {
                let claim = TurnsClaim::to_tell(bosses, &service.sessions, session.parse()?)?;
                let Some(claim) = claim else {
                    return Ok(false);
                };
                Some(claim)
            }
            None => None,
        };
        let told = unread_lines(service, &over, channel, kept);
        if let Some(teller) = teller {
            teller.release().await;
        }
        let of: Vec<Named> = told?.iter().filter_map(|id| sent_from(id)).collect();
        let (agent, phones) = (service.agent_id.as_str(), self.desk.store());
        phones
            .phone_messages_ended(agent, &of, MessageState::Failed, None)
            .await?;
        Ok(true)
    }

    /// Tells the person of their words marked in the family of `main`, a
    /// conversation of the boss `service`: whether none are left.
    pub(crate) async fn words_left(
        &self,
        bosses: &Bosses,
        service: &Arc<AgentService>,
        main: &Conversation,
    ) -> Result<bool> {
        let none = self.words_told(bosses, service, main).await;
        let mut waits = self.words_wait.lock();
        if matches!(none, Ok(true)) {
            waits.remove(&main.id);
            return none;
        }
        let waited = waits.entry(main.id).or_insert_with(Instant::now).elapsed();
        if waited > DRAGS_AFTER {
            tracing::error!(conversation = %main.id, waited_secs = waited.as_secs(), "the person's line about words left open isn't kept yet, and their boss stays paused if it was switched back: tried again each sweep");
        }
        none
    }

    async fn words_told(
        &self,
        bosses: &Bosses,
        service: &Arc<AgentService>,
        main: &Conversation,
    ) -> Result<bool> {
        let left = bosses.store.words_left(main.id).await?;
        if !left.is_empty() && self.stopping().is_cancelled() {
            return Ok(false);
        }
        let mut none = true;
        for (i, last) in left.iter().enumerate() {
            // Told of once, as it says last.
            if left[i + 1..].iter().any(|n| same_message(n, last)) {
                continue;
            }
            let earlier = left[..i].iter().filter(|n| same_message(n, last));
            let versions: Vec<&Notice> = earlier.chain([last]).collect();
            match self.word_told(bosses, service, main, &versions).await {
                Ok(told) => none &= told,
                Err(e) => {
                    none = false;
                    tracing::warn!(conversation = %main.id, seq = last.seq, error = %format!("{e:#}"), "the person's line about words left open couldn't be kept: they stay open, and the next sweep tries again");
                }
            }
        }
        Ok(none)
    }

    /// Tells the person of one message of theirs, its `versions` oldest
    /// first, and closes it: whether it is done with.
    async fn word_told(
        &self,
        bosses: &Bosses,
        service: &Arc<AgentService>,
        main: &Conversation,
        versions: &[&Notice],
    ) -> Result<bool> {
        let c = versions[0].notice.conversation;
        let mut round = None;
        // The round that has them ends first.
        if versions.iter().any(|n| n.state == NoticeState::Given) {
            round = TurnsClaim::take(bosses, &service.sessions, c)?;
            if round.is_none() {
                return Ok(false);
            }
        }
        // One hub at a time: a DM saved by two at once keeps both lines.
        let teller = TurnsClaim::to_tell(bosses, &service.sessions, main.id)?;
        let told = match teller.is_some() {
            true => self
                .word_settled(bosses, service, main, versions)
                .await
                .map(|()| true),
            false => Ok(false),
        };
        for claim in [round, teller].into_iter().flatten() {
            claim.release().await;
        }
        told
    }

    async fn word_settled(
        &self,
        bosses: &Bosses,
        service: &Arc<AgentService>,
        main: &Conversation,
        versions: &[&Notice],
    ) -> Result<()> {
        let store = bosses.store.as_ref();
        let mut now = Vec::new();
        for n in versions {
            let n = store
                .noticed(n.notice.conversation, &n.notice.dedupe)
                .await?;
            now.extend(n.filter(Notice::left));
        }
        let Some(last) = now.last() else {
            return Ok(());
        };
        let (note, had) = self.word_became(bosses, service, main, &now, last).await?;
        // One sent again is followed as that one, or in the turn that has it.
        if note != RESENT {
            self.phones_told(&main.key.agent, &now, had).await?;
        }
        if !had {
            let seqs: Vec<i64> = now.iter().map(|n| n.seq).collect();
            return store.close_unheard(main.id, &seqs, note).await;
        }
        // The last says what became of the rest until they are closed too.
        for n in &now {
            store.close_words(n.seq, note).await?;
        }
        Ok(())
    }

    /// Keeps for the phones they came from that `words` of the person's to
    /// `agent` are over: as a turn that `had` them left them, else failed.
    async fn phones_told(&self, agent: &str, words: &[Notice], had: bool) -> Result<()> {
        let sent = words
            .iter()
            .filter_map(|n| Via::of_dedupe(own_key(&n.notice.dedupe)))
            .filter_map(|(_, mark)| sent_from(mark));
        let (of, phones): (Vec<Named>, _) = (sent.collect(), self.desk.store());
        if !had {
            let failed = MessageState::Failed;
            return phones.phone_messages_ended(agent, &of, failed, None).await;
        }
        for of in of {
            phones.phone_message_over(agent, of).await?;
        }
        Ok(())
    }

    /// Tells the person what became of the message whose `versions` still
    /// stand, `last` the newest, unless there is nothing to say: the note it
    /// is closed with, and whether a round had it or its ask was taken up.
    async fn word_became(
        &self,
        bosses: &Bosses,
        service: &Arc<AgentService>,
        main: &Conversation,
        versions: &[Notice],
        last: &Notice,
    ) -> Result<(&'static str, bool)> {
        let (store, c) = (bosses.store.as_ref(), last.notice.conversation);
        let key = own_key(&last.notice.dedupe);
        // A child's copy starts as never given: its own row says.
        let child = child_of(&last.notice.dedupe);
        let first = match child {
            Some(child) => store.noticed(child, key).await?,
            None => None,
        };
        let mut had = versions.iter().chain(&first).any(|n| n.gives > 0);
        for n in versions {
            had = had || asks::taken_up(store, &n.notice).await?;
        }
        if let Some(item) = answered_item(key) {
            let told = self.answer_told(bosses, service, main, last, item, had);
            return Ok((told.await?, had));
        }
        if let Some(message) = slack_message(last) {
            let since = store.person_words(c, store.now().await?).await?;
            if since.iter().any(|n| slack_message(n) == Some(message)) {
                return Ok((EDITED, had));
            }
            if last.notice.text == slack::DELETED {
                let sent = store.noticed(c, message).await?;
                // The mark stays on one whose round ended after it was made.
                let read = sent.is_some_and(|n| {
                    n.state == NoticeState::Done && n.note.is_none_or(|note| note == LEFT)
                });
                if !had && !read {
                    return Ok((DELETED, had));
                }
                self.told_once(bosses, service, main, last, DELETED_READ.into())
                    .await?;
                return Ok((TOLD, true));
            }
        } else if self.sent_again(bosses, service, main, key, had).await? {
            return Ok((RESENT, had));
        }
        let words = match (child, &first) {
            (_, Some(first)) => unfenced(&first.notice.text),
            // What main is told beside them isn't theirs.
            (Some(_), None) => {
                in_last_fence(&last.notice.text).unwrap_or_else(|| unfenced(&last.notice.text))
            }
            (None, None) => unfenced(&last.notice.text),
        };
        self.told_once(bosses, service, main, last, said_of(had, &words))
            .await?;
        Ok((TOLD, had))
    }

    /// [`Self::word_became`], of the person's answer `n` to `item`, which a
    /// round `had` or not: one never given is asked for again.
    async fn answer_told(
        &self,
        bosses: &Bosses,
        service: &Arc<AgentService>,
        main: &Conversation,
        n: &Notice,
        item: Uuid,
        had: bool,
    ) -> Result<&'static str> {
        let Some(item) = self.desk.store().open_item(item).await? else {
            let words = unfenced(&n.notice.text);
            self.told_once(bosses, service, main, n, said_of(had, &words))
                .await?;
            return Ok(TOLD);
        };
        let key = own_key(&n.notice.dedupe);
        let stands = item.state == OpenState::Closed
            && match answered_at(key) {
                Some(at) => item.closed_at.is_some_and(|c| c.timestamp_micros() == at),
                // One that doesn't say when: kept since the item was closed,
                // or what closed it still.
                None => {
                    let why = item.closed_why.as_deref().unwrap_or_default();
                    item.closed_at.is_none_or(|at| n.recorded_at >= at)
                        || why.strip_prefix(YOU_ANSWERED).is_some_and(|answer| {
                            answered_key_undated(&answered_key(item.id, answer, None)) == key
                        })
                }
            };
        if !stands {
            return Ok(TAKEN_BACK);
        }
        let text = match had {
            true => answer_had(&item),
            false => format!(
                "I was switched over before your answer to “{}” reached me, so I did nothing about it. Answer it again in Needs you, or tell me here if it is gone from there.",
                crew::one_line(&item.text, 200)
            ),
        };
        // Told first: reopened, it no longer stands.
        self.told_once(bosses, service, main, n, text).await?;
        if !had {
            self.desk.store().item_reopen(item.id).await?;
        }
        Ok(TOLD)
    }

    /// Tells the person, once, that a round had their answer `n`, which
    /// closed `item`: it stays closed, so nothing is asked of them again.
    /// Tried again until it is kept.
    pub(super) async fn tell_had(&self, service: &Arc<AgentService>, item: &OpenItem, n: &Notice) {
        let until = Instant::now() + UNREAD_WITHIN;
        let mut failed = None;
        loop {
            match self.had_told(service, item, n).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => {
                    let e = format!("{e:#}");
                    if failed.is_none() {
                        tracing::warn!(item = %item.id, error = %e, "the person's line about an answer a round had couldn't be kept: tried again");
                    }
                    failed = Some(e);
                }
            }
            if Instant::now() >= until || self.stopping().is_cancelled() {
                tracing::error!(item = %item.id, error = failed, "the person wasn't told of an answer a round had");
                return;
            }
            tokio::select! {
                () = self.stopping().cancelled() => {}
                () = tokio::time::sleep(UNREAD_AGAIN) => {}
            }
        }
    }

    /// [`Self::tell_had`], tried once: false while another hub tells of
    /// words of that conversation.
    async fn had_told(
        &self,
        service: &Arc<AgentService>,
        item: &OpenItem,
        n: &Notice,
    ) -> Result<bool> {
        let Some(bosses) = self.bosses() else {
            return Ok(true);
        };
        let now = self.desk.store().open_item(item.id).await?;
        let stands = |i: &OpenItem| i.state == OpenState::Closed && i.closed_at == item.closed_at;
        if !now.as_ref().is_some_and(stands) {
            return Ok(true);
        }
        let store = bosses.store.as_ref();
        let Some(c) = store.conversation(n.notice.conversation).await? else {
            return Ok(true);
        };
        let Some(main) = store.conversation(c.root()).await? else {
            return Ok(true);
        };
        let Some(teller) = TurnsClaim::to_tell(bosses, &service.sessions, main.id)? else {
            return Ok(false);
        };
        let told = self
            .told_once(bosses, service, &main, n, answer_had(item))
            .await;
        teller.release().await;
        told.map(|()| true)
    }

    /// Whether the person sent the words keyed `key` again, and that is kept:
    /// for a conversation of the boss of `main`, or in the DM it runs classic.
    /// So it is when a classic turn took them as they were, no round having
    /// `had` them.
    async fn sent_again(
        &self,
        bosses: &Bosses,
        service: &AgentService,
        main: &Conversation,
        key: &str,
        had: bool,
    ) -> Result<bool> {
        let Some((_, sent)) = Via::of_dedupe(key) else {
            return Ok(false);
        };
        // A phone's has its mark before it.
        let id = sent.rsplit(':').next().unwrap_or(sent);
        let Ok(id) = id.parse::<Uuid>() else {
            return Ok(false);
        };
        let (again, sessions) = (again_id(id), service.sessions.as_ref());
        let (agent, person) = (main.key.agent.as_str(), main.key.person.as_str());
        let store = bosses.store.as_ref();
        let known = store.words_known(agent, person, &again.to_string()).await?;
        if !known.is_empty() {
            return Ok(true);
        }
        Ok(turn_has(sessions, main, key, again)?.is_some()
            || (!had && turn_has(sessions, main, key, id)?.is_some()))
    }

    /// Says `text` of the words of `n` to the person, once: in their DM with
    /// the boss, where no turn reads it, and in the boss's Slack thread too
    /// when they wrote there.
    async fn told_once(
        &self,
        bosses: &Bosses,
        service: &Arc<AgentService>,
        main: &Conversation,
        n: &Notice,
        text: String,
    ) -> Result<()> {
        let sessions = service.sessions.as_ref();
        let (agent, person) = (service.agent_id.as_str(), main.key.person.as_str());
        let id = told_id(n);
        let head = sessions.get_or_create(DESK_CHANNEL, person, agent)?;
        if message_in_chain(sessions, &head.id, &id)?.is_some() {
            return Ok(());
        }
        let new = dm::keep_once(sessions, head.id.parse()?, &line(id, &text))?;
        if new && slack_message(n).is_some() {
            slack::told_left(service, bosses.store.as_ref(), main, &text).await;
        }
        Ok(())
    }
}

/// Keeps the line of each of `kept` in `over` that nothing answered there
/// and its person didn't delete, unless the conversation it went on in on
/// `channel` has it, if only to show it, as a boss's does with one it took:
/// those that have a line.
fn unread_lines(
    service: &AgentService,
    over: &Session,
    channel: &str,
    kept: &[String],
) -> Result<Vec<String>> {
    let mut told = Vec::new();
    let sessions = service.sessions.as_ref();
    let (agent, person) = (service.agent_id.as_str(), over.owner.as_str());
    let now = sessions.get_or_create(channel, person, agent)?;
    let head = sessions.get_or_create(DESK_CHANNEL, person, agent)?;
    for id in kept {
        let has = |m: &SessionMessage| {
            m.role == MessageRole::User && m.external_id.as_deref() == Some(id.as_str())
        };
        let Some(at) = unanswered_question(over, id) else {
            continue;
        };
        let said = &over.messages[at];
        if said.content == DELETED_MESSAGE_NOTE || now.messages.iter().any(has) {
            continue;
        }
        let mut line_id = unread_id(id);
        // One told of there has that id already: this line is another.
        if message_in_chain(sessions, &over.id, &line_id)?.is_some() {
            line_id = unread_id(&format!("{}:{id}", over.id));
        }
        told.push(id.clone());
        if message_in_chain(sessions, &head.id, &line_id)?.is_some() {
            continue;
        }
        let words = &said.content;
        let text = format!(
            "Our conversation moved on before this reached me, so I did nothing about it. If you still need it, write it again:\n\n{words}"
        );
        dm::keep_once(sessions, head.id.parse()?, &line(line_id, &text))?;
    }
    Ok(told)
}

/// The id of the DM's row saying that no turn took up the message kept as
/// `id`.
fn unread_id(id: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, format!("unread:{id}").as_bytes()).to_string()
}

/// The id of the DM's row saying what became of the words of `n`: of a
/// message sent by its id, the one it has when it is sent again
/// ([`unread_id`]), so both say it once in the DM they have now.
pub(crate) fn told_id(n: &Notice) -> String {
    let sent = Via::of_dedupe(own_key(&n.notice.dedupe)).map(|(_, sent)| sent);
    let id = sent.and_then(|s| s.rsplit(':').next()?.parse::<Uuid>().ok());
    if let Some(id) = id {
        return unread_id(&again_id(id).to_string());
    }
    let of = format!("left:{}", n.notice.dedupe);
    Uuid::new_v5(&n.notice.conversation, of.as_bytes()).to_string()
}
