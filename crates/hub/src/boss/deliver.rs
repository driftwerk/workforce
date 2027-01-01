//! Every word a boss puts before the person asks their update settings
//! first ([`gate`]): it goes right away, is held for the next roundup, or
//! is kept for when they ask. What is held or kept is in the store, once
//! however often it is said, for the roundup to fold in. A word of its own
//! that isn't its answer to them is the person's business only when it
//! says what it is about in their terms ([`for_person`]), and an answer
//! that only holds them off goes once.

use std::collections::HashSet;
use std::future::Future;

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use eyre::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
use workforce_common::channels::desk::{DeliveryKind, DeskCard, DeskTarget};
use workforce_common::oversight::Cadence;
use workforce_desk::crew::Extras;
use workforce_desk::update_cadence::{gate, next_roundup, quiet_now, Gate, Saying};
use workforce_desk::update_write::EventKind;

use super::store::{
    BossStore, Conversation, Held, HeldKind, Holder, ItemKind, Keeping, Notice, WorkItem,
};
use super::work::{self, asks};
use crate::desk_surface::Stamp;
use crate::serve::AgentService;
use workforce_common::session::SessionStore;

/// How long after the person's words a word of the boss's about them is
/// still its answer to them: past it, it is a problem it reports.
const ANSWER_WITHIN: Duration = Duration::minutes(30);

/// A word of the boss's for the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Word {
    pub text: String,
    /// The thread of their DM it goes in, if any.
    pub thread: Option<String>,
    pub saying: Saying,
    /// The event it tells of: said again, it is the one held row.
    pub event: String,
}

/// What became of a word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivered {
    Now,
    /// Held for the roundup at this time, if one is to come.
    Held(Option<DateTime<Utc>>),
    Kept,
    /// A card that goes once the person pauses typing to its boss, by this
    /// time at the latest.
    AfterTyping(DateTime<Utc>),
}

impl Delivered {
    /// What the boss is told of a word that wasn't delivered now, the
    /// roundup's time in `tz`.
    pub(crate) fn unsent(self, tz: Tz) -> Option<String> {
        match self {
            Self::Now => None,
            Self::Held(at) => Some(format!(
                "Held for the {} roundup, as the person's settings say. It is kept: don't send it again.",
                at.map_or("next".into(), |at| at.with_timezone(&tz).format("%H:%M").to_string())
            )),
            Self::Kept => Some(
                "Kept for when they ask, as the person's settings say. It is counted in the next roundup."
                    .into(),
            ),
            Self::AfterTyping(at) => Some(format!(
                "It goes once the person pauses typing, by {} at the latest. It is kept: don't send it again.",
                at.with_timezone(&tz).format("%H:%M")
            )),
        }
    }

    /// Whether it reaches the person without waiting on their settings:
    /// now, or once they pause typing.
    pub(crate) fn reaches(self) -> bool {
        matches!(self, Self::Now | Self::AfterTyping(_))
    }

    /// What the boss is told of a card of its that wasn't put before the
    /// person now, the roundup's time in `tz`: no card is in its chat.
    pub(crate) fn card_unsent(self, tz: Tz) -> Option<String> {
        let when = match self {
            Self::Now => return None,
            Self::Held(at) => format!(
                "their settings hold what needs them for their {} roundup, which brings it",
                at.map_or("next".into(), |at| at
                    .with_timezone(&tz)
                    .format("%H:%M")
                    .to_string())
            ),
            Self::Kept => "their settings keep what needs them for when they ask".into(),
            Self::AfterTyping(at) => format!(
                "they are typing to you, so it goes in once they pause, by {} at the latest",
                at.with_timezone(&tz).format("%H:%M")
            ),
        };
        Some(format!(
            "No card is in your chat with the person: {when}. {NO_CARD} Carry on with what doesn't need them."
        ))
    }
}

/// What the boss is told whenever no card of its is in its chat with the
/// person.
const NO_CARD: &str =
    "Never point them to a card or its buttons: say in words what waits on them, and they answer in a reply.";

/// What the boss is told of a card of its that reached no one.
const CARD_MISSING: &str = "No card reached the person, so none is in your chat with them.";

/// The key of a tool's answer that says whether its card is in the boss's
/// chat with the person now.
pub(crate) const CARD_SHOWN: &str = "card_shown";

/// What the boss is told of its card that `delivered` says became of, the
/// person answering it as `answered` says when it is in their chat, and
/// whether it is, as [`CARD_SHOWN`] says it.
pub(crate) fn card_said(delivered: Option<Delivered>, answered: &str, tz: Tz) -> (String, bool) {
    match delivered {
        Some(Delivered::Now) => (
            format!("It is a card in your chat with the person now: they answer it {answered}."),
            true,
        ),
        Some(d) => (d.card_unsent(tz).unwrap_or_default(), false),
        None => (format!("{CARD_MISSING} {NO_CARD}"), false),
    }
}

/// The key of a tool's answer that says nothing new was put before the
/// person now.
const UNSENT: &str = "unsent";

/// A tool's answer that `said` nothing new was put before the person now.
pub(crate) fn unsent_answer(said: String) -> Value {
    serde_json::json!({ UNSENT: said })
}

/// How a hub's word about the person's words of `heard_at` is weighed at
/// `now`: their answer while they are likely still there, a problem after.
pub(crate) fn answering(heard_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Saying {
    match heard_at {
        Some(at) if now - at <= ANSWER_WITHIN => Saying::Answer,
        _ => Saying::Report(EventKind::Problem),
    }
}

/// How a boss's word to the person is weighed: its answer to them when
/// its turn was given their words where it tells them (`answers`), else a
/// report of `kind`, progress when unsaid.
pub(crate) fn telling(answers: bool, kind: Option<EventKind>) -> Saying {
    match answers {
        true => Saying::Answer,
        false => Saying::Report(kind.unwrap_or(EventKind::Progress)),
    }
}

/// Whose a helper is when it is one of Desk's own.
const HELPERS_OF: [&str; 3] = ["my", "our", "your"];
/// What a helper of Desk's is said to be or do, after "the helper" or "a
/// helper": the helper alone ends its sentence.
const HELPER_DOES: [&str; 11] = [
    "on", "beside", "is", "was", "says", "said", "tells", "told", "found", "finished", "started",
];
/// What follows a notice of Desk's own: where it came from or what it is
/// about.
const NOTICE_OF: [&str; 2] = ["from", "about"];
/// What a notice of Desk's own is from or about: its own conversations.
const OWN_SOURCES: [&str; 9] = [
    "watch", "main", "session", "sessions", "helper", "helpers", "crew", "channel", "boss",
];
/// What may come between a word and what it names.
const ARTICLES: [&str; 3] = ["the", "a", "an"];
/// What Watch is told or asked by, before its name.
const WATCH_TOLD: [&str; 7] = ["told", "tell", "asked", "ask", "by", "from", "to"];
/// What Watch does as Desk's lane, after its name.
const WATCH_DOES: [&str; 12] = [
    "saw", "sees", "says", "said", "found", "finds", "noticed", "told", "tells", "reported",
    "reports", "started",
];
/// What ends a sentence, so the word after it starts one.
const SENTENCE_END: [char; 5] = ['.', '!', '?', ':', '\n'];

/// What a word of the boss's that only holds the person off is answered
/// with once their words were acknowledged.
pub(crate) const ACKNOWLEDGED: &str =
    "Not sent: the person was told already that you are on it. Send \
     them the answer, or something new, or nothing until you have it.";

/// What a word that isn't the boss's answer is answered with when it names
/// nothing it is about.
const UNNAMED: &str = "Not sent: say what this is about. When it answers a message of the \
     person's, name that message in ask; else name its work item by its handle, or its session \
     by its id, in about. When it is about no item yet, make one first with crew.work.";

/// What a word that isn't the boss's answer is answered with when it says
/// how Desk works, naming `word`, what it said of it.
fn in_their_terms(word: &str) -> String {
    format!(
        "Not sent: \"{word}\" is how Desk works, which the person doesn't know. Say it in their \
         terms, what the work is and what changed."
    )
}

/// A word of the boss's to the person, as [`for_person`] weighs it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tell<'a> {
    pub text: &'a str,
    pub kind: Option<EventKind>,
    /// It answers the person's words its turn was given.
    pub answers: bool,
    /// Those words were acknowledged already ([`acknowledged`]).
    pub acknowledged: bool,
    /// The handles of its family's work items, which name Desk's own
    /// machinery to the person.
    pub handles: &'a HashSet<String>,
}

/// Where [`for_person`] lets a word go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Passed {
    /// On, as the person's settings weigh it.
    Now,
    /// To their next roundup, where their settings would post it now.
    Roundup,
    /// Nowhere, for this reason.
    Refused(String),
}

/// What a word to the person is about, as they know it: a piece of their
/// work, the session on it and the machine that runs it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Subject {
    pub work: Option<String>,
    pub session: Option<String>,
    pub machine: Option<String>,
    /// They asked to hear of it.
    pub followed: bool,
}

