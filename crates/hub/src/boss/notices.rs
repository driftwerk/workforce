//! The notices Desk's changes make for the bosses on this hub that run as
//! one conversation (DW-868 §4.1): which boss hears of each change, and in
//! what words. Desk writes them in the transaction of the change itself
//! ([`workforce_desk::boss_notice`]).
//!
//! A boss hears of a session its scope holds and its settings track,
//! unless another boss runs it or the person took it back; of the person's
//! words only in a session it runs; of a request only from its decide loop,
//! at Act fully in force, when Desk's own rules leave it to it. What a
//! session or a tracker says is fenced as data, cut to its end past
//! [`REPLY_MAX`], the rest left to read on demand, or past [`ASK_MAX`]
//! when it asks the boss something; the person's words are fenced as
//! theirs, cut past [`OWN_MAX`].
//!
//! The same changes make the notices of the bosses on other hubs this
//! engine's links carry them to ([`remote`]), kept in their outbox in the
//! same transaction.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::Result;
use tokio_postgres::Transaction;
use uuid::Uuid;
use workforce_agent::security::external_content::unfenced;
use workforce_agent::security::monitor::carries_fence;
use workforce_common::oversight::Oversight;
use workforce_desk::board::Ticket;
use workforce_desk::boss_notice::{
    Addressed, BossNotices, Happened, Listening, Noticed, SessionChange,
};
use workforce_desk::boss_outbox::Outgoing;
use workforce_desk::charge::{left_alone, Charge};
use workforce_desk::computer::boss::Class;
use workforce_desk::crew::{ItemQuestion, Party, PartyKind};
use workforce_desk::line::{Asked, Delivery, LineKind, LineMessage};
use workforce_desk::model::{PendingApproval, SessionView};
use workforce_desk::needs_you::NeedsKind;
use workforce_desk::open_item::OpenItem;
use workforce_desk::phone::speaking;

use super::bus::BossBus;
use super::channels::{self, Event};
use super::store::postgres::{digest_in, record_in, recorded_in};
use super::store::{Conversation, NewDigest, NewNotice, NoticeKind, Outcome};
use super::{BossStore, Bosses};
use crate::desk_crew::review::UNPASSED;
use crate::desk_crew::{own, reported, tracked, CrewHub};
use crate::serve::AgentService;

/// The most of any one text from a session or a tracker a notice quotes:
/// past it, its end, the rest read on demand. A turn's reply is quoted so
/// only to a boss on another hub, which can't read the turn kept here.
pub const REPLY_MAX: usize = 24_000;

/// The most of what a session asks of the boss a notice quotes: a
/// question and its options, a request's step, a message on its line. The
/// boss answers from it, so it is never less than [`REPLY_MAX`].
pub const ASK_MAX: usize = 24_000;

const _: () = assert!(ASK_MAX >= REPLY_MAX);

/// The most of the person's or the boss's own words a notice quotes.
pub const OWN_MAX: usize = 24_000;

/// Where these notices come from ([`NewNotice::source`]).
const SOURCE: &str = "desk";

/// The tag of a session's stop in its notice's key.
const STOPPED: &str = "stopped";

/// Whether `notice` is only of a session's turn ending or stopping, or of
/// what a channel tells main that comes in bursts ([`Event::settles`]),
/// which a round of its boss may wait a little to take with the rest of a
/// burst ([`workforce_common::oversight::Wake::settle_seconds`]): what needs
/// the person never waits.
pub(crate) fn settles(notice: &NewNotice) -> bool {
    match notice.kind {
        NoticeKind::TurnEnd => true,
        NoticeKind::Failed => notice
            .dedupe
            .strip_prefix(STOPPED)
            .is_some_and(|rest| rest.starts_with(':')),
        NoticeKind::Channel => channels::event_of(&notice.dedupe).is_some_and(Event::settles),
        _ => false,
    }
}

/// Said in place of what a session or the person said, to a boss that sees
/// its sessions' status alone.
const UNSHOWN: &str = "Its words aren't shown: this Desk shows you its sessions' status alone.";

/// Said of a session the person has been in lately ([`CrewHub::person_has_questions`]).
const PERSONS: &str =
    "The person has been in it lately, so its questions are theirs for now: leave this to them.";

/// Desk's notices for this hub's conversation bosses: installed on Desk's
/// store, which writes them with the changes they report, and on the crew,
/// whose decide loop says the requests it leaves to them.
pub struct DeskNotices {
    crew: Weak<CrewHub>,
    store: Arc<dyn BossStore>,
    bus: Arc<dyn BossBus>,
    /// What this hub stamps the sessions its Desk runs as ([`quiet::doing`]).
    holder: String,
}

