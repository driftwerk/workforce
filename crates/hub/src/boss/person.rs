//! The person's own words to a boss that runs its DM as one conversation
//! (DW-868 §8.1, §9.4), in that DM, a thread of it or its Slack thread: one
//! input to that conversation, or the thread's own, recorded as a `person`
//! notice its running turn takes in or its next turn starts on, never a turn
//! of their own beside the boss's.
//! Shown in the DM as they sent them, and kept once however often Desk or
//! Slack sends them again.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_common::channels::desk::{
    dm_thread_channel, DeskFile, DeskMark, DeskPlace, DeskTarget, DeskTurnContext,
};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{
    MessageRole, SessionAttachment, SessionMessage, SessionStore, TranscriptEntry,
};
use workforce_common::trust::TrustLevel;
use workforce_core::origin::MessageOrigin;
use workforce_desk::attachments::MAX_PER_MESSAGE;
use workforce_desk::phone::{speaker, PhoneRefused};

use super::store::{Conversation, NewNotice, Notice, NoticeKind, PauseWhy};
use super::{conversation, notices, Bosses};
use crate::desk_crew::CrewHub;
use crate::gateway::GatewayState;
use crate::serve::AgentService;

/// What an edit sent to a boss's conversation is answered with: its boss
/// may have acted on the words already.
pub(crate) const NO_EDITS: &str =
    "Your boss has that message already, so it wasn't changed: send what changed as a new message.";

/// What a message that couldn't be kept for the boss is answered with.
pub(crate) const UNKEPT: &str = "That wasn't kept just now: send it again.";

/// Where the person said their words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via<'a> {
    /// Their DM with the boss in Desk.
    Desk,
    /// A thread in that DM, on the DM's message of this id: the boss
    /// answers them there.
    Thread(&'a str),
    /// The boss's Slack thread with them ([`super::slack`]).
    Slack,
}

/// Where the person's words said aloud in Desk come from
/// ([`NewNotice::source`]): their answer is heard, so it is owed sooner.
pub(crate) const SPOKEN: &str = "desk:spoken";

impl<'a> Via<'a> {
    /// Where in Desk words sent to `place` were said: the DM, or a thread
    /// in it.
    pub(crate) fn desk(place: &'a DeskPlace) -> Self {
        match place {
            DeskPlace::Dm {
                thread: Some(parent),
            } => Self::Thread(parent),
            _ => Self::Desk,
        }
    }

    /// Where their notice comes from ([`NewNotice::source`]).
    pub(super) fn source(self) -> &'static str {
        match self {
            Self::Desk | Self::Thread(_) => "desk",
            Self::Slack => "slack",
        }
    }

    /// Their notice's key, by the id the place they said them in gives them,
    /// and the thread they are in.
    pub(crate) fn dedupe(self, id: &str) -> String {
        match self {
            Self::Desk => format!("dm:{id}"),
            Self::Thread(parent) => format!("thread:{parent}:{id}"),
            Self::Slack => format!("slack:{id}"),
        }
    }

    /// The place and own id of the person's words whose notice is keyed
    /// `dedupe` ([`Via::dedupe`]).
    pub(crate) fn of_dedupe(dedupe: &'a str) -> Option<(Self, &'a str)> {
        match dedupe.split_once(':')? {
            ("dm", id) => Some((Self::Desk, id)),
            ("thread", rest) => rest
                .split_once(':')
                .map(|(parent, id)| (Self::Thread(parent), id)),
            ("slack", id) => Some((Self::Slack, id)),
            _ => None,
        }
    }

    /// The thread of the DM they were said in, if any.
    pub(crate) fn thread(self) -> Option<&'a str> {
        match self {
            Self::Thread(parent) => Some(parent),
            Self::Desk | Self::Slack => None,
        }
    }

    /// Whether they were said where the boss names `place`: a thread of the
    /// DM by its id, or the DM ([`DM`]), whose Slack thread is another view
    /// of it.
    pub(crate) fn said_in(self, place: &str) -> bool {
        self.thread().map_or(place == DM, |parent| parent == place)
    }

    /// Who the boss reads they are from.
    fn from(self) -> String {
        match self {
            Self::Desk => "the person".into(),
            Self::Thread(parent) => format!("the person, in thread {parent} of your DM"),
            Self::Slack => "the person, in Slack".into(),
        }
    }
}