impl Subject {
    /// What it is called: "work (session on machine)", as much of it as is
    /// known.
    fn name(&self) -> Option<String> {
        let session = self.session.as_ref().map(|s| match &self.machine {
            Some(machine) => format!("{s} on {machine}"),
            None => s.clone(),
        });
        match (&self.work, session) {
            (Some(work), Some(session)) => Some(format!("{work} ({session})")),
            (Some(work), None) => Some(work.clone()),
            (None, session) => session,
        }
    }

    /// `text` said under its name.
    pub(crate) fn said(&self, text: &str) -> String {
        self.name()
            .map_or_else(|| text.to_string(), |name| format!("{name}: {text}"))
    }
}

/// `text`, a card about the session `subject` names, opening with what the
/// person reads it by cold: the session under its name, its `folder`, and
/// what it `asks` and why.
pub(crate) fn card_about(
    subject: &Subject,
    folder: Option<&str>,
    asks: Option<(&str, Option<&str>)>,
    text: &str,
) -> String {
    let Some(name) = subject.name() else {
        return text.to_string();
    };
    let folder = folder
        .map(|f| format!(", in folder {f}"))
        .unwrap_or_default();
    let asks = asks
        .map(|(what, why)| match why {
            Some(why) => format!(" It asks: {what} ({why})."),
            None => format!(" It asks: {what}."),
        })
        .unwrap_or_default();
    format!("{name}{folder}.{asks}\n\n{text}")
}

/// Where `t`, about `about`, goes to the person (DW-1302 §8.2). Their
/// answer goes, unless it only holds them off once they were acknowledged;
/// any other word goes only in their terms: a problem, what needs them or
/// what stopped though it names nothing it is about, as one may have
/// nothing to name; else only naming what it is about, finished work and
/// what they asked to hear of as their settings say, the rest at their
/// roundup.
pub(crate) fn for_person(t: &Tell<'_>, about: Option<&Subject>) -> Passed {
    if t.answers {
        return match t.acknowledged && crate::quick_reply::holds_off(t.text) {
            true => Passed::Refused(ACKNOWLEDGED.into()),
            false => Passed::Now,
        };
    }
    if let Some(word) = names_machinery(t.text, t.handles) {
        return Passed::Refused(in_their_terms(&word));
    }
    match (t.kind, about) {
        (Some(EventKind::Problem | EventKind::NeedsYou | EventKind::Stopped), _)
        | (Some(EventKind::Finished), Some(_)) => Passed::Now,
        (_, None) => Passed::Refused(UNNAMED.into()),
        (None | Some(EventKind::Progress | EventKind::Routine), Some(about)) if about.followed => {
            Passed::Now
        }
        (None | Some(EventKind::Progress | EventKind::Routine), Some(_)) => Passed::Roundup,
    }
}

/// A word of a text as [`names_machinery`] reads it: its letters and
/// digits, and whether a sentence starts with it.
#[derive(Debug, Clone, Copy)]
struct Read<'a> {
    word: &'a str,
    starts: bool,
}

/// The words of `text`, in order.
fn read(text: &str) -> Vec<Read<'_>> {
    let mut rest = text;
    let mut first = true;
    std::iter::from_fn(|| {
        let at = rest.find(char::is_alphanumeric)?;
        let starts = std::mem::take(&mut first) || rest[..at].contains(SENTENCE_END);
        let tail = &rest[at..];
        let end = tail
            .find(|c: char| !c.is_alphanumeric())
            .unwrap_or(tail.len());
        rest = &tail[end..];
        Some(Read {
            word: &tail[..end],
            starts,
        })
    })
    .collect()
}

/// The word of `text` that names Desk's own machinery as the person would
/// read it, if any: one of its helpers (my helper, a helper on it), Watch
/// as its lane ([`is_watch`]), one of its notices from or about its own
/// conversations (a notice from Watch, notices about the session) or one
/// of `handles`, its items'. The same words in their ordinary sense pass,
/// and so does any it can't tell.
fn names_machinery(text: &str, handles: &HashSet<String>) -> Option<String> {
    let words = read(text);
    (0..words.len()).find_map(|i| {
        let word = &words[i];
        let before = i.checked_sub(1).map(|b| &words[b]).filter(|_| !word.starts);
        let after = words.get(i + 1);
        let source = words[i + 1..]
            .iter()
            .skip(1)
            .find(|w| !among(Some(w), &ARTICLES));
        let named = handles.contains(&word.word.to_ascii_lowercase())
            || is_watch(word, before, after)
            || (among(Some(word), &["helper", "helpers"])
                && (among(before, &HELPERS_OF)
                    || (among(before, &ARTICLES) && among(after, &HELPER_DOES))))
            || (among(Some(word), &["notice", "notices"])
                && among(after, &NOTICE_OF)
                && among(source, &OWN_SOURCES));
        named.then(|| word.word.to_string())
    })
}

/// Whether `word` is one of `words`, whatever its case.
fn among(word: Option<&Read<'_>>, words: &[&str]) -> bool {
    word.is_some_and(|w| words.iter().any(|a| w.word.eq_ignore_ascii_case(a)))
}

/// Whether `word`, `before` and `after` it, is Watch, Desk's lane: told or
/// asked (told Watch), its own (Watch's), the Watch, or Watch saying or
/// seeing, past no other name (Apple Watch).
fn is_watch(word: &Read<'_>, before: Option<&Read<'_>>, after: Option<&Read<'_>>) -> bool {
    let named = before.is_some_and(|b| b.word.starts_with(char::is_uppercase))
        && !among(before, &WATCH_TOLD)
        && !among(before, &ARTICLES);
    word.word == "Watch"
        && !named
        && (among(before, &WATCH_TOLD)
            || among(before, &["the"])
            || among(after, &["s"])
            || among(after, &WATCH_DOES))
}

/// Whether each of the person's words `words`, keyed by their notice's
/// dedupe and said at, was acknowledged already: a quick reply came after
/// them where they were said, when `quick` says the last came in the DM of
/// `c`'s family or in the thread of it on a row, or a word of the boss's
/// was kept as its reply on their ask. None were when there are none, and
/// one that can't be read wasn't.
pub(crate) async fn acknowledged(
    store: &dyn BossStore,
    quick: impl Fn(Option<&str>) -> Option<DateTime<Utc>>,
    c: &Conversation,
    words: &[(String, DateTime<Utc>)],
) -> bool {
    for (dedupe, at) in words {
        let quickly = quick(super::person::thread_of(dedupe).as_deref())
            .is_some_and(|replied| replied >= *at);
        if !quickly && !replied_to(store, c, dedupe).await {
            return false;
        }
    }
    !words.is_empty()
}

/// Whether a word of the boss's was kept as its reply on the ask of the
/// person's words keyed `dedupe`: one only ever made after them, and taken
/// back where they are owed one again ([`asks::unreplied`]). One that can't
/// be read wasn't.
async fn replied_to(store: &dyn BossStore, c: &Conversation, dedupe: &str) -> bool {
    match store.item(asks::ask_id(c.id, dedupe)).await {
        Ok(ask) => ask.is_some_and(|ask| ask.replied_at.is_some()),
        Err(e) => {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether the person's words were acknowledged couldn't be read: they weren't");
            false
        }
    }
}

/// When a quick reply was last sent the person of `c`'s family in its DM,
/// or in the thread of it on the row `thread`, as `sessions` keep them.
pub(super) fn quick_replied(
    sessions: &dyn SessionStore,
    c: &Conversation,
    thread: Option<&str>,
) -> Option<DateTime<Utc>> {
    let id = match thread {
        None => Some(c.root().to_string()),
        Some(row) => sessions
            .find(
                &workforce_common::channels::desk::dm_thread_channel(row),
                &c.key.person,
            )
            .ok()
            .flatten()
            .map(|head| head.id),
    };
    id.and_then(|id| sessions.get(&id).ok().flatten())
        .as_ref()
        .and_then(crate::quick_reply::last_replied)
}

/// The person's words a word of the boss's answers, keyed and said at as
/// [`acknowledged`] weighs them: those of the asks it `named`, else the
/// last it was `given`. None when an ask named can't be read.
async fn answered_words(
    store: &dyn BossStore,
    given: Option<&Notice>,
    named: &[Uuid],
) -> Option<Vec<(String, DateTime<Utc>)>> {
    if named.is_empty() {
        return Some(
            given
                .map(|n| (n.notice.dedupe.clone(), n.notice.at))
                .into_iter()
                .collect(),
        );
    }
    let mut words = Vec::with_capacity(named.len());
    for id in named {
        words.push(words_of(&store.item(*id).await.ok().flatten()?)?);
    }
    Some(words)
}

/// The person's words `ask` is the ask of, keyed and said at as
/// [`acknowledged`] weighs them.
fn words_of(ask: &WorkItem) -> Option<(String, DateTime<Utc>)> {
    Some((asks::words_key(ask)?.to_string(), ask.created_at))
}