/// Installs Desk's notices for `crew`'s conversation bosses, kept in
/// `bosses`' store and woken on its bus, and for the bosses on other hubs
/// its links carry notices to, kept in their outbox.
pub fn install(crew: &Arc<CrewHub>, bosses: &Bosses) {
    let notices = Arc::new(DeskNotices::new(
        crew,
        Arc::clone(&bosses.store),
        Arc::clone(&bosses.bus),
    ));
    crew.desk()
        .store()
        .notice_bosses_with(Arc::clone(&notices) as Arc<dyn BossNotices>);
    crew.notice_with(notices);
    let desk = crew.desk().clone();
    tokio::spawn(async move { desk.tell_bosses_lost().await });
}

/// The conversation `service`, overseeing with `o`, has in `store` with
/// the person whose Desk this is, once it has one.
pub(crate) async fn conversation_of(
    store: &dyn BossStore,
    crew: &CrewHub,
    service: &AgentService,
    o: &Oversight,
) -> Result<Option<Conversation>> {
    let Some(key) = super::conversation::key_of(crew, service, o) else {
        return Ok(None);
    };
    store.find(&key).await
}

/// Says which bosses miss a change's notices, their conversations unread.
fn missed(unread: &[(String, eyre::Report)]) {
    for (agent, e) in unread {
        tracing::warn!(
            agent = %agent,
            error = format!("{e:#}"),
            "a boss's conversation wasn't read: it misses this change's notices"
        );
    }
}

impl DeskNotices {
    fn new(crew: &Arc<CrewHub>, store: Arc<dyn BossStore>, bus: Arc<dyn BossBus>) -> Self {
        Self {
            crew: Arc::downgrade(crew),
            store,
            bus,
            holder: format!("hub:{}", Uuid::new_v4()),
        }
    }

    /// The conversation bosses with a conversation now: one whose
    /// conversation can't be read is left out, and said.
    async fn listeners(&self, crew: &CrewHub) -> Vec<Listener> {
        let (listeners, unread) = self.read_listeners(crew).await;
        missed(&unread);
        listeners
    }

    /// The conversation bosses with a conversation now, and those whose
    /// conversation can't be read, each with why.
    async fn read_listeners(&self, crew: &CrewHub) -> (Vec<Listener>, Vec<(String, eyre::Report)>) {
        let (mut listeners, mut unread) = (Vec::new(), Vec::new());
        for (service, o) in crew.conversing() {
            match conversation_of(self.store.as_ref(), crew, &service, &o).await {
                Ok(Some(c)) => listeners.push(Listener {
                    agent: service.agent_id.as_str().to_string(),
                    oversight: o,
                    conversation: c.id,
                }),
                Ok(None) => {}
                Err(e) => unread.push((service.agent_id.as_str().to_string(), e)),
            }
        }
        (listeners, unread)
    }

    /// `listeners` and the bosses on other hubs, listening; none while
    /// there are none.
    fn heard_by(&self, crew: Arc<CrewHub>, listeners: Vec<Listener>) -> Option<Box<dyn Listening>> {
        let linked = remote::linked(&crew);
        (!listeners.is_empty() || !linked.is_empty()).then(|| {
            Box::new(Listeners {
                crew,
                store: Arc::clone(&self.store),
                listeners,
                linked,
                bus: Arc::clone(&self.bus),
            }) as Box<dyn Listening>
        })
    }

    /// Tells `boss`, when it runs as one conversation, of `view`'s request
    /// `p`, a `class` step Desk's own rules leave to it: its decide loop
    /// says so, past every check of whose the request is.
    pub(crate) async fn request_left(
        &self,
        view: &SessionView,
        p: &PendingApproval,
        class: Class,
        boss: &str,
    ) {
        let Some(crew) = self.crew.upgrade() else {
            return;
        };
        let Some(listener) = self
            .listeners(&crew)
            .await
            .into_iter()
            .find(|l| l.agent == boss)
        else {
            return;
        };
        self.tell(request_draft(view, p, class).to(listener.conversation))
            .await;
    }

    /// The hub's own look on its conversation bosses' behalf, each sweep:
    /// the sessions each runs gone quiet mid-turn and the tickets in Doing
    /// it sees whose session no longer runs, as `quiet` notices; and what a
    /// session asked it that it left unanswered past its bound, given the
    /// person.
    pub(crate) async fn sweep(&self) {
        let Some(crew) = self.crew.upgrade() else {
            return;
        };
        let listeners = self.listeners(&crew).await;
        let doing = quiet::doing(&crew, self.store.as_ref(), &self.holder, &listeners).await;
        for l in &listeners {
            for draft in quiet::drafts(&crew, &l.agent, &l.oversight, &doing) {
                self.tell(draft.to(l.conversation)).await;
            }
            unanswered::pass_on(&crew, self.store.as_ref(), l).await;
        }
    }