/// Where a boss's words to its person go in Desk: their DM, or its
/// `thread` ([`thread_of`] the words it answers).
pub(crate) fn told_target(thread: Option<String>) -> DeskTarget {
    DeskTarget::of_turn(&DeskPlace::Dm { thread }, DESK_CHANNEL, None, false)
}

/// Where the words of `c`'s boss go in Desk: `thread` of its main DM, by
/// default its own thread ([`own_thread`]).
pub(crate) fn told_in(c: &Conversation, thread: Option<String>) -> DeskTarget {
    told_target(thread.or_else(|| own_thread(c).map(str::to_string)))
}

/// The thread of its main DM `c`'s words go to by default: the one a child
/// is, but Watch's, which hangs on no row there, so its words reach the DM
/// itself (DW-1302 §3.2).
pub(crate) fn own_thread(c: &Conversation) -> Option<&str> {
    c.anchor()
        .filter(|_| c.child.as_ref().is_some_and(|k| !k.watch))
}

/// What a boss names its DM by where it may name one of its threads.
pub(crate) const DM: &str = "dm";

/// The field of what a boss is told of its words to the person that says
/// where they reached them: a thread of their DM by its id, or [`DM`].
pub(crate) const LANDED: &str = "landed";

/// What a boss is told when `place`, where it would answer the person, is
/// no thread their words this turn came from.
pub(crate) fn unwritten(place: &str) -> String {
    format!("they wrote nothing in thread {place} this turn: name the thread their words came from, or {DM}.")
}

/// What a reply in a thread on a message no longer in the boss's DM is
/// answered with.
pub(crate) const NO_PARENT: &str =
    "That thread's message is no longer in your conversation with your boss, so it wasn't sent: write in the conversation instead.";

/// The person's message to the boss, as Desk or Slack sent it.
#[derive(Debug, Clone)]
pub(crate) struct Words<'a> {
    /// Its own id where it was said, which a send again of it names.
    pub id: String,
    /// What the model reads: secrets as markers.
    pub text: &'a str,
    /// What the DM shows.
    pub shown: &'a str,
    /// Its place in the DM, and who said it.
    pub mark: DeskMark,
    pub trust: Option<TrustLevel>,
    pub via: Via<'a>,
    /// The files it carried, in the order they were attached.
    pub files: &'a [SessionAttachment],
    /// What the hub says of files it carried that the boss can't see.
    pub unseen: Option<String>,
    /// Said aloud, its answer heard.
    pub spoken: bool,
    /// Where it came from.
    pub origin: Option<MessageOrigin>,
}

impl Words<'_> {
    /// Who the boss reads they are from, and by which app and how they were
    /// put in where that is known. Slack's say so already.
    fn from(&self) -> String {
        let from = self.via.from();
        let by = self
            .origin
            .filter(|_| !matches!(self.via, Via::Slack))
            .and_then(crate::message_origin::known);
        match by {
            Some(by) => format!("{from}, by {by}"),
            None => from,
        }
    }
}