/// Whether `text`, a word of a helper of `main` to the person of `kind`
/// answering their `asks`, goes, as [`for_person`] weighs its answer: not
/// when it only holds them off once those were acknowledged, as `sessions`
/// and `store` keep them. Why not, when it doesn't.
pub(crate) async fn helper_passing(
    store: &dyn BossStore,
    sessions: &dyn SessionStore,
    main: &Conversation,
    (text, kind): (&str, Option<EventKind>),
    asks: &[WorkItem],
) -> std::result::Result<(), String> {
    let acknowledged = match crate::quick_reply::holds_off(text) {
        true => match asks.iter().map(words_of).collect::<Option<Vec<_>>>() {
            Some(words) => {
                let quick = |thread: Option<&str>| quick_replied(sessions, main, thread);
                acknowledged(store, quick, main, &words).await
            }
            None => false,
        },
        false => false,
    };
    let tell = Tell {
        text,
        kind,
        answers: true,
        acknowledged,
        handles: &HashSet::new(),
    };
    match for_person(&tell, None) {
        Passed::Refused(why) => Err(why),
        Passed::Now | Passed::Roundup => Ok(()),
    }
}

/// A word of the boss's to the person as [`passing`] lets it go: said
/// under its subject's name when it isn't their answer, and whether it
/// waits for their roundup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Passing {
    pub text: String,
    pub roundup: bool,
}

/// How `text`, a word of `kind` of `c`'s boss to the person, goes, as
/// [`for_person`] weighs it: their answer when it `answers` their words,
/// those of the asks it `named`, else the last of them `given`,
/// acknowledged as `sessions` and `store` keep them; else named by what
/// `about` names ([`subject`], sessions named by `label`). Why not, when
/// it doesn't.
pub(crate) async fn passing(
    store: &dyn BossStore,
    sessions: &dyn SessionStore,
    c: &Conversation,
    (text, kind): (&str, Option<EventKind>),
    (answers, given, named): (bool, Option<&Notice>, &[Uuid]),
    about: Option<&str>,
    label: impl Fn(Uuid) -> Option<String>,
) -> std::result::Result<Passing, String> {
    let items = match answers {
        true => Vec::new(),
        false => store
            .items(c.root(), false)
            .await
            .map_err(|_| UNREAD.to_string())?,
    };
    let subject = match about.filter(|_| !answers) {
        Some(about) => Some(subject(store, &items, about, label).await?),
        None => None,
    };
    let acknowledged = match answers && crate::quick_reply::holds_off(text) {
        true => match answered_words(store, given, named).await {
            Some(words) => {
                let quick = |thread: Option<&str>| quick_replied(sessions, c, thread);
                acknowledged(store, quick, c, &words).await
            }
            None => false,
        },
        false => false,
    };
    let handles: HashSet<String> = items.iter().map(|i| work::handle(i.id)).collect();
    let tell = Tell {
        text,
        kind,
        answers,
        acknowledged,
        handles: &handles,
    };
    match for_person(&tell, subject.as_ref()) {
        Passed::Refused(why) => Err(why),
        passed => Ok(Passing {
            text: subject.map_or_else(|| text.to_string(), |s| s.said(text)),
            roundup: passed == Passed::Roundup,
        }),
    }
}

/// The person's requests a tell by `c`'s boss gives words to, and those it
/// names, to close or answer: those it `named`, else, posting no answer
/// (`answering`), the one `about` names ([`asked_about`]); those it names,
/// the same when its turn never `heard` the person, else those it named.
pub(crate) async fn tell_names(
    store: &dyn BossStore,
    c: &Conversation,
    named: &[Uuid],
    answering: bool,
    about: Option<&str>,
    heard: bool,
) -> std::result::Result<(Vec<Uuid>, Vec<Uuid>), String> {
    let words_of = match (named.is_empty(), answering) {
        (true, false) => asked_about(store, c, about).await?.into_iter().collect(),
        _ => named.to_vec(),
    };
    let named = match heard {
        true => named.to_vec(),
        false => words_of.clone(),
    };
    Ok((words_of, named))
}

/// The open ask of the person's words that `about`, said by `c`'s boss,
/// names by its handle or id, when `c` holds it itself: a word about it is
/// its answer.
pub(crate) async fn asked_about(
    store: &dyn BossStore,
    c: &Conversation,
    about: Option<&str>,
) -> std::result::Result<Option<Uuid>, String> {
    let Some(about) = about else {
        return Ok(None);
    };
    let items = store
        .items(c.root(), true)
        .await
        .map_err(|_| UNREAD.to_string())?;
    Ok(work::resolved(&items, about.trim())
        .ok()
        .and_then(|id| items.iter().find(|i| i.id == id))
        .filter(|ask| asks::words_key(ask).is_some() && ask.held_by == c.holds())
        .map(|ask| ask.id))
}

/// The session a word of `c`'s boss about `about` is of: named by its id,
/// or holding the work item named.
pub(crate) async fn session_about(
    store: &dyn BossStore,
    c: &Conversation,
    about: &str,
) -> std::result::Result<Option<Uuid>, String> {
    let about = about.trim();
    if let Ok(id) = about.parse::<Uuid>() {
        return Ok(Some(id));
    }
    let items = store
        .items(c.root(), true)
        .await
        .map_err(|_| UNREAD.to_string())?;
    Ok(work::resolved(&items, about)
        .ok()
        .and_then(|id| items.iter().find(|i| i.id == id))
        .and_then(|i| match i.holder {
            Holder::Session(id) => Some(id),
            _ => None,
        }))
}

/// What `about` names, as a boss says it: one of `items`, its family's
/// work list, by its handle or id, or a session, by its id, `machine/id`
/// for one on a machine. A session is named by `label` where this Desk
/// runs it, else as its last turn named it, with its ticket's title.
pub(crate) async fn subject(
    store: &dyn BossStore,
    items: &[WorkItem],
    about: &str,
    label: impl Fn(Uuid) -> Option<String>,
) -> std::result::Result<Subject, String> {
    let about = about.trim();
    if let Some(item) = work::resolved(items, about)
        .ok()
        .and_then(|id| items.iter().find(|i| i.id == id))
    {
        let session = match item.holder {
            Holder::Session(id) => match label(id) {
                Some(named) => Some(named),
                None => last_facts(store, id).await?.map(|f| f.label),
            },
            _ => None,
        };
        return Ok(of_item(item, session));
    }
    let (machine, id) = match crate::desk_crew::relay::machine_session(about) {
        Some((machine, id)) => (Some(machine.to_string()), Some(id)),
        None => (None, about.parse::<Uuid>().ok()),
    };
    let unknown = || {
        format!(
            "Not sent: {about} is no item on your work list nor a session you know: name the item by its handle, or the session by its id."
        )
    };
    let id = id.ok_or_else(unknown)?;
    let facts = last_facts(store, id).await?;
    let session = label(id)
        .or_else(|| facts.as_ref().map(|f| f.label.clone()))
        .ok_or_else(unknown)?;
    Ok(Subject {
        work: facts.and_then(|f| f.ticket).map(|(_, title)| title),
        session: Some(session),
        machine,
        followed: false,
    })
}

/// What is said when what a word is about can't be read.
const UNREAD: &str = "Not sent: what it is about couldn't be read just now; try again.";

/// What the last turn of the session `id` said of it, if one ended.
async fn last_facts(
    store: &dyn BossStore,
    id: Uuid,
) -> std::result::Result<Option<super::store::Facts>, String> {
    Ok(store
        .latest_digests(&[id])
        .await
        .map_err(|_| UNREAD.to_string())?
        .into_iter()
        .next()
        .map(|d| d.turn.facts))
}

/// `item`, held by the session named `session`, as a word to the person
/// is about it.
fn of_item(item: &WorkItem, session: Option<String>) -> Subject {
    Subject {
        work: Some(item.title.clone()),
        session,
        machine: None,
        followed: item.kind == ItemKind::Promise,
    }
}

/// What a word is kept as when it is held: none for an answer, which never
/// is.
fn kind_of(saying: Saying) -> Option<HeldKind> {
    Some(match saying {
        Saying::Answer => return None,
        Saying::NeedsYou | Saying::Report(EventKind::NeedsYou) => HeldKind::NeedsYou,
        Saying::Stopped | Saying::Report(EventKind::Stopped) => HeldKind::Stopped,
        Saying::Report(EventKind::Problem) => HeldKind::Problem,
        Saying::Report(EventKind::Finished) => HeldKind::Finished,
        Saying::Report(EventKind::Progress) => HeldKind::Progress,
        Saying::Report(EventKind::Routine) => HeldKind::Routine,
        Saying::Decision { .. } => HeldKind::Decision,
    })
}

/// The id of `c`'s held row of `text` telling of `event`.
fn held_id(c: Uuid, event: &str, text: &str) -> Uuid {
    Uuid::new_v5(&c, format!("{event}\n{text}").as_bytes())
}

/// What a word or card is kept as when the person's settings hold it.
#[derive(Debug, Clone, PartialEq)]
struct Holding {
    id: Uuid,
    about: Option<String>,
    text: String,
    card: Option<Value>,
}

/// Words `text` stand for in what a card is about.
fn said(text: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, text.as_bytes())
}