    /// Records `notice` in the conversation of its family that acts on
    /// what it is about, woken when it is new.
    async fn tell(&self, notice: NewNotice) {
        let notice = super::channels::routed(self.store.as_ref(), notice).await;
        match self.store.record(&notice).await {
            Ok(Some(_)) => self.bus.kick(notice.conversation).await,
            Ok(None) => {}
            Err(e) => tracing::warn!(
                about = ?notice.about,
                kind = notice.kind.as_str(),
                error = format!("{e:#}"),
                "a notice for its boss couldn't be recorded"
            ),
        }
    }
}

#[async_trait]
impl BossNotices for DeskNotices {
    async fn listening(&self) -> Option<Box<dyn Listening>> {
        let crew = self.crew.upgrade()?;
        let listeners = self.listeners(&crew).await;
        self.heard_by(crew, listeners)
    }

    async fn all_listening(&self) -> Result<Option<Box<dyn Listening>>> {
        let Some(crew) = self.crew.upgrade() else {
            return Ok(None);
        };
        let (listeners, unread) = self.read_listeners(&crew).await;
        // One that may be read later is worth waiting for, whatever another's
        // reason is.
        let (passing, lasting): (Vec<_>, Vec<_>) = unread
            .into_iter()
            .partition(|(_, e)| workforce_desk::store::told_later(e));
        if let Some((_, e)) = passing.into_iter().next() {
            return Err(e.wrap_err("a boss's conversation wasn't read"));
        }
        missed(&lasting);
        Ok(self.heard_by(crew, listeners))
    }
}

/// A conversation boss and its conversation with the person.
#[derive(Clone)]
struct Listener {
    agent: String,
    oversight: Oversight,
    conversation: Uuid,
}

/// The bosses listening to one change: this hub's conversation bosses, and
/// the bosses on other hubs its links carry notices to.
struct Listeners {
    crew: Arc<CrewHub>,
    store: Arc<dyn BossStore>,
    listeners: Vec<Listener>,
    linked: Vec<remote::Linked>,
    bus: Arc<dyn BossBus>,
}

#[async_trait]
impl Listening for Listeners {
    async fn address(&self, noticed: Noticed<'_>) -> Option<Box<dyn Addressed>> {
        let mut inbox = Vec::new();
        let mut digests: Vec<NewDigest> = Vec::new();
        for l in &self.listeners {
            for d in drafts(&self.crew, noticed, &l.agent, &l.oversight).await {
                if let Some(digest) = &d.digest {
                    kept_once(&mut digests, digest);
                }
                inbox
                    .push(super::channels::routed(self.store.as_ref(), d.to(l.conversation)).await);
            }
        }
        let mut outbox = Vec::new();
        for l in &self.linked {
            outbox.extend(remote::outgoing(&self.crew, noticed, l).await);
        }
        let phone = match noticed {
            Noticed::Line(m) => m.via,
            Noticed::Session(_) | Noticed::Charge(_) => None,
        };
        (!inbox.is_empty() || !outbox.is_empty()).then(|| {
            Box::new(Inbox {
                digests,
                notices: inbox,
                outbox,
                bus: Arc::clone(&self.bus),
                outboxed: self.crew.outboxed().clone(),
                phone,
            }) as Box<dyn Addressed>
        })
    }
}

/// Keeps `digest` among `digests` once: a turn heard by more than one boss
/// is the person's to answer when it is so for any of them.
fn kept_once(digests: &mut Vec<NewDigest>, digest: &NewDigest) {
    match digests.iter_mut().find(|kept| kept.id == digest.id) {
        Some(kept) => kept.facts.persons |= digest.facts.persons,
        None => digests.push(digest.clone()),
    }
}

/// Notices addressed, written together after the turns they tell of, and
/// their conversations, uplinks and the cards of those turns woken once
/// they are.
struct Inbox {
    digests: Vec<NewDigest>,
    notices: Vec<NewNotice>,
    outbox: Vec<Outgoing>,
    bus: Arc<dyn BossBus>,
    outboxed: tokio::sync::watch::Sender<u64>,
    /// The phone whose words they tell of, if one's.
    phone: Option<Uuid>,
}