/// Gives the person's DM message to the conversation `session_id` is: the
/// boss's main one, or for a thread of its DM the helper or Watch it is,
/// or the helper started on its row ([`beside`], [`super::helpers::on_row`]),
/// when the boss of `service` runs that DM as one
/// now and `owner` is its person: the DM
/// of a boss of this hub's Desk, or the boss conversation of their Desk
/// group elsewhere that a boss here runs. `None` when it isn't such a DM,
/// or the message is a command or another agent's hand-off, so it runs as
/// any turn does. Else what the person is answered with when it couldn't be
/// given.
pub(crate) async fn given(
    state: &GatewayState,
    service: &Arc<AgentService>,
    session_id: &str,
    owner: &str,
    desk: &DeskTurnContext,
    words: Words<'_>,
) -> Option<Result<(), String>> {
    if !matches!(desk.turn.place, DeskPlace::Dm { .. })
        || desk.turn.is_hand_off()
        || crate::commands::command_of(words.shown, !words.files.is_empty()).is_some()
    {
        return None;
    }
    let crew = crate::desk_crew::for_service(service);
    let bosses = crew
        .as_ref()
        .and_then(|crew| crew.bosses())
        .or(state.boss.as_ref())?
        .clone();
    let dm = match words.via {
        Via::Thread(_) => match service.sessions.find(DESK_CHANNEL, owner) {
            Ok(dm) => dm?.id,
            Err(e) => {
                tracing::warn!(session = session_id, error = %format!("{e:#}"), "the DM of the person's thread couldn't be read");
                return Some(Err(UNKEPT.into()));
            }
        },
        _ => session_id.to_string(),
    };
    let id = dm.parse::<Uuid>().ok()?;
    let found = match bosses.store.conversation(id).await {
        Ok(found) => found,
        Err(e) => {
            let boss_dm = service
                .sessions
                .get(&dm)
                .ok()
                .flatten()
                .is_some_and(|s| s.is_boss_conversation());
            if !boss_dm {
                return None;
            }
            tracing::warn!(session = session_id, error = %format!("{e:#}"), "the person's message to their boss couldn't be given to its conversation");
            return Some(Err(UNKEPT.into()));
        }
    };
    let main =
        found.filter(|c| c.key.person == owner && c.key.agent == service.agent_id.as_str())?;
    let here = crew
        .as_deref()
        .filter(|crew| conversation::running(crew, &main).is_some());
    if here.is_none() && !super::remote::conversing(state, service, &main) {
        return None;
    }
    let started = desk.turn.thread_started();
    if desk.turn.edit.is_some() {
        return Some(Err(NO_EDITS.into()));
    }
    let hears = match words.via {
        Via::Thread(parent) => {
            let lets = match lets_work(here).await {
                Ok(lets) => lets,
                Err(refused) => return Some(Err(refused.said().into())),
            };
            let helpers = here.is_some() && !super::remote::is_remote(service, &main) && lets;
            let opened = beside(
                &bosses,
                service,
                &main,
                (session_id, &dm),
                parent,
                (started.is_some(), helpers),
            );
            match opened.await {
                Ok(Ok(hears)) => hears,
                Ok(Err(refused)) => return Some(Err(refused.into())),
                Err(e) => {
                    tracing::warn!(session = session_id, error = %format!("{e:#}"), "who hears the person's thread couldn't be read");
                    return Some(Err(UNKEPT.into()));
                }
            }
        }
        Via::Desk | Via::Slack => Hears::Now(Box::new(main.clone())),
    };
    let (files, shown, unopened) = openable(&service.sessions, &main, words.files).await;
    let words = Words {
        files: &files,
        mark: DeskMark {
            files: shown,
            ..words.mark
        },
        unseen: not_opened(&unopened).as_deref().map(unseen),
        ..words
    };
    if let Some(parent) = started {
        let kept = crate::desk_conversations::keep_thread_parent(
            service.sessions.as_ref(),
            &main.key.agent,
            owner,
            &parent,
            words.shown,
            DeskMark {
                noticed: true,
                ..crate::desk_conversations::parent_mark(words.mark.files.clone())
            },
            words.origin,
        );
        if let Err(e) = kept {
            tracing::warn!(conversation = %main.id, error = %format!("{e:#}"), "the message starting the person's thread wasn't kept in their DM");
            return Some(Err(UNKEPT.into()));
        }
    }
    let sessions = service.sessions.as_ref();
    let (c, waited) = match hears {
        Hears::Now(c) => (*c, Waited::default()),
        Hears::Helper(thread) => {
            let tz = here.map_or(chrono_tz::UTC, |crew| crew.desk().timezone());
            let on = words.via.thread().unwrap_or_default();
            let shown = row(main.id, words.clone());
            let found = match heard(sessions, thread, main.id, &words) {
                Ok(heard) => {
                    let given = (&heard, &shown);
                    super::helpers::on_row(&bosses, sessions, &main, (thread, on), given, tz).await
                }
                Err(e) => Err(e),
            };
            match found {
                Ok(Some((helper, given))) => (
                    helper,
                    Waited {
                        again: given,
                        ..Waited::default()
                    },
                ),
                Ok(None) => (main, Waited::default()),
                Err(e) => {
                    tracing::warn!(session = session_id, error = %format!("{e:#}"), "the helper on the person's thread couldn't be read or started");
                    return Some(Err(UNKEPT.into()));
                }
            }
        }
    };
    Some(spoke_after(here, &bosses, sessions, &c, words, waited).await)
}