/// A card that needs the person, as it is put before them: at once, or
/// once its roundup comes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "as", rename_all = "snake_case")]
pub(crate) enum Carded {
    /// A message of `kind` in the DM with the buttons of `extras`, about
    /// `item` while it has one.
    Posted {
        kind: DeliveryKind,
        item: Option<Uuid>,
        text: String,
        extras: Box<Extras>,
    },
    /// A card of the boss's own, by its id.
    Card { card: DeskCard },
}

impl Carded {
    /// What it puts to the person: its item, the plan, directives,
    /// question or card it carries, else its words.
    pub(crate) fn about(&self) -> String {
        match self {
            Self::Posted { item: Some(id), .. } => format!("item:{id}"),
            Self::Posted { text, extras, .. } => extras
                .plan
                .as_ref()
                .map(|p| format!("plan:{}:{}:{}", p.id, p.revision, said(text)))
                .or_else(|| {
                    extras
                        .directives
                        .as_ref()
                        .map(|d| format!("directives:{}", d.boss_scope))
                })
                .or_else(|| {
                    extras
                        .questions
                        .first()
                        .map(|q| format!("question:{}", q.message_id))
                })
                .or_else(|| extras.suggestions.first().map(|s| format!("card:{}", s.id)))
                .unwrap_or_else(|| format!("said:{}", said(text))),
            Self::Card { card } => format!("card:{}", card.id),
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Posted { text, .. } => text,
            Self::Card { card } => &card.text,
        }
    }

    /// The card `held` keeps, if it keeps one.
    pub(crate) fn of(held: &Held) -> Option<Self> {
        let card = held.card.clone()?;
        serde_json::from_value(card)
            .inspect_err(|e| {
                tracing::warn!(held = %held.id, error = %e, "a held card couldn't be read: it waits in Needs you only");
            })
            .ok()
    }

    /// What is kept of it while the person's settings hold it: one row
    /// while one of it waits, however often it is put ([`BossStore::hold`]).
    fn holding(&self) -> Result<Holding> {
        let about = self.about();
        Ok(Holding {
            id: Uuid::new_v4(),
            text: self.text().to_string(),
            card: Some(serde_json::to_value(self)?),
            about: Some(about),
        })
    }
}

/// How `saying` goes to the person by `cadence` at `now` in `tz`: stamped
/// to post now, or else what it is held as and how.
fn weighed(
    saying: Saying,
    cadence: &Cadence,
    now: DateTime<Utc>,
    tz: &Tz,
) -> std::result::Result<Stamp, (HeldKind, Keeping)> {
    let Some(kind) = kind_of(saying) else {
        return Ok(Stamp::ANSWER);
    };
    match gate(saying, cadence, quiet_now(cadence, now, tz)) {
        Gate::Now { notify } => Ok(Stamp {
            notify,
            said: Some(kind.as_str()),
        }),
        Gate::Hold => Err((kind, Keeping::Hold)),
        Gate::Keep => Err((kind, Keeping::Keep)),
    }
}

/// How what needs the person, which is always put before them, is weighed
/// by `cadence` at `now` in `tz`: it notifies only as their needs-you
/// setting would let it now, never in their quiet hours unless they asked.
pub(crate) fn needs_you(cadence: &Cadence, now: DateTime<Utc>, tz: &Tz) -> Stamp {
    weighed(Saying::NeedsYou, cadence, now, tz).unwrap_or(Stamp {
        notify: false,
        said: Some(HeldKind::NeedsYou.as_str()),
    })
}

/// What of `saying` Watch, Desk's own lane, never puts before the person
/// at once (DW-1302 §3.2, §8.2): its progress and routine wait for the
/// roundup where their settings would post them now, so its work never
/// crowds their chat; its answer to them, a problem, finished work, what
/// needs them and its having stopped go as their settings say. Its
/// decisions are its own work, an important one too: what of one needs
/// the person is a card, which goes at once.
fn braked(c: &Conversation, saying: Saying) -> Option<HeldKind> {
    c.child.as_ref().filter(|k| k.watch)?;
    match saying {
        Saying::Answer
        | Saying::NeedsYou
        | Saying::Stopped
        | Saying::Report(
            EventKind::Problem | EventKind::Finished | EventKind::NeedsYou | EventKind::Stopped,
        ) => None,
        Saying::Report(EventKind::Progress | EventKind::Routine) | Saying::Decision { .. } => {
            kind_of(saying)
        }
    }
}

/// How a word braked at `now` is kept: for the next roundup of `cadence`,
/// or for when the person asks when none is to come.
fn keeping_till(cadence: &Cadence, now: DateTime<Utc>, tz: &Tz) -> Keeping {
    match next_roundup(cadence, now, tz) {
        Some(_) => Keeping::Hold,
        None => Keeping::Keep,
    }
}

/// What a word or card kept as `keeping` at `now` became.
fn unsent(keeping: Keeping, cadence: &Cadence, now: DateTime<Utc>, tz: &Tz) -> Delivered {
    match keeping {
        Keeping::Hold => Delivered::Held(next_roundup(cadence, now, tz)),
        Keeping::Keep => Delivered::Kept,
    }
}

/// Keeps `holding` of `c`'s in `store`, as a `kind` held as `keeping`:
/// for its main's roundup, which covers the family.
async fn keep(
    store: &dyn BossStore,
    c: &Conversation,
    (kind, keeping): (HeldKind, Keeping),
    holding: Holding,
    at: DateTime<Utc>,
) -> Result<()> {
    let Holding {
        id,
        about,
        text,
        card,
    } = holding;
    store
        .hold(&Held {
            id,
            conversation: c.root(),
            kind,
            keeping,
            about,
            text,
            card,
            at,
            roundup: None,
            settled_at: None,
        })
        .await?;
    Ok(())
}

/// Keeps `card`, one held for the person before their settings were
/// weighed here, as `id` for `c`'s next roundup, made at `at`: once
/// however often it is kept.
pub(crate) async fn keep_card(
    store: &dyn BossStore,
    c: &Conversation,
    card: &Carded,
    id: Uuid,
    at: DateTime<Utc>,
) -> Result<()> {
    let holding = Holding {
        id,
        ..card.holding()?
    };
    keep(store, c, (HeldKind::NeedsYou, Keeping::Hold), holding, at).await
}

/// Posts `word`, the hub's own, in `c`'s person's DM or its thread the
/// word names, as a notice weighed as `stamp` says.
pub(crate) async fn notice(
    service: &AgentService,
    c: &Conversation,
    word: &Word,
    stamp: Stamp,
) -> Result<()> {
    let to = super::person::told_in(c, word.thread.clone());
    notice_as(service, c, &to, word, stamp, Uuid::new_v4()).await
}

/// [`notice`], in `to`, as the row `row`.
pub(crate) async fn notice_as(
    service: &AgentService,
    c: &Conversation,
    to: &DeskTarget,
    word: &Word,
    stamp: Stamp,
    row: Uuid,
) -> Result<()> {
    crate::desk_surface::deliver_as(
        service,
        &c.key.person,
        to,
        crate::desk_surface::Delivery::text(DeliveryKind::Notice, &word.text).stamped(stamp),
        row.to_string(),
    )
    .await
    .map(drop)
}

/// Delivers `word` to `c`'s person as `cadence` lets it, its times in
/// `tz`: posted by `post` with how it was weighed, or kept in `store`.
/// Watch's goes now only when it is braked by none ([`braked`]).
pub(crate) async fn deliver<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    cadence: &Cadence,
    tz: Tz,
    word: &Word,
    post: F,
) -> Result<Delivered>
where
    F: FnOnce(Stamp) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let id = held_id(c.id, &word.event, &word.text);
    deliver_as(store, c, cadence, tz, word, id, post).await
}

/// The row a word said once is, posted or held: the same whichever of
/// `c`'s family says it, as a helper's ask given up on is main's to tell of
/// once the helper ends.
pub(crate) fn once_row(c: &Conversation, word: &Word) -> Uuid {
    Uuid::new_v5(&c.root(), format!("once:{}", word.event).as_bytes())
}

/// [`deliver`], once for the word's event however often it is tried: as one
/// row ([`once_row`]), in the DM (`posted` says whether it is there) or
/// held, whichever the person's settings said when it first went. Nothing is
/// said while either can't be read.
pub(crate) async fn deliver_once<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    cadence: &Cadence,
    tz: Tz,
    word: &Word,
    posted: impl FnOnce(Uuid) -> Result<bool>,
    post: F,
) -> Result<()>
where
    F: FnOnce(Stamp, Uuid) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let row = once_row(c, word);
    if posted(row)? || store.was_held(row).await? {
        return Ok(());
    }
    deliver_as(store, c, cadence, tz, word, row, |stamp| post(stamp, row))
        .await
        .map(drop)
}

/// [`deliver`], held as `id` when it is.
async fn deliver_as<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    cadence: &Cadence,
    tz: Tz,
    word: &Word,
    id: Uuid,
    post: F,
) -> Result<Delivered>
where
    F: FnOnce(Stamp) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let now = Utc::now();
    let gated = match (
        weighed(word.saying, cadence, now, &tz),
        braked(c, word.saying),
    ) {
        (Ok(_), Some(kind)) => Err((kind, keeping_till(cadence, now, &tz))),
        (gated, _) => gated,
    };
    match gated {
        Ok(stamp) => {
            post(stamp).await?;
            Ok(Delivered::Now)
        }
        Err(held) => kept_word(store, c, (cadence, tz), (word, id), held, now).await,
    }
}