#[async_trait]
impl Addressed for Inbox {
    async fn record(&self, tx: &Transaction<'_>) -> Result<()> {
        for d in &self.digests {
            digest_in(tx, d).await?;
        }
        speaking(self.phone, async {
            for notice in &self.notices {
                record_in(tx, notice).await?;
            }
            Ok::<_, eyre::Report>(())
        })
        .await?;
        for n in &self.outbox {
            workforce_desk::boss_outbox::put(tx, n).await?;
        }
        Ok(())
    }

    async fn recorded(&self, tx: &Transaction<'_>) -> Result<bool> {
        for notice in &self.notices {
            if !recorded_in(tx, notice).await? {
                return Ok(false);
            }
        }
        for n in &self.outbox {
            if !workforce_desk::boss_outbox::has(tx, n).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn committed(&self) {
        let woken: std::collections::BTreeSet<Uuid> =
            self.notices.iter().map(|n| n.conversation).collect();
        for conversation in woken {
            self.bus.kick(conversation).await;
        }
        if !self.outbox.is_empty() {
            self.outboxed.send_modify(|n| *n += 1);
        }
        if !self.digests.is_empty() {
            super::digest::wake();
        }
    }
}

/// A notice before it is addressed to a conversation, with the turn it
/// tells of when it keeps one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Draft {
    kind: NoticeKind,
    about: Option<String>,
    dedupe: String,
    text: String,
    at: DateTime<Utc>,
    digest: Option<NewDigest>,
}

impl Draft {
    fn to(self, conversation: Uuid) -> NewNotice {
        NewNotice {
            conversation,
            kind: self.kind,
            source: SOURCE.into(),
            about: self.about,
            dedupe: self.dedupe,
            text: self.text,
            at: self.at,
            digest: self.digest.map(|d| d.id),
        }
    }
}

/// How a notice tells of a session's turn: by the card of the turn kept on
/// this hub, or, for a boss on another hub that can't read it, by quoting
/// its reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Telling {
    Digested,
    Quoted,
}

/// What `noticed` tells the boss `agent`, overseeing with `o`.
async fn drafts(crew: &CrewHub, noticed: Noticed<'_>, agent: &str, o: &Oversight) -> Vec<Draft> {
    match noticed {
        Noticed::Session(change) => {
            let standing = standing(crew, change, agent, o).await;
            session_drafts(change, &standing, crew.desk().timezone(), Telling::Digested)
        }
        Noticed::Line(m) => line_draft(m, agent, &line_standing(crew, m, agent, o))
            .into_iter()
            .collect(),
        Noticed::Charge(c) => {
            let label = crew
                .desk()
                .view(c.session)
                .map_or_else(|_| c.session.to_string(), |v| v.label().to_string());
            charge_draft(c, agent, &label).into_iter().collect()
        }
    }
}

/// Where a boss stands toward a session, as the hub reads it now.
#[derive(Debug, Clone, Default)]
struct Standing {
    /// Its scope holds the session, it tracks its kind, and no other boss
    /// runs it, nor did the person take it back.
    oversees: bool,
    /// It runs the session: its charge.
    runs: bool,
    /// The person has been in the session lately: its questions are theirs.
    persons: bool,
    /// The session's ticket: its key and its title.
    ticket: Option<(String, String)>,
    /// The boss sees the session's status alone: none of its words, nor the
    /// person's in it.
    status_only: bool,
    /// The session is a review that ended asking for changes Desk gives to
    /// no session.
    unpassed: bool,
}

async fn standing(crew: &CrewHub, change: &SessionChange, agent: &str, o: &Oversight) -> Standing {
    let view = &change.session;
    let charge = crew.desk().charge_of(view.id);
    let oversees = match &charge {
        Some(c) if c.live() => c.boss == agent,
        Some(c) if c.taken_back() => false,
        _ => {
            crew.desk()
                .seen_by(&o.scope)
                .sees(view.group.as_ref().map(|g| g.id.as_str()))
                && tracked(o, &Party::session(view))
        }
    };
    if !oversees {
        return Standing::default();
    }
    Standing {
        oversees,
        runs: charge.is_some_and(|c| c.live() && c.boss == agent),
        persons: crew.person_has_questions(view, agent),
        ticket: ticket(crew, change).await,
        status_only: false,
        unpassed: unpassed(crew, change).await,
    }
}

/// Whether `change`'s session is a review whose turn finished asking for
/// changes Desk gives to no session.
async fn unpassed(crew: &CrewHub, change: &SessionChange) -> bool {
    if !change.happened.contains(&Happened::Finished) {
        return false;
    }
    let id = change.session.id;
    match change.reply.as_deref() {
        Some(reply) => crew.changes_unpassed(id, reply).await,
        None => crew.ended_unpassed(id).await,
    }
}