/// Who hears the person in a thread of their DM.
#[derive(Debug)]
enum Hears {
    /// This conversation: a helper at work, or main.
    Now(Box<Conversation>),
    /// The helper on the row the thread kept in this session is on, started
    /// or started again for them ([`super::helpers::on_row`]).
    Helper(Uuid),
}

/// Who hears the person in the thread of `main`'s DM `dm` on its row
/// `parent`, kept in the session `session`: the helper on that row, found
/// or started ([`super::helpers::on_row`]), where `helpers` may be started
/// beside main (DW-1231 §3.1); else its helper's when it is one's (Watch
/// hangs on no row, DW-1302 §3.2), and main's own for the rest, which
/// answers there. A message that `started` its thread on itself is a new
/// message of the DM, and main's. Else why not: it is another's, or on no
/// row of the DM and not just `started`.
async fn beside(
    bosses: &Bosses,
    service: &AgentService,
    main: &Conversation,
    (session, dm): (&str, &str),
    parent: &str,
    (started, helpers): (bool, bool),
) -> Result<Result<Hears, &'static str>> {
    let Ok(id) = session.parse::<Uuid>() else {
        return Ok(Err(NO_PARENT));
    };
    if let Some(c) = bosses.store.conversation(id).await? {
        let hears = c
            .child
            .as_ref()
            .filter(|k| k.parent == main.id)
            .map(|k| k.hears_the_person());
        return Ok(match (hears, helpers) {
            (None, _) => Err(NO_PARENT),
            (Some(_), true) => Ok(Hears::Helper(id)),
            (Some(true), false) => Ok(Hears::Now(Box::new(c))),
            (Some(false), false) => Ok(Hears::Now(Box::new(main.clone()))),
        });
    }
    let sessions = service.sessions.as_ref();
    let on_a_row =
        started || crate::desk_conversations::parent_in_dm(sessions, dm, &main.key.person, parent)?;
    Ok(match (on_a_row, helpers && !started) {
        (false, _) => Err(NO_PARENT),
        (true, true) => Ok(Hears::Helper(id)),
        (true, false) => Ok(Hears::Now(Box::new(main.clone()))),
    })
}