/// Keeps `word`, one [`for_person`] sends to the roundup, for `c`'s
/// person's next roundup by `cadence`, its times in `tz`, where their
/// settings would post it now; else as those settings keep it.
pub(crate) async fn deliver_at_roundup(
    store: &dyn BossStore,
    c: &Conversation,
    cadence: &Cadence,
    tz: Tz,
    word: &Word,
) -> Result<Delivered> {
    let now = Utc::now();
    let held = match weighed(word.saying, cadence, now, &tz) {
        Ok(_) => (
            kind_of(word.saying).unwrap_or(HeldKind::Progress),
            keeping_till(cadence, now, &tz),
        ),
        Err(held) => held,
    };
    let id = held_id(c.id, &word.event, &word.text);
    kept_word(store, c, (cadence, tz), (word, id), held, now).await
}

/// Keeps `word` of `c`'s at `now` as `held`, as the row `id`, once however
/// often it is said, and what became of it by `cadence` in its time zone.
async fn kept_word(
    store: &dyn BossStore,
    c: &Conversation,
    (cadence, tz): (&Cadence, Tz),
    (word, id): (&Word, Uuid),
    held: (HeldKind, Keeping),
    now: DateTime<Utc>,
) -> Result<Delivered> {
    let holding = Holding {
        id,
        about: None,
        text: word.text.clone(),
        card: None,
    };
    keep(store, c, held, holding, now).await?;
    Ok(unsent(held.1, cadence, now, &tz))
}

/// Puts `card`, what needs `c`'s person, before them as `cadence` lets it,
/// its times in `tz`: posted by `post`, settling what was held of it, or
/// kept in `store` for the roundup, once while one of it waits there. One
/// the boss makes answering the person's words goes now, as its answer.
pub(crate) async fn deliver_card<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    cadence: &Cadence,
    tz: Tz,
    card: &Carded,
    post: F,
) -> Result<Delivered>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let saying = card_saying(store, c, Utc::now()).await;
    weigh_card(store, c, (cadence, tz), card, saying, post).await
}

/// How a card of `c`'s made at `now` is weighed: as the boss's answer when
/// the turn it answers for was given the person's words while they are
/// likely still there, as its own words to them are, else as what needs
/// them.
async fn card_saying(store: &dyn BossStore, c: &Conversation, now: DateTime<Utc>) -> Saying {
    let heard = match super::dm::last_given(store, c.id, None).await {
        Ok(n) => n
            .filter(|n| super::work::asks::given_this_turn(c, n))
            .map(|n| n.notice.at),
        Err(e) => {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether a boss's card answers the person couldn't be read: it is weighed as what needs them");
            None
        }
    };
    match answering(heard, now) {
        Saying::Answer => Saying::Answer,
        _ => Saying::NeedsYou,
    }
}