/// The ticket of `change`'s session, when its turn finished: its key and
/// its title.
async fn ticket(crew: &CrewHub, change: &SessionChange) -> Option<(String, String)> {
    let view = &change.session;
    match change.happened.contains(&Happened::Finished) {
        true => crew
            .desk()
            .store()
            .session_tickets(view.id)
            .await
            .inspect_err(|e| tracing::debug!(session = %view.id, error = %format!("{e:#}"), "a session's tickets weren't read for its turn's notice"))
            .ok()
            .and_then(|t| t.first().map(ticket_of)),
        false => None,
    }
}

/// A line message's place toward a boss, as the hub reads it now.
#[derive(Debug, Clone, Default)]
struct LineStanding {
    /// The boss's scope sees the row.
    seen: bool,
    /// The boss runs the session it went to.
    runs_recipient: bool,
    /// The person has been in the session it came from lately.
    persons: bool,
    /// The boss sees its sessions' status alone ([`Standing::status_only`]).
    status_only: bool,
}

fn line_standing(crew: &CrewHub, m: &LineMessage, agent: &str, o: &Oversight) -> LineStanding {
    LineStanding {
        seen: crew
            .desk()
            .seen_by(&o.scope)
            .sees_row(m.group.as_deref(), m.at),
        runs_recipient: m.to_session().is_some_and(|s| crew.runs(s, agent)),
        persons: m
            .from_session()
            .and_then(|s| crew.desk().view(s).ok())
            .is_some_and(|v| crew.person_has_questions(&v, agent)),
        status_only: false,
    }
}

fn ticket_of(t: &Ticket) -> (String, String) {
    let key = t
        .external
        .as_ref()
        .map_or_else(|| format!("#{}", t.number), |e| e.key.clone());
    (key, t.title.clone())
}

fn about_session(id: Uuid) -> String {
    format!("session:{id}")
}

/// The session a notice's `about` names ([`about_session`]), as written.
fn session_about(about: &str) -> Option<&str> {
    about.strip_prefix("session:")
}

/// A session as a boss reads it named.
fn named(view: &SessionView) -> String {
    named_as(view.label(), view.id)
}

/// The session `id`, labelled `label`, as a boss reads it named.
fn named_as(label: &str, id: impl std::fmt::Display) -> String {
    format!("“{label}” (session {id})")
}

/// What a session's words are fenced as coming from.
fn from_session(label: &str) -> String {
    format!("session {label}")
}

/// What `change` tells a boss standing toward its session as `standing`
/// says, times read in `tz`, its turn told as `telling` says.
fn session_drafts(
    change: &SessionChange,
    standing: &Standing,
    tz: Tz,
    telling: Telling,
) -> Vec<Draft> {
    let view = &change.session;
    if !standing.oversees {
        return Vec::new();
    }
    let words = !standing.status_only;
    let kept = (telling == Telling::Digested && words)
        .then(|| super::digest::outcome(&change.happened))
        .flatten()
        .map(|ended| kept(change, standing, ended));
    let quoted_reply = change.reply.as_deref().filter(|_| kept.is_none());
    let told = |head: String| match &kept {
        Some(d) => super::digest::stub(&head, d),
        None => head,
    };
    change
        .happened
        .iter()
        .filter_map(|happened| {
            let (kind, tag, text, turn) = match happened {
                Happened::Finished => {
                    let mut head = turn_end(view, standing.ticket.as_ref(), words);
                    if standing.unpassed && words {
                        head = format!("{head}\n{UNPASSED}");
                    }
                    let text = match &kept {
                        Some(_) => told(head),
                        None => format!(
                            "{head}\n{}",
                            shown(words, || final_reply(view, change.reply.as_deref()))
                        ),
                    };
                    (NoticeKind::TurnEnd, "turn_end", text, true)
                }
                Happened::Failed => (
                    NoticeKind::Failed,
                    "failed",
                    told(turn_failed(view, tz, words)),
                    true,
                ),
                Happened::Asked(q) => (
                    NoticeKind::Asked,
                    "asked",
                    told(asked(view, q, quoted_reply, standing.persons, words)),
                    true,
                ),
                Happened::Stopped(why) => (
                    NoticeKind::Failed,
                    STOPPED,
                    told(format!("{} {why}.", named(view))),
                    true,
                ),
                Happened::PersonSaid(said) if standing.runs => (
                    NoticeKind::PersonElsewhere,
                    "person",
                    format!(
                        "The person wrote into {}, which you run:\n{}",
                        named(view),
                        shown(words, || quoted_own(said, "the person"))
                    ),
                    false,
                ),
                Happened::PersonSaid(_) => return None,
            };
            let text = match &view.muted {
                Some(m) => format!(
                    "{text}\n{}",
                    crate::desk_crew::mutes::told(&m.until_words(view.updated_at, &tz))
                ),
                None => text,
            };
            Some(Draft {
                kind,
                about: Some(about_session(view.id)),
                dedupe: format!("{tag}:{}:{}", view.id, view.updated_at.timestamp_micros()),
                text,
                at: view.updated_at,
                digest: kept.clone().filter(|_| turn),
            })
        })
        .collect()
}

