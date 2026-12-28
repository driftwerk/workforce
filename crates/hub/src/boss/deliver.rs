//! Every word a boss puts before the person asks their update settings
//! first ([`gate`]): it goes right away, is held for the next roundup, or
//! is kept for when they ask. What is held or kept is in the store, once
//! however often it is said, for the roundup to fold in.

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

use super::store::{BossStore, Conversation, Held, HeldKind, Keeping};
use crate::desk_surface::Stamp;
use crate::serve::AgentService;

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
/// at once (DW-1302 §3.2): all but its answer to them, a problem, what
/// needs them and its having stopped waits for the roundup where their
/// settings would post it now, so its work never crowds their chat. Its
/// decisions are its own work, an important one too: what of one needs
/// the person is a card, which goes at once.
fn braked(c: &Conversation, saying: Saying) -> Option<HeldKind> {
    c.child.as_ref().filter(|k| k.watch)?;
    match saying {
        Saying::Answer
        | Saying::NeedsYou
        | Saying::Stopped
        | Saying::Report(EventKind::Problem | EventKind::NeedsYou | EventKind::Stopped) => None,
        Saying::Report(EventKind::Finished | EventKind::Progress | EventKind::Routine)
        | Saying::Decision { .. } => kind_of(saying),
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
        Err(held) => {
            let holding = Holding {
                id,
                about: None,
                text: word.text.clone(),
                card: None,
            };
            keep(store, c, held, holding, now).await?;
            Ok(unsent(held.1, cadence, now, &tz))
        }
    }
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

    /// DW-1302 H1: Watch's words wait for the roundup even when the
    /// person hears everything as it happens, but its problems, what needs
    /// the person, its having stopped and its answer to them; main's go as their settings say,
    /// and what those keep Watch's keeps as they do.
    #[tokio::test]
    async fn watch_puts_only_problems_needs_and_answers_before_the_person_at_once() {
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
            Saying::Report(EventKind::Finished),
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
        assert_eq!(
            delivered(&store, &watch, &never, &finished).await.0,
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