/// Of `files` the person sent `c`, those its boss can open, in order and
/// at most as many as a message carries: the ones it was given whole, and
/// those of its store the person may read. Then the latter as their mark
/// carries them, as any message's, and the names of those it can't open.
pub(crate) async fn openable(
    sessions: &Arc<dyn SessionStore>,
    c: &Conversation,
    files: &[SessionAttachment],
) -> (Vec<SessionAttachment>, Vec<DeskFile>, Vec<String>) {
    let (sent, over) = files.split_at(files.len().min(MAX_PER_MESSAGE));
    let shown = crate::desk_attachments::carried(
        Arc::clone(sessions),
        &c.key.agent,
        &c.key.person,
        Some(sent),
    )
    .await;
    let opens = |f: &SessionAttachment| match &f.artifact_id {
        Some(id) => shown.iter().any(|s| &s.artifact_id == id),
        None => !f.data.is_empty(),
    };
    let (open, unopened): (Vec<_>, Vec<_>) = sent.iter().cloned().partition(opens);
    let unopened = unopened
        .iter()
        .chain(over)
        .map(|f| f.filename.clone())
        .collect();
    (open, shown, unopened)
}

/// What a boss is told of the files `names` the person sent that it can't
/// open. `None` for none.
pub(crate) fn not_opened(names: &[String]) -> Option<String> {
    let it = match names {
        [] => return None,
        [_] => "it",
        _ => "them",
    };
    let names = names
        .iter()
        .map(|n| format!("{n:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "The person attached {names}, which you can't open: ask them to send {it} again if you need {it}."
    ))
}

/// `text`, the hub's of files the person attached that their boss can't
/// see, which may quote what a channel said of them, fenced as the hub's
/// own: read as data, it doesn't make the turn reading it one steered by
/// outside content.
pub(crate) fn unseen(text: &str) -> String {
    crate::desk_crew::own(text, "the hub, of files the person attached")
}

/// How the person's words waited before they were given.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Waited {
    /// When the hub had them, when they waited: a Stop the person put on
    /// after that isn't lifted by them.
    pub since: Option<DateTime<Utc>>,
    /// Whether giving them was begun before and may have been cut short,
    /// or a helper started with them was given them as it started: what is
    /// done the first time they are kept is done again.
    pub again: bool,
}

/// Gives the person's `words`, which `waited`, to `c`, which its boss runs
/// as one conversation ([`take_after`]), their go-on lifting what holds it
/// back the first time they are kept when its boss is of this hub's Desk
/// (`crew`): else what they are answered with. From a phone that may do
/// nothing now, they aren't given.
pub(crate) async fn spoke_after(
    crew: Option<&CrewHub>,
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    c: &Conversation,
    words: Words<'_>,
    waited: Waited,
) -> Result<(), String> {
    let lets = lets_work(crew)
        .await
        .map_err(|refused| refused.said().to_string())?;
    if let Some(crew) = crew {
        crew.dm_sent(&c.key.agent);
    }
    let said = words.text;
    let new = take_after(bosses, sessions, c, words, waited, lets).await.map_err(|e| {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the person's message to their boss wasn't kept");
        UNKEPT.to_string()
    })?;
    let limits = crew
        .and_then(CrewHub::conversation_limits)
        .filter(|_| new && lets);
    if let Some(limits) = limits {
        match limits.person_wrote(&c.key, said).await {
            Ok(Some(id)) => bosses.bus.kick(id).await,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the person's go on to their boss wasn't kept")
            }
        }
    }
    Ok(())
}

/// Whether the person's words may let work go on, lifting what holds a
/// boss back or starting a helper: a phone's do only while that phone may
/// run things, when its boss is of this hub's Desk (`crew`). An error says
/// why that phone may do nothing at all.
async fn lets_work(crew: Option<&CrewHub>) -> Result<bool, PhoneRefused> {
    match (speaker(), crew) {
        (None, _) => Ok(true),
        (Some(phone), Some(crew)) => crew.phone_runs(phone).await,
        (Some(_), None) => Ok(false),
    }
}

/// [`take_after`], of words given at once.
#[cfg(test)]
pub(crate) async fn take(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    c: &Conversation,
    words: Words<'_>,
) -> Result<bool> {
    take_after(bosses, sessions, c, words, Waited::default(), true).await
}