/// The turn `change` ended as `ended`, kept once for every boss that hears
/// of it: its whole reply, every secret in it hidden, and what it says by
/// rule, read as `standing` stands toward it.
fn kept(change: &SessionChange, standing: &Standing, ended: (Outcome, Option<&str>)) -> NewDigest {
    let view = &change.session;
    let reply = crate::redact::hide_secrets(
        change
            .reply
            .as_deref()
            .or(view.last_reply.as_deref())
            .map_or("", str::trim),
    );
    NewDigest {
        id: NewDigest::id_of(view.id, view.updated_at),
        session: view.id,
        ended_at: view.updated_at,
        outcome: ended.0,
        facts: super::digest::facts(
            view,
            &reply,
            standing.ticket.as_ref(),
            ended,
            standing.persons,
        ),
        reply,
    }
}

/// `text()` where `words` are shown, else [`UNSHOWN`].
fn shown(words: bool, text: impl FnOnce() -> String) -> String {
    match words {
        true => text(),
        false => UNSHOWN.into(),
    }
}

/// The first lines of the notice of `view`'s turn ending: where it works,
/// on what ticket, and what it still waits on.
fn turn_end(view: &SessionView, ticket: Option<&(String, String)>, words: bool) -> String {
    let mut lines = vec![format!("{} finished its turn.", named(view))];
    let mut facts = vec![format!("folder {}", view.cwd)];
    let ticket = ticket.filter(|_| words);
    facts.extend(
        view.branch
            .as_ref()
            .filter(|_| words)
            .map(|b| format!("branch {b}")),
    );
    facts.extend(ticket.map(|(key, _)| format!("ticket {key}")));
    lines.push(format!("It works in {}.", facts.join(", ")));
    lines.extend(ticket.map(|(key, title)| {
        format!(
            "Its ticket's title:\n{}",
            quoted(title, &format!("ticket {key}"))
        )
    }));
    match view.waiting_on() {
        0 => {}
        1 => lines.push("It still waits on 1 piece of work it started.".into()),
        n => lines.push(format!("It still waits on {n} pieces of work it started.")),
    }
    lines.join("\n")
}

/// The reply `view`'s turn ended on, fenced: heard whole, else as Desk
/// kept it; past [`REPLY_MAX`], its end.
fn final_reply(view: &SessionView, reply: Option<&str>) -> String {
    let Some(reply) = reply
        .or(view.last_reply.as_deref())
        .map(str::trim)
        .filter(|r| !r.is_empty())
    else {
        return "It ended with no reply Desk heard.".into();
    };
    let (cut, kept) = clipped(reply, REPLY_MAX);
    let head = match cut {
        None => "Its final reply:".to_string(),
        Some(length) => format!(
            "Its final reply, its last {REPLY_MAX} of {length} characters (crew.read gives the rest):"
        ),
    };
    format!("{head}\n{}", reported(&kept, &from_session(view.label())))
}

/// `text`, past `most` characters its end: with its whole length when it
/// was cut. One that is cut has its credentials redacted first, so its end
/// never starts inside one, past what any pattern knows.
fn clipped(text: &str, most: usize) -> (Option<usize>, String) {
    if text.chars().count() <= most {
        return (None, text.to_string());
    }
    let safe = workforce_common::redact::redact_secrets(text);
    let length = safe.chars().count();
    match length.checked_sub(most).filter(|cut| *cut > 0) {
        None => (None, safe),
        Some(cut) => (Some(length), safe.chars().skip(cut).collect()),
    }
}

/// `text` from `from` fenced as outside data, past [`REPLY_MAX`] its end,
/// said so.
fn quoted(text: &str, from: &str) -> String {
    clipped_in(text, REPLY_MAX, |kept| reported(kept, from))
}

/// `text` a session asks the boss, from `from`, fenced as outside data,
/// past [`ASK_MAX`] its end, said so.
fn quoted_ask(text: &str, from: &str) -> String {
    clipped_in(text, ASK_MAX, |kept| reported(kept, from))
}

/// `text`, the person's or the boss's own, fenced as theirs: past
/// [`OWN_MAX`] its end, said so.
pub(crate) fn quoted_own(text: &str, from: &str) -> String {
    clipped_in(text, OWN_MAX, |kept| own(kept, from))
}