/// [`deliver_card`], `card` weighed as `saying` by `cadence` in its time
/// zone.
async fn weigh_card<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    (cadence, tz): (&Cadence, Tz),
    card: &Carded,
    saying: Saying,
    post: F,
) -> Result<Delivered>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let now = Utc::now();
    match weighed(saying, cadence, now, &tz) {
        Ok(_) => {
            post().await?;
            let about = card.about();
            if let Err(e) = store.settle_held(c.id, &about).await {
                tracing::warn!(conversation = %c.id, about, error = %format!("{e:#}"), "what was held of a card now posted wasn't settled: its roundup says it too");
            }
            Ok(Delivered::Now)
        }
        Err(held) => {
            keep(store, c, held, card.holding()?, now).await?;
            Ok(unsent(held.1, cadence, now, &tz))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boss::store::MemoryBossStore;
    use crate::boss::BossKey;
    use workforce_common::oversight::{RoundupEvery, Route, WorkingNotes};
    use workforce_common::session::Session;

    fn word(saying: Saying, text: &str) -> Word {
        Word {
            text: text.into(),
            thread: None,
            saying,
            event: "turn-1".into(),
        }
    }

    async fn conversation(store: &MemoryBossStore) -> Conversation {
        store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "the-person"))
            .await
            .unwrap()
    }

    /// What needs the person notifies as their needs-you setting says,
    /// and in their quiet hours only when they asked to hear it then; it is
    /// stamped as needing them either way.
    #[test]
    fn what_needs_the_person_notifies_as_their_cadence_weighs_it() {
        let night = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 12, 22, 2, 0, 0).unwrap();
        let day = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 12, 22, 12, 0, 0).unwrap();
        let quiet = Cadence {
            quiet_hours: Some(((22, 0), (7, 0))),
            quiet_needs_you: false,
            ..Cadence::default()
        };
        let said = |c: &Cadence, at| needs_you(c, at, &chrono_tz::UTC);
        let stamp = |notify| Stamp {
            notify,
            said: Some("needs_you"),
        };
        assert_eq!(said(&quiet, day), stamp(true));
        assert_eq!(said(&quiet, night), stamp(false));
        let woken = Cadence {
            quiet_needs_you: true,
            ..quiet
        };
        assert_eq!(said(&woken, night), stamp(true));
        let roundup = Cadence {
            needs_you: Route::Roundup,
            ..quiet_hours_off(Cadence::default())
        };
        assert_eq!(said(&roundup, day), stamp(false));
    }

    fn quiet_hours_off(c: Cadence) -> Cadence {
        Cadence {
            quiet_hours: None,
            ..c
        }
    }

    /// Delivers `word` by `cadence`, and what `post` was given.
    async fn delivered(
        store: &MemoryBossStore,
        c: &Conversation,
        cadence: &Cadence,
        word: &Word,
    ) -> (Delivered, Option<Stamp>) {
        let posted = parking_lot::Mutex::new(None);
        let d = deliver(store, c, cadence, chrono_tz::UTC, word, |stamp| {
            *posted.lock() = Some(stamp);
            async { Ok(()) }
        })
        .await
        .unwrap();
        (d, posted.into_inner())
    }

    /// Said once however its settings weigh it when it is tried again:
    /// posted then held, or held then posted, by a helper then main; and
    /// another event is said.
    #[tokio::test]
    async fn a_word_said_once_is_one_row_posted_or_held() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let helper = store
            .ensure_helper(Uuid::new_v4(), &c, Uuid::new_v4(), "row-1")
            .await
            .unwrap();
        let quiet = Cadence::preset("very_quiet").unwrap();
        let rows = parking_lot::Mutex::new(Vec::new());
        let say = |by: &Conversation, event: &str, saying| {
            let word = Word {
                event: event.into(),
                ..word(saying, "I've stopped on it.")
            };
            let (store, by, quiet, rows) = (&store, by.clone(), &quiet, &rows);
            async move {
                let posted = |row| Ok(rows.lock().contains(&row));
                deliver_once(
                    store,
                    &by,
                    quiet,
                    chrono_tz::UTC,
                    &word,
                    posted,
                    |_, row| {
                        rows.lock().push(row);
                        async { Ok(()) }
                    },
                )
                .await
                .unwrap();
            }
        };
        let routine = Saying::Report(EventKind::Routine);
        let so_far = async || {
            let held = store.held(c.id).await.unwrap().len();
            (rows.lock().len(), held)
        };
        say(&helper, "stuck:1", Saying::Answer).await;
        say(&c, "stuck:1", routine).await;
        assert_eq!(so_far().await, (1, 0), "posted, never held too");
        say(&helper, "stuck:2", routine).await;
        say(&helper, "stuck:2", routine).await;
        say(&c, "stuck:2", Saying::Answer).await;
        assert_eq!(so_far().await, (1, 1), "held, never posted too");
        say(&c, "stuck:3", routine).await;
        assert_eq!(so_far().await, (1, 2), "the same words of another event");

        let unread = |_: Uuid| Err(eyre::eyre!("the DM can't be read"));
        let word = Word {
            event: "stuck:1".into(),
            ..word(routine, "I've stopped on it.")
        };
        let post = |_: Stamp, row: Uuid| {
            rows.lock().push(row);
            async { Ok(()) }
        };
        let said = deliver_once(&store, &c, &quiet, chrono_tz::UTC, &word, unread, post).await;
        assert!(said.is_err());
        assert_eq!(so_far().await, (1, 2), "nothing while it can't be read");
    }

    /// DW-1302 H1, §8.2: Watch's progress and decisions wait for the
    /// roundup even when the person hears everything as it happens; its
    /// problems, finished work, what needs the person, its having stopped
    /// and its answer to them go as main's do, as their settings say, and
    /// what those keep Watch's keeps as they do.
    #[tokio::test]
    async fn watch_holds_only_its_progress_and_decisions_for_the_roundup() {
        let store = MemoryBossStore::default();
        let main = conversation(&store).await;
        let watch = store
            .ensure_watch(Uuid::new_v4(), &main, "watch-row")
            .await
            .unwrap();
        let all = Cadence {
            roundup: RoundupEvery::Minutes(60),
            ..quiet_hours_off(Cadence::preset("as_it_happens").unwrap())
        };
        let finished = word(Saying::Report(EventKind::Finished), "PR #620 merged.");
        assert_eq!(
            delivered(&store, &main, &all, &finished).await.0,
            Delivered::Now
        );
        for saying in [
            Saying::Report(EventKind::Progress),
            Saying::Decision { important: true },
        ] {
            let (d, stamp) =
                delivered(&store, &watch, &all, &word(saying, "PR #620 merged.")).await;
            assert!(matches!(d, Delivered::Held(Some(_))), "{saying:?}: {d:?}");
            assert_eq!(stamp, None, "{saying:?}");
        }
        for saying in [
            Saying::Answer,
            Saying::NeedsYou,
            Saying::Stopped,
            Saying::Report(EventKind::Problem),
            Saying::Report(EventKind::Finished),
            Saying::Report(EventKind::NeedsYou),
            Saying::Report(EventKind::Stopped),
        ] {
            let (d, _) = delivered(&store, &watch, &all, &word(saying, "CI is red.")).await;
            assert_eq!(d, Delivered::Now, "{saying:?}");
        }
        let routine = word(
            Saying::Report(EventKind::Routine),
            "Nudged the docs session.",
        );
        assert_eq!(
            delivered(&store, &watch, &all, &routine).await.0,
            Delivered::Kept
        );
        let never = Cadence {
            roundup: RoundupEvery::Never,
            ..all
        };
        let progress = word(Saying::Report(EventKind::Progress), "CI is running.");
        assert_eq!(
            delivered(&store, &watch, &never, &progress).await.0,
            Delivered::Kept,
            "kept for when they ask with no roundup to come"
        );
    }

    #[tokio::test]
    async fn an_answer_always_goes_and_notifies() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let quiet = Cadence::preset("very_quiet").unwrap();
        let (d, stamp) = delivered(&store, &c, &quiet, &word(Saying::Answer, "Yes, merged.")).await;
        assert_eq!(d, Delivered::Now);
        assert_eq!(stamp, Some(Stamp::ANSWER));
        assert!(store.held(c.id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_report_goes_held_or_kept_by_its_row_and_once() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let balanced = Cadence {
            also_to: workforce_common::oversight::AlsoTo {
                desk: false,
                ..Cadence::default().also_to
            },
            ..quiet_hours_off(Cadence::default())
        };
        let problem = word(Saying::Report(EventKind::Problem), "CI is red on lint.");
        let (d, stamp) = delivered(&store, &c, &balanced, &problem).await;
        assert_eq!(d, Delivered::Now);
        assert_eq!(
            stamp,
            Some(Stamp {
                notify: false,
                said: Some("problem")
            })
        );

        let finished = word(Saying::Report(EventKind::Finished), "PR #620 merged.");
        let (d, stamp) = delivered(&store, &c, &balanced, &finished).await;
        assert!(matches!(d, Delivered::Held(Some(_))), "{d:?}");
        assert_eq!(stamp, None, "nothing posted");
        delivered(&store, &c, &balanced, &finished).await;
        let held = store.held(c.id).await.unwrap();
        assert_eq!(held.len(), 1, "said twice, held once");
        assert_eq!(
            (held[0].kind, held[0].keeping, held[0].text.as_str()),
            (HeldKind::Finished, Keeping::Hold, "PR #620 merged.")
        );
        let again = Word {
            event: "turn-2".into(),
            ..finished
        };
        delivered(&store, &c, &balanced, &again).await;
        assert_eq!(
            store.held(c.id).await.unwrap().len(),
            2,
            "another event's word is its own"
        );

        let routine = word(Saying::Report(EventKind::Routine), "Nudged session 3.");
        let (d, stamp) = delivered(&store, &c, &balanced, &routine).await;
        assert_eq!((d, stamp), (Delivered::Kept, None));
        assert_eq!(store.held(c.id).await.unwrap()[2].keeping, Keeping::Keep);
    }

    #[tokio::test]
    async fn the_boss_stopping_follows_its_own_row() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let held = Cadence {
            stopped: Route::Roundup,
            working_notes: WorkingNotes::Off,
            ..quiet_hours_off(Cadence::default())
        };
        let (d, _) = delivered(&store, &c, &held, &word(Saying::Stopped, "Back.")).await;
        assert!(matches!(d, Delivered::Held(_)));
        assert_eq!(store.held(c.id).await.unwrap()[0].kind, HeldKind::Stopped);
        let now = quiet_hours_off(Cadence::default());
        let (d, stamp) = delivered(&store, &c, &now, &word(Saying::Stopped, "Failing.")).await;
        assert_eq!(d, Delivered::Now);
        assert_eq!(stamp.and_then(|s| s.said), Some("stopped"));
    }

    #[test]
    fn a_hub_word_answers_the_person_only_while_they_are_likely_there() {
        let now = Utc::now();
        assert_eq!(
            answering(Some(now - Duration::minutes(5)), now),
            Saying::Answer
        );
        assert_eq!(
            answering(Some(now - Duration::minutes(31)), now),
            Saying::Report(EventKind::Problem)
        );
        assert_eq!(answering(None, now), Saying::Report(EventKind::Problem));
    }

    #[test]
    fn what_the_boss_is_told_of_a_word_not_sent() {
        let at = DateTime::parse_from_rfc3339("2026-12-16T14:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(Delivered::Now.unsent(chrono_tz::UTC), None);
        assert_eq!(
            Delivered::Held(Some(at)).unsent(chrono_tz::Europe::London).as_deref(),
            Some("Held for the 14:00 roundup, as the person's settings say. It is kept: don't send it again.")
        );
        assert!(Delivered::Held(None)
            .unsent(chrono_tz::UTC)
            .is_some_and(|s| s.starts_with("Held for the next roundup")));
        assert!(Delivered::Kept
            .unsent(chrono_tz::UTC)
            .is_some_and(|s| s.contains("counted in the next roundup")));
    }

    /// Puts `card` by `cadence`, and whether it was posted.
    async fn carded(
        store: &MemoryBossStore,
        c: &Conversation,
        cadence: &Cadence,
        card: &Carded,
    ) -> (Delivered, bool) {
        let posted = parking_lot::Mutex::new(false);
        let d = deliver_card(store, c, cadence, chrono_tz::UTC, card, || {
            *posted.lock() = true;
            async { Ok(()) }
        })
        .await
        .unwrap();
        (d, posted.into_inner())
    }

    fn question(item: Uuid, text: &str) -> Carded {
        Carded::Posted {
            kind: DeliveryKind::Question,
            item: Some(item),
            text: text.into(),
            extras: Box::default(),
        }
    }

    #[tokio::test]
    async fn a_card_is_held_once_while_it_waits_and_settled_once_it_goes() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let item = Uuid::new_v4();
        let held = quiet_hours_off(Cadence {
            needs_you: Route::Roundup,
            ..Cadence::default()
        });
        let (d, posted) = carded(&store, &c, &held, &question(item, "Ship it?")).await;
        assert!(matches!(d, Delivered::Held(Some(_))) && !posted);
        let (_, posted) = carded(&store, &c, &held, &question(item, "Still: ship it?")).await;
        assert!(!posted);
        let rows = store.held(c.id).await.unwrap();
        assert_eq!(rows.len(), 1, "one row while one of it waits");
        assert_eq!(Carded::of(&rows[0]), Some(question(item, "Ship it?")));

        let off = quiet_hours_off(Cadence {
            needs_you: Route::Ask,
            ..Cadence::default()
        });
        let other = Carded::Card {
            card: DeskCard {
                id: "s-1".into(),
                text: "Allow it?".into(),
            },
        };
        assert_eq!(
            carded(&store, &c, &off, &other).await,
            (Delivered::Kept, false)
        );
        assert_eq!(other.about(), "card:s-1");

        let now = quiet_hours_off(Cadence::default());
        assert_eq!(
            carded(&store, &c, &now, &question(item, "Ship it?")).await,
            (Delivered::Now, true)
        );
        let left: Vec<String> = store
            .held(c.id)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|h| h.about)
            .collect();
        assert_eq!(left, ["card:s-1"], "what was held of it is settled");

        let (d, posted) = carded(&store, &c, &held, &question(item, "Ship it?")).await;
        assert!(matches!(d, Delivered::Held(Some(_))) && !posted);
        assert_eq!(
            store.held(c.id).await.unwrap().len(),
            2,
            "put again once settled, it is held anew"
        );
    }

    #[test]
    fn an_answer_says_unsent_only_when_nothing_was_put_before_the_person() {
        assert_eq!(
            unsent_answer("Held for the next roundup.".into()),
            serde_json::json!({ "unsent": "Held for the next roundup." })
        );
    }

    #[test]
    fn what_the_boss_is_told_of_a_card_not_put_before_the_person() {
        assert_eq!(Delivered::Now.card_unsent(chrono_tz::UTC), None);
        let typing = Delivered::AfterTyping(Utc::now());
        for d in [Delivered::Kept, Delivered::Held(None), typing] {
            let said = d.card_unsent(chrono_tz::UTC).unwrap();
            assert!(said.starts_with("No card is in your chat"), "{said}");
            assert!(said.contains(NO_CARD) && !said.contains("Floor"), "{said}");
        }
        assert!(Delivered::Held(None)
            .card_unsent(chrono_tz::UTC)
            .is_some_and(|s| s.contains("next roundup")));
        assert!(typing
            .card_unsent(chrono_tz::UTC)
            .is_some_and(|s| s.contains("once they pause")));
        assert!(typing.reaches() && Delivered::Now.reaches() && !Delivered::Kept.reaches());
    }

    #[test]
    fn the_boss_is_told_a_card_is_in_its_chat_only_when_it_was_posted() {
        let (said, shown) = card_said(Some(Delivered::Now), "with its Done button", chrono_tz::UTC);
        assert!(shown && said.contains("with its Done button"), "{said}");
        for d in [
            None,
            Some(Delivered::Kept),
            Some(Delivered::Held(None)),
            Some(Delivered::AfterTyping(Utc::now())),
        ] {
            let (said, shown) = card_said(d, "with its Done button", chrono_tz::UTC);
            assert!(!shown, "{d:?}");
            assert!(
                said.contains(NO_CARD) && !said.contains("Done button"),
                "{said}"
            );
        }
    }

    /// The handles of the work list the words in the tests are weighed
    /// with.
    static HANDLES: std::sync::LazyLock<HashSet<String>> =
        std::sync::LazyLock::new(|| HashSet::from(["0a1b2c3d".to_string()]));

    fn tell(text: &str, kind: Option<EventKind>, answers: bool, acknowledged: bool) -> Tell<'_> {
        Tell {
            text,
            kind,
            answers,
            acknowledged,
            handles: &HANDLES,
        }
    }

    /// DW-1302 §8.3: each shape of a word to the person goes now, at the
    /// roundup or nowhere. Their answer goes, but one that only holds them
    /// off once a quick reply or a word before it acknowledged them; any
    /// other word only in their terms, naming what it is about but for a
    /// problem, what needs them or what stopped.
    #[test]
    fn each_word_to_the_person_goes_now_at_the_roundup_or_nowhere() {
        let about = Subject {
            work: Some("The retry budget".into()),
            ..Subject::default()
        };
        let followed = Subject {
            followed: true,
            ..about.clone()
        };
        let holding = "On it: checking what went into release 12 now.";
        let answer = "Release 12 carries the new sign-in and two fixes.";
        let problem = Some(EventKind::Problem);
        let finished = Some(EventKind::Finished);
        let progress = Some(EventKind::Progress);
        let routine = Some(EventKind::Routine);
        let needs_you = Some(EventKind::NeedsYou);
        let table = [
            (tell(answer, None, true, false), None, Passed::Now),
            (tell(answer, None, true, true), None, Passed::Now),
            (tell(holding, None, true, false), None, Passed::Now),
            (
                tell(holding, None, true, true),
                None,
                Passed::Refused(ACKNOWLEDGED.into()),
            ),
            (
                tell("I'll send you the list here.", None, true, true),
                None,
                Passed::Refused(ACKNOWLEDGED.into()),
            ),
            (
                tell("Your helper is on it.", None, true, false),
                None,
                Passed::Now,
            ),
            (
                tell(
                    "Your login to GitHub expired: sign in again.",
                    problem,
                    false,
                    false,
                ),
                None,
                Passed::Now,
            ),
            (
                tell("The deploy needs your approval.", needs_you, false, false),
                None,
                Passed::Now,
            ),
            (
                tell("It merged.", finished, false, false),
                None,
                Passed::Refused(UNNAMED.into()),
            ),
            (
                tell("A step is done.", progress, false, false),
                None,
                Passed::Refused(UNNAMED.into()),
            ),
            (
                tell("My helper saw the login expire.", problem, false, false),
                None,
                Passed::Refused(in_their_terms("helper")),
            ),
            (
                tell("CI is red.", problem, false, false),
                Some(&about),
                Passed::Now,
            ),
            (
                tell("It merged.", finished, false, false),
                Some(&about),
                Passed::Now,
            ),
            (
                tell("A step is done.", progress, false, false),
                Some(&about),
                Passed::Roundup,
            ),
            (
                tell("A step is done.", None, false, false),
                Some(&about),
                Passed::Roundup,
            ),
            (
                tell("Nudged it.", routine, false, false),
                Some(&about),
                Passed::Roundup,
            ),
            (
                tell("A step is done.", progress, false, false),
                Some(&followed),
                Passed::Now,
            ),
            (
                tell(holding, progress, false, true),
                Some(&about),
                Passed::Roundup,
            ),
            (
                tell("The helper on it finished.", finished, false, false),
                Some(&about),
                Passed::Refused(in_their_terms("helper")),
            ),
            (
                tell("The Watch saw CI go red.", problem, false, false),
                Some(&about),
                Passed::Refused(in_their_terms("Watch")),
            ),
            (
                tell("A notice from Watch came in.", problem, false, false),
                Some(&about),
                Passed::Refused(in_their_terms("notice")),
            ),
            (
                tell("Ask 0a1b2c3d is done.", finished, false, false),
                Some(&about),
                Passed::Refused(in_their_terms("0a1b2c3d")),
            ),
            (
                tell(
                    "I'll watch CI and noticed 20261228 builds.",
                    problem,
                    false,
                    false,
                ),
                Some(&about),
                Passed::Now,
            ),
        ];
        for (t, about, passed) in table {
            assert_eq!(for_person(&t, about), passed, "{}", t.text);
        }
        assert!(in_their_terms("Watch").contains("\"Watch\""));
    }

    /// Desk's machinery is refused as the person would read it, naming the
    /// word it is; the same words in their ordinary sense pass, and so does
    /// any it can't tell.
    #[test]
    fn only_desk_s_own_machinery_is_named_as_such() {
        for (text, named) in [
            ("My helper found the slow query.", Some("helper")),
            ("Two of our helpers are on it.", Some("helpers")),
            ("The helper on the export finished.", Some("helper")),
            ("A helper is checking the docs.", Some("helper")),
            ("The Watch saw CI go red.", Some("Watch")),
            ("CI went red, Watch saw.", Some("Watch")),
            ("I told Watch about the deploy.", Some("Watch")),
            ("Watch's lane has it.", Some("Watch")),
            ("Watch saw CI go red.", Some("Watch")),
            ("A notice from Watch came in.", Some("notice")),
            ("Two notices about the session waited.", Some("notices")),
            ("Ask 0a1b2c3d is done.", Some("0a1b2c3d")),
            ("Merged 9f8e7d6c into main.", None),
            ("Commit 4b5c6d7e fixed the export.", None),
            ("Your Apple Watch app builds again.", None),
            ("The Apple Watch's battery screen is fixed.", None),
            ("A notice about cookies now shows on sign-in.", None),
            ("A notice from the build came in.", None),
            ("Two notices about ticket 3 waited.", None),
            ("I refactored the helper.", None),
            ("I asked the helper.", None),
            ("Fixed the channel picker.", None),
            ("Ticket 3 is merged <!channel>.", None),
            ("The helper function now trims names.", None),
            ("Added a helper for dates to the export.", None),
            ("Moved the date code into a helper.", None),
            ("Its helpers trim every name.", None),
            ("Watch the build: it is green now.", None),
            ("Watch CI on the dashboard.", None),
            ("I'll watch CI.", None),
            (
                "Noticed 20261228 builds; the notice period is a week.",
                None,
            ),
            ("The banner shows a notice to every user.", None),
        ] {
            assert_eq!(names_machinery(text, &HANDLES).as_deref(), named, "{text}");
        }
    }

    /// The words the gate refuses are those the boss is told never to say.
    #[test]
    fn the_machinery_refused_is_what_the_boss_is_told_never_to_say() {
        for term in ["helper", "Watch", "notice"] {
            assert!(super::super::prompt::OWN_TERMS.contains(term), "{term}");
        }
    }

    /// A word that isn't the answer is said under its subject's name: its
    /// work, the session on it and the machine that runs it; a card about
    /// a session opens with it, its folder and what it asks.
    #[test]
    fn a_word_is_said_under_its_subject_and_a_card_opens_with_its_session() {
        let on_devbox = Subject {
            work: Some("Fix the docs lint".into()),
            session: Some("docs sweep".into()),
            machine: Some("devbox".into()),
            followed: false,
        };
        assert_eq!(
            on_devbox.said("CI is red."),
            "Fix the docs lint (docs sweep on devbox): CI is red."
        );
        let session = Subject {
            work: None,
            machine: None,
            ..on_devbox.clone()
        };
        assert_eq!(session.said("CI is red."), "docs sweep: CI is red.");
        assert_eq!(Subject::default().said("CI is red."), "CI is red.");
        assert_eq!(
            card_about(
                &on_devbox,
                Some("docs"),
                Some(("Bash: cargo test", Some("it writes outside its folder"))),
                "Allow it?"
            ),
            "Fix the docs lint (docs sweep on devbox), in folder docs. It asks: Bash: cargo test (it writes outside its folder).\n\nAllow it?"
        );
        assert_eq!(
            card_about(&session, None, None, "Allow it?"),
            "docs sweep.\n\nAllow it?"
        );
        assert_eq!(
            card_about(&Subject::default(), Some("docs"), None, "Allow it?"),
            "Allow it?"
        );
    }

    /// What a word is about is an item of the work list, named by its
    /// work and the session holding it, or a session by its last turn;
    /// anything else is refused, saying what to name.
    #[tokio::test]
    async fn what_a_word_is_about_is_an_item_or_a_session_it_knows() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let held_by = Uuid::new_v4();
        let item = WorkItem {
            title: "The retry budget".into(),
            holder: Holder::Session(held_by),
            ..work::blank(Uuid::new_v4(), c.id, Utc::now(), Utc::now())
        };
        store.add_item(&item).await.unwrap();
        let handle = work::handle(item.id);
        let items = store.items(c.root(), false).await.unwrap();
        let named = |id: Uuid| (id == held_by).then(|| "retry session".to_string());
        assert_eq!(
            subject(&store, &items, &handle, named).await,
            Ok(Subject {
                work: Some("The retry budget".into()),
                session: Some("retry session".into()),
                machine: None,
                followed: false,
            })
        );
        let elsewhere = Uuid::new_v4();
        let unknown = subject(&store, &items, &format!("devbox/{elsewhere}"), |_| None)
            .await
            .unwrap_err();
        assert!(unknown.contains("no item on your work list"), "{unknown}");
        assert_eq!(
            subject(&store, &items, &held_by.to_string(), named).await,
            Ok(Subject {
                session: Some("retry session".into()),
                ..Subject::default()
            })
        );
        assert!(subject(&store, &items, "the docs", |_| None).await.is_err());
    }

    /// What about names is an ask of the person's words to answer only
    /// while it is open and the boss holds it itself: other work, an ask a
    /// helper holds or one closed is none, and so is a word about nothing.
    #[tokio::test]
    async fn about_names_an_ask_to_answer_only_while_it_is_open_and_the_boss_s() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let now = Utc::now();
        let ask = |key: &str| WorkItem {
            kind: ItemKind::Ask,
            title: "The export".into(),
            source: Some(format!("asked:{key}")),
            ..work::blank(asks::ask_id(c.id, key), c.id, now, now)
        };
        let open = store.add_item(&ask("dm:m1")).await.unwrap();
        let handed = store
            .add_item(&WorkItem {
                held_by: Some(Uuid::new_v4()),
                ..ask("dm:m2")
            })
            .await
            .unwrap();
        let other = store
            .add_item(&WorkItem {
                title: "The retry budget".into(),
                ..work::blank(Uuid::new_v4(), c.id, now, now)
            })
            .await
            .unwrap();
        let about = |id: Uuid| {
            let (store, c) = (&store, &c);
            async move { asked_about(store, c, Some(&work::handle(id))).await }
        };
        assert_eq!(about(open.id).await, Ok(Some(open.id)));
        assert_eq!(about(handed.id).await, Ok(None), "a helper's");
        assert_eq!(about(other.id).await, Ok(None), "other work");
        assert_eq!(asked_about(&store, &c, None).await, Ok(None));
        store
            .save_item(&WorkItem {
                state: crate::boss::store::ItemState::Done,
                ..open.clone()
            })
            .await
            .unwrap();
        assert_eq!(about(open.id).await, Ok(None), "closed");
    }

    /// The person's words were acknowledged once a quick reply came after
    /// them where they said them, in the DM or the thread they wrote in, or
    /// a word of the boss's since was kept as its reply to their ask; one
    /// before them, or elsewhere, acknowledges nothing.
    #[tokio::test]
    async fn the_person_s_words_are_acknowledged_by_a_quick_reply_or_a_reply_after_them() {
        use workforce_common::channels::desk::DeskMark;
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        use crate::boss::closing::tests::said_in;
        let at = said_in("dm:m1").notice.at;
        let quick = |when| {
            let mut session = Session::new("desk", "the-person", "desk");
            session.add_assistant_message("On it: checking that now.", 1);
            let row = session.messages.last_mut().unwrap();
            row.timestamp = when;
            row.desk = Some(DeskMark {
                delivery: Some(DeliveryKind::QuickReply),
                ..DeskMark::default()
            });
            crate::quick_reply::last_replied(&session)
        };
        let later = at + Duration::seconds(3);
        let earlier = at - Duration::seconds(3);
        let in_dm = [("dm:m1".to_string(), at)];
        let in_thread = [("thread:p-1:m2".to_string(), at)];
        let in_the_dm =
            |when| move |thread: Option<&str>| thread.is_none().then(|| quick(when)).flatten();
        let in_p1 = |thread: Option<&str>| (thread == Some("p-1")).then(|| quick(later)).flatten();
        let none = |_: Option<&str>| None;
        assert!(acknowledged(&store, in_the_dm(later), &c, &in_dm).await);
        assert!(!acknowledged(&store, in_the_dm(earlier), &c, &in_dm).await);
        assert!(!acknowledged(&store, none, &c, &in_dm).await);
        assert!(
            !acknowledged(&store, in_the_dm(later), &c, &in_thread).await,
            "a quick reply in the DM acknowledges nothing said in a thread"
        );
        assert!(
            acknowledged(&store, in_p1, &c, &in_thread).await,
            "one in the thread they wrote in does"
        );
        assert!(!acknowledged(&store, in_p1, &c, &in_dm).await);
        assert!(!acknowledged(&store, in_the_dm(later), &c, &[]).await);
        let replied = |dedupe: &str| WorkItem {
            kind: ItemKind::Ask,
            replied_at: Some(later),
            source: Some(format!("asked:{dedupe}")),
            ..work::blank(asks::ask_id(c.id, dedupe), c.id, at, at)
        };
        store.add_item(&replied("dm:m1")).await.unwrap();
        assert!(acknowledged(&store, none, &c, &in_dm).await);
        let both = [in_dm[0].clone(), in_thread[0].clone()];
        assert!(
            !acknowledged(&store, none, &c, &both).await,
            "each of them, not one"
        );
        store.add_item(&replied("thread:p-1:m2")).await.unwrap();
        assert!(acknowledged(&store, none, &c, &both).await);

        let named = [asks::ask_id(c.id, "dm:m1")];
        assert_eq!(
            answered_words(&store, None, &named).await,
            Some(vec![("dm:m1".to_string(), at)]),
            "the asks named, as their words were said"
        );
        let newer = said_in("dm:m9");
        assert_eq!(
            answered_words(&store, Some(&newer), &[]).await,
            Some(vec![("dm:m9".to_string(), newer.notice.at)]),
            "else the last words given"
        );
        assert_eq!(
            answered_words(&store, Some(&newer), &[Uuid::new_v4()]).await,
            None
        );
    }

    /// A word sent to the roundup waits for it where the person's settings
    /// would post it now, and is kept as they keep it otherwise.
    #[tokio::test]
    async fn a_word_sent_to_the_roundup_waits_for_it_or_is_kept_as_their_settings_keep_it() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let all = Cadence {
            roundup: RoundupEvery::Minutes(60),
            ..quiet_hours_off(Cadence::preset("as_it_happens").unwrap())
        };
        let progress = word(Saying::Report(EventKind::Progress), "A step is done.");
        let d = deliver_at_roundup(&store, &c, &all, chrono_tz::UTC, &progress)
            .await
            .unwrap();
        assert!(matches!(d, Delivered::Held(Some(_))), "{d:?}");
        let routine = word(Saying::Report(EventKind::Routine), "Nudged it.");
        let balanced = quiet_hours_off(Cadence::default());
        assert_eq!(
            deliver_at_roundup(&store, &c, &balanced, chrono_tz::UTC, &routine)
                .await
                .unwrap(),
            Delivered::Kept
        );
        let held: Vec<(HeldKind, Keeping)> = store
            .held(c.id)
            .await
            .unwrap()
            .into_iter()
            .map(|h| (h.kind, h.keeping))
            .collect();
        assert_eq!(
            held,
            [
                (HeldKind::Progress, Keeping::Hold),
                (HeldKind::Routine, Keeping::Keep)
            ]
        );
    }

    /// A card the boss makes answering the person goes now, whatever
    /// their settings hold of what needs them.
    #[tokio::test]
    async fn a_card_answering_the_person_goes_now() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let held = Cadence {
            needs_you: Route::Roundup,
            quiet_hours: Some(((0, 0), (23, 59))),
            ..Cadence::default()
        };
        let posted = parking_lot::Mutex::new(false);
        let card = question(Uuid::new_v4(), "Start the four fixes?");
        let d = weigh_card(
            &store,
            &c,
            (&held, chrono_tz::UTC),
            &card,
            Saying::Answer,
            || {
                *posted.lock() = true;
                async { Ok(()) }
            },
        )
        .await
        .unwrap();
        assert_eq!((d, posted.into_inner()), (Delivered::Now, true));
        assert!(store.held(c.id).await.unwrap().is_empty());
        assert_eq!(
            card_saying(&store, &c, Utc::now()).await,
            Saying::NeedsYou,
            "none of the person's words given"
        );
    }
}