/// Gives `words` to `c`: their message kept in its DM and its archive
/// unless there already, so the files a running turn hears of can be
/// opened, then its `person` notice recorded, and `c` woken; the
/// first time either is new, their Stop is lifted when they may let work go
/// on (`lets`). Given again, nothing is kept twice, and a Stop put on since
/// stays. Main is told them instead when `c` is a channel paused with
/// channels off or a helper that ended. Whether they were new, or were
/// being given before (`waited`).
async fn take_after(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    c: &Conversation,
    words: Words<'_>,
    waited: Waited,
    lets: bool,
) -> Result<bool> {
    let heard = heard(sessions, c.id, c.root(), &words)?;
    let (via, text) = (words.via, words.text);
    let shown = super::dm::keep_once_where(sessions, c, via, &row(c.root(), words))?.1;
    let unheard = c
        .pause
        .as_ref()
        .is_some_and(|p| p.why == PauseWhy::Channels)
        || super::helpers::is_ended(c);
    if unheard && bosses.store.noticed(c.id, &heard.dedupe).await?.is_some() {
        return Ok(shown || waited.again);
    }
    if unheard {
        super::channels::wrote_to_main(bosses, c, &heard, text).await?;
        return Ok(shown || waited.again);
    }
    let noticed = bosses.store.record(&heard).await?.is_some();
    let new = noticed || shown || waited.again;
    match new && lets {
        true => match waited.since {
            Some(at) => conversation::person_spoke_at(bosses, c, at).await?,
            None => conversation::person_spoke(bosses, c).await?,
        },
        false => bosses.bus.kick(c.id).await,
    }
    Ok(new)
}

/// The `person` notice of `words` given the conversation `to` of the family
/// whose main is `root` ([`notice`]), quoting the message of main's DM
/// their thread is on when they wrote in one on another.
fn heard(
    sessions: &dyn SessionStore,
    to: Uuid,
    root: Uuid,
    words: &Words<'_>,
) -> Result<NewNotice> {
    let on = match words.via {
        Via::Thread(parent) if parent != words.id => {
            crate::desk_surface::message_in_chain(sessions, &root.to_string(), parent)?
                .map(|(_, entry)| quoted_on(&entry))
        }
        _ => None,
    };
    Ok(notice(to, words, on.as_deref()))
}

/// The DM's row of `words` in the family whose main is `conversation`,
/// with their files: its id the same each time Desk sends them, and
/// whichever of the family hears them, so a save that races another keeps
/// one.
fn row(conversation: Uuid, words: Words<'_>) -> SessionMessage {
    let files = (!words.files.is_empty()).then(|| words.files.to_vec());
    SessionMessage {
        id: row_id(conversation, &words.id),
        desk: Some(DeskMark {
            noticed: true,
            ..words.mark
        }),
        origin: words.origin,
        ..SessionMessage::user(words.shown, Some(&words.id), files, words.trust)
    }
}

/// The id of the DM's row of the person's words `id` in conversation
/// `conversation`.
pub(super) fn row_id(conversation: Uuid, id: &str) -> String {
    Uuid::new_v5(&conversation, id.as_bytes()).to_string()
}

/// The files of the person's words `id` that `c`'s DM keeps already, when
/// it does.
pub(crate) fn kept(
    sessions: &dyn SessionStore,
    c: &Conversation,
    id: &str,
) -> Option<Vec<SessionAttachment>> {
    let row = row_id(c.root(), id);
    sessions
        .get(&c.id.to_string())
        .ok()
        .flatten()?
        .messages
        .into_iter()
        .find(|m| m.id == row)
        .map(|m| m.attachments.unwrap_or_default())
}