/// `text` of `item`, fenced by where its words came from: as outside data
/// when a source read them from outside Desk (a mail, a message, an
/// invitation, a ticket), else as the person's or the boss's own.
pub(crate) fn quoted_item(item: &OpenItem, text: &str, from: &str) -> String {
    match item.needs.is_some_and(NeedsKind::outside) {
        true => quoted(text, from),
        false => quoted_own(text, from),
    }
}

/// `text`, a notice's, fenced already: within `most` characters as it is;
/// past them, what it fences cut to its end and fenced again as from
/// `from`, as outside data when any of it was.
pub(crate) fn refenced(text: &str, most: usize, from: &str) -> String {
    if text.chars().count() <= most {
        return text.to_string();
    }
    let outside = carries_fence(text);
    clipped_in(&unfenced(text), most, |kept| match outside {
        true => reported(kept, from),
        false => own(kept, from),
    })
}

/// `text` past `most` characters cut to its end, fenced by `fence`, with
/// how much of it there was when cut.
fn clipped_in(text: &str, most: usize, fence: impl Fn(&str) -> String) -> String {
    let (cut, kept) = clipped(text, most);
    let fenced = fence(&kept);
    match cut {
        None => fenced,
        Some(length) => format!("(its last {most} of {length} characters)\n{fenced}"),
    }
}

fn turn_failed(view: &SessionView, tz: Tz, words: bool) -> String {
    let why = view
        .failed
        .as_deref()
        .filter(|_| words)
        .unwrap_or("its turn failed");
    let resets = view
        .failure
        .as_ref()
        .and_then(|f| f.limit())
        .and_then(|hit| hit.resets_at)
        .map(|at| {
            format!(
                " It resets {}.",
                at.with_timezone(&tz).format("%a %-d %b %H:%M")
            )
        })
        .unwrap_or_default();
    format!("{} stopped: {why}.{resets}", named(view))
}

fn asked(
    view: &SessionView,
    q: &ItemQuestion,
    reply: Option<&str>,
    persons: bool,
    words: bool,
) -> String {
    let label = view.label();
    let mut lines = vec![
        format!("{} ended its turn asking:", named(view)),
        shown(words, || quoted_ask(&q.text, &from_session(label))),
    ];
    lines.extend(
        q.options
            .as_ref()
            .filter(|o| words && !o.is_empty())
            .map(|o| quoted_ask(&o.join("\n"), &from_session(label)))
            .map(|o| format!("Its options:\n{o}")),
    );
    if words && reply.is_some_and(|r| r.trim() != q.text.trim()) {
        lines.push(final_reply(view, reply));
    }
    lines.push("It waits on an answer.".into());
    lines.extend(persons.then(|| PERSONS.to_string()));
    lines.join("\n")
}

/// The notice of `view`'s request `p`, a `class` step its boss decides.
fn request_draft(view: &SessionView, p: &PendingApproval, class: Class) -> Draft {
    Draft {
        kind: NoticeKind::Request,
        about: Some(about_session(view.id)),
        dedupe: format!("request:{}", p.id),
        text: request_text(
            &Asker {
                named: named(view),
                label: view.label(),
            },
            &p.tool,
            &p.detail,
            p.why.as_deref(),
            class.as_str(),
            p.id,
        ),
        at: p.since,
        digest: None,
    }
}

/// A session as a notice names it, and its label, which its own words are
/// fenced as coming from.
struct Asker<'a> {
    named: String,
    label: &'a str,
}

/// What a boss is told of a request, `approval`, of `asker` to run `tool`
/// on `detail`, a `class` step, its engine saying `why`.
fn request_text(
    asker: &Asker<'_>,
    tool: &str,
    detail: &str,
    why: Option<&str>,
    class: &str,
    approval: Uuid,
) -> String {
    let from = from_session(asker.label);
    let mut lines = vec![
        format!(
            "{} waits on your decision to allow a {} step ({tool}):",
            asker.named,
            class.replace('_', " "),
        ),
        quoted_ask(detail, &from),
    ];
    lines.extend(why.map(|why| format!("Its engine says: {}", quoted_ask(why, &from))));
    lines.push(format!(
        "Allow or deny it with crew.decide (request {approval})."
    ));
    lines.join("\n")
}

/// What line message `m`, as its row now is, tells the boss `agent`.
fn line_draft(m: &LineMessage, agent: &str, standing: &LineStanding) -> Option<Draft> {
    if !standing.seen {
        return None;
    }
    let to_agent = m.to.kind == PartyKind::Manager && m.to.id == agent;
    let from_agent = m.from.kind == PartyKind::Manager && m.from.id == agent;
    let (kind, about, dedupe, text) = match (m.kind, m.from.kind) {
        (LineKind::Ask, PartyKind::Session) if to_agent && m.asked == Some(Asked::Open) => (
            NoticeKind::Asked,
            m.from_session(),
            format!("asked:{}", m.id),
            line_asked(
                &Asker {
                    named: format!("“{}”", m.from.name),
                    label: &m.from.name,
                },
                &OnLine {
                    id: m.id,
                    text: &m.text,
                    details: m.details.as_deref(),
                    chose: m.chose.as_deref(),
                    words: !standing.status_only,
                },
                standing.persons,
            ),
        ),
        (_, PartyKind::Manager) if from_agent => (
            NoticeKind::Delivery,
            m.to_session(),
            format!("delivery:{}:{}", m.id, m.delivery.as_str()),
            delivery(
                &m.to.name,
                m.id,
                &m.text,
                undelivered(m.delivery)?,
                !standing.status_only,
            ),
        ),
        (LineKind::Tell | LineKind::Answer, PartyKind::You) if standing.runs_recipient => (
            NoticeKind::PersonElsewhere,
            m.to_session(),
            format!("person:{}", m.id),
            person_on_line(m, !standing.status_only),
        ),
        _ => return None,
    };
    Some(Draft {
        kind,
        about: about.map(about_session),
        dedupe,
        text,
        at: m.updated_at,
        digest: None,
    })
}

/// Why a message's delivery says it never went in, and never will; none
/// while it may yet, or did.
fn undelivered(d: Delivery) -> Option<&'static str> {
    match d {
        Delivery::Unreceived => {
            Some("it never showed there, though Desk tried twice; it isn't put in again")
        }
        Delivery::Refused => Some("the session has gone"),
        Delivery::Withdrawn => Some(
            "it was withdrawn before it went in: the person runs it now or took your message back, or the question it replied to was answered",
        ),
        Delivery::Queued
        | Delivery::Held
        | Delivery::Handed
        | Delivery::Delivered
        | Delivery::Noted => None,
    }
}

/// A message on a session's line, as a notice quotes it.
struct OnLine<'a> {
    id: Uuid,
    text: &'a str,
    details: Option<&'a str>,
    chose: Option<&'a str>,
    /// Its words are shown.
    words: bool,
}

fn line_asked(asker: &Asker<'_>, m: &OnLine<'_>, persons: bool) -> String {
    let from = from_session(asker.label);
    let mut lines = vec![
        format!("{} asks you on its line (message {}):", asker.named, m.id),
        shown(m.words, || quoted_ask(m.text, &from)),
    ];
    lines.extend(m.details.filter(|_| m.words).map(|d| quoted_ask(d, &from)));
    lines.extend(m.chose.filter(|_| m.words).map(|c| {
        format!(
            "If no answer comes in time, it goes ahead with: {}",
            quoted_ask(c, &from)
        )
    }));
    lines.extend(persons.then(|| PERSONS.to_string()));
    lines.join("\n")
}

/// Your message `id` to `to`, saying `text`, never delivered for `why`:
/// what it said where `words` are shown.
fn delivery(to: &str, id: Uuid, text: &str, why: &str, words: bool) -> String {
    let said = match words {
        true => format!(" It said:\n{}", quoted_own(text, "you")),
        false => String::new(),
    };
    format!("Your message to “{to}” (message {id}) was not delivered: {why}.{said}")
}

fn person_on_line(m: &LineMessage, words: bool) -> String {
    let did = match m.kind {
        LineKind::Answer => "answered the question of",
        _ => "wrote to",
    };
    format!(
        "The person {did} “{}”, which you run, from Desk:\n{}",
        m.to.name,
        shown(words, || quoted_own(&m.text, "the person"))
    )
}

/// What charge `c`, as its row now is, tells the boss `agent`: that the
/// person took back `label`, a session it ran.
fn charge_draft(c: &Charge, agent: &str, label: &str) -> Option<Draft> {
    let at = c
        .released_at
        .filter(|_| c.taken_back() && c.boss == agent)?;
    Some(Draft {
        kind: NoticeKind::PersonElsewhere,
        about: Some(about_session(c.session)),
        dedupe: format!("taken_back:{}:{}", c.session, at.timestamp_micros()),
        text: left_alone(&named_as(label, c.session)),
        at,
        digest: None,
    })
}

pub(crate) mod machine;
mod quiet;
pub(crate) mod remote;
#[cfg(test)]
mod tests;
mod unanswered;

pub(crate) use unanswered::{claims_lapsed, settled_in};