/// Where the person's words among `given` came from, as the DM of `c` or
/// the thread of it they were said in keeps them.
pub(crate) fn came_from(
    sessions: &dyn SessionStore,
    c: &Conversation,
    given: &[Notice],
) -> Vec<MessageOrigin> {
    let of = |n: &Notice| -> Result<Option<MessageOrigin>> {
        let Some((via, id)) = Via::of_dedupe(&n.notice.dedupe) else {
            return Ok(None);
        };
        let kept_in = match via {
            Via::Thread(parent) => sessions
                .find(&dm_thread_channel(parent), &c.key.person)?
                .map(|thread| thread.id),
            Via::Desk | Via::Slack => Some(c.root().to_string()),
        };
        let Some(kept_in) = kept_in else {
            return Ok(None);
        };
        let row = sessions.read_archive_message(&kept_in, &row_id(c.root(), id))?;
        Ok(row.and_then(|row| row.origin))
    };
    given
        .iter()
        .filter(|n| n.notice.kind == NoticeKind::Person)
        .filter_map(|n| {
            of(n).unwrap_or_else(|e| {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "where the person's words came from couldn't be read");
                None
            })
        })
        .collect()
}

/// The thread of the DM the person's words whose notice is keyed `dedupe`
/// were said in, if any.
pub(crate) fn thread_of(dedupe: &str) -> Option<String> {
    Via::of_dedupe(dedupe)
        .and_then(|(via, _)| via.thread())
        .map(str::to_string)
}

/// The `person` notice of `words` in conversation `conversation`: after
/// `on`, the message of the DM their thread is on as [`quoted_on`] quotes
/// it when they wrote in one on another, their words fenced as theirs, then
/// the files they attached ([`attached`]) and what the hub says of those it
/// can't see.
fn notice(conversation: Uuid, words: &Words<'_>, on: Option<&str>) -> NewNotice {
    let filed = !words.files.is_empty() || words.unseen.is_some();
    let said = (!words.text.trim().is_empty() || !filed)
        .then(|| notices::quoted_own(words.text, &words.from()));
    NewNotice {
        conversation,
        kind: NoticeKind::Person,
        source: match words.spoken {
            true => SPOKEN.into(),
            false => words.via.source().into(),
        },
        about: None,
        dedupe: words.via.dedupe(&words.id),
        text: [
            on.map(str::to_string),
            said,
            attached(words.files),
            words.unseen.clone(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n"),
        at: Utc::now(),
        digest: None,
    }
}

/// What a boss is told of `files` the person attached, in order: their
/// names, types and, held by reference, ids, which `view_attachment` opens
/// them by. `None` for none.
fn attached(files: &[SessionAttachment]) -> Option<String> {
    (!files.is_empty()).then(|| {
        let named = files
            .iter()
            .map(|f| {
                let kind = media_type(&f.mime_type);
                match &f.artifact_id {
                    Some(id) => format!("{:?} ({kind}, id {id:?})", f.filename),
                    None => format!("{:?} ({kind})", f.filename),
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("They attached, for view_attachment to open with its id as `reference`, or its name where none is given: {named}.")
    })
}

/// `mime`'s media type as a boss is told it, its parameters left off: or
/// that it has none it can name.
fn media_type(mime: &str) -> &str {
    let token = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "!#$&^_.+-".contains(c))
    };
    let essence = mime.split(';').next().unwrap_or_default().trim();
    match essence.split_once('/') {
        Some((kind, sub)) if token(kind) && token(sub) => essence,
        _ => "unknown type",
    }
}

/// `entry`, the message of the DM a thread is on, as its replies' notices
/// quote it: fenced as the person's or the boss's own words when it is,
/// else (a notice of what a session or the hub said) as outside data.
fn quoted_on(entry: &TranscriptEntry) -> String {
    let text = super::work::clip(&entry.content, ON_SHOWN);
    let from = "the message of your DM that thread is on";
    let own = entry.role == MessageRole::User || entry.desk.as_ref().is_some_and(|d| d.told);
    match own {
        true => crate::desk_crew::own(&text, from),
        false => crate::desk_crew::reported(&text, from),
    }
}

/// The most characters of the message a thread is on its replies' notices
/// quote.
const ON_SHOWN: usize = 300;

#[cfg(test)]
mod tests;
