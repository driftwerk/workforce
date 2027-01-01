//! Desk's helpers (DW-1231 §2): main, the person's front conversation,
//! answers at once and hands what takes longer to a helper, a child
//! conversation of its own for one of the person's asks. A helper is the
//! boss itself (its agent, tools, rules and memory) at work on that one
//! request beside main and the rest, durable as every child is: its inbox
//! and transcript are kept, any replica runs its turns, one at a time, in
//! a pool of slots of its own. It answers the person under their message,
//! and Watch hears it did without being woken.

mod tool;

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{dm_thread_channel, DeskTarget};
use workforce_common::session::{MessageRole, SessionMessage, SessionStore};
use workforce_desk::update_write::EventKind;
use workforce_nats::chat::TurnControl;

use super::channels::{self, Event};
use super::notices::quoted_own;
use super::person::{self, Via};
use super::store::{
    BossStore, ChannelState, Conversation, ItemState, NewNotice, Notice, NoticeKind, NoticeState,
    PauseWhy, WorkItem,
};
use super::work::{self, asks};
use super::{Bosses, HELPERS};
use crate::conversation_seed::SeedScope;
use crate::serve::AgentService;

pub(crate) use tool::{HelperTool, NAME};

/// The feature a hub whose bosses have helpers offers Desk.
pub(crate) const FEATURE: &str = "boss.helpers";

/// The feature a hub offers Desk whose replies in a thread of a boss's DM
/// go to the helper on its row, and that stops and resumes a helper on its
/// own routes (`/helpers/{conversation}/stop`, `/resume`).
pub(crate) const THREADS_FEATURE: &str = "boss.threads_are_helpers";

/// How a helper is named: by the request it answers.
pub(crate) fn name(ask: &WorkItem) -> String {
    format!("the helper on “{}”", work::name_of(ask))
}

/// The row of main's DM the helper for `ask` hangs on, and whether that row
/// is there already: words the person wrote in the DM are its row, and
/// words in a thread of it the row that thread is on; words from elsewhere
/// get one naming the request.
fn anchor_of(main: Uuid, ask: &WorkItem) -> (String, bool) {
    match asks::words_key(ask).and_then(Via::of_dedupe) {
        Some((Via::Desk, id)) => (person::row_id(main, id), true),
        Some((Via::Thread(parent), _)) => (parent.to_string(), true),
        _ => (
            Uuid::new_v5(&main, format!("helper:{}", ask.id).as_bytes()).to_string(),
            false,
        ),
    }
}

/// How long at most an ask the boss is given up on waits for words of the
/// person's to be heard before they are told of it all the same: long
/// enough for a hub that was off overnight to hear them first.
const HEARD_WITHIN: chrono::Duration = chrono::Duration::days(1);

/// Whether words of the person's wait where `ask`, given up on, may be what
/// they are of, so they aren't to be told yet that the boss stopped: in the
/// conversation that acts on it, those a helper left main as it ended too,
/// or with a helper at work on the row it hangs on, one hearing them since
/// before the boss was given up on too. Never for longer than
/// [`HEARD_WITHIN`] ([`still_to_hear`]).
pub(crate) async fn words_wait(store: &dyn BossStore, ask: &WorkItem) -> Result<bool> {
    let Some(since) = ask.carry_at else {
        return Ok(false);
    };
    let (acting, row) = (ask.acting(), anchor_of(ask.conversation, ask).0);
    let mut words = store.person_words(acting, since).await?;
    let beside: Vec<Uuid> = store
        .children(ask.conversation, false)
        .await?
        .iter()
        .filter(|c| c.id != acting && is_helper(c) && c.anchor() == Some(row.as_str()))
        .map(|c| c.id)
        .collect();
    for helper in beside {
        // Its turns are its own: it may have begun on them before `since`.
        let theirs = store.person_words(helper, DateTime::UNIX_EPOCH).await?;
        words.extend(
            theirs.into_iter().filter(|n| {
                n.state != NoticeState::Done || n.given_at.is_some_and(|at| at > since)
            }),
        );
    }
    let left = store
        .pending_of(acting, Some(&[NoticeKind::Channel]), LEFT_READ)
        .await?
        .iter()
        .any(|n| matches!(channels::event_of(&n.notice.dedupe), Some(Event::Wrote)));
    Ok(still_to_hear(&words, left, since, store.now().await?))
}

/// How many of main's pending notices of its children are read for the
/// person's words.
const LEFT_READ: usize = 1000;

/// Whether, at `now`, the boss is still to hear the person before they are
/// told of an ask given up on at `since`: one of `words`, theirs not done or
/// given since then, isn't done, and the first of them came within
/// [`HEARD_WITHIN`], so neither words that keep coming nor words never heard
/// put it off for ever; or an ended helper `left` main some, within as long
/// of `since`, as those say nothing of the ones before them.
fn still_to_hear(words: &[Notice], left: bool, since: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let within = |at: DateTime<Utc>| now - at < HEARD_WITHIN;
    let waits = words.iter().any(|n| n.state != NoticeState::Done);
    let first = words.iter().map(|n| n.recorded_at).min();
    (waits && first.is_some_and(within)) || (left && within(since))
}

/// Whether `c` is a helper.
pub(crate) fn is_helper(c: &Conversation) -> bool {
    c.child.as_ref().is_some_and(|k| k.helper)
}

/// The helper of `main`, a main conversation, for its open ask `ask`,
/// started when it has none and started again when it was closed: the
/// thread under the person's message, the ask handed to it, briefed with
/// the ask's words, `brief` (main's own words of what to do), main's
/// recent conversation but the person's words of its other open requests
/// ([`others_words`]), and the family's other work and main's watches but
/// none of the person's other words ([`super::runner::owed_again_for`]),
/// their times read in `tz`, and woken, with `heard`, the person's
/// words that start it, when it is started for them. Each step is
/// idempotent, so a replica that stops half way, or another racing it,
/// makes one helper; one already at work on `ask`, or started by another
/// meanwhile, is left to it, unbriefed again but let run: started, handed
/// `ask`, briefed, given `heard` and let run in one step. The helper, and
/// whether it was briefed now.
pub(crate) async fn start(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
    ask: &WorkItem,
    brief: &str,
    heard: Option<&NewNotice>,
    tz: Tz,
) -> Result<(Conversation, bool)> {
    let store = bosses.store.as_ref();
    let (anchor, own) = anchor_of(main.id, ask);
    let session = sessions.get_or_create(
        &dm_thread_channel(&anchor),
        &main.key.person,
        &main.key.agent,
    )?;
    let id: Uuid = session.id.parse().map_err(|_| {
        eyre!(
            "the thread session {} has no id a conversation can take",
            session.id
        )
    })?;
    let there = store.ensure_helper(id, main, ask.id, &anchor).await?;
    super::conversation::mark(sessions, &session.id, &there.key)?;
    if !own {
        super::dm::keep_once(
            sessions,
            main.id,
            &channels::anchor_row(&anchor, &there, &name(ask)),
        )?;
    }
    let starts = there.child.as_ref().map_or(0, |c| c.starts);
    let brief = [
        Some(format!(
            "You are at work on ask {}, which the person wrote:\n{}",
            work::handle(ask.id),
            quoted_own(words_of(ask), "the person")
        )),
        (!brief.trim().is_empty())
            .then(|| format!("What main asks of you:\n{}", quoted_own(brief, "main"))),
        channels::said(
            sessions,
            main.id,
            None,
            SeedScope::Main,
            others_words(store, main, ask).await?,
        )?,
        Some(
            super::runner::owed_again_for(store, main, ask, tz)
                .await?
                .text,
        ),
    ];
    let brief = channels::briefing(
        &there,
        &format!("{}{}", super::inbox::BRIEF, starts + 1),
        brief,
        store.now().await?,
    )
    .ok_or_else(|| eyre!("the helper on ask {} has no brief", work::handle(ask.id)))?;
    let given: Vec<NewNotice> = std::iter::once(brief).chain(heard.cloned()).collect();
    let started = store.start_helper(there.id, starts, ask.id, &given).await?;
    match &started {
        Some(helper) if helper.key != there.key => {
            super::conversation::mark(sessions, &session.id, &helper.key)?
        }
        Some(_) => {}
        None => {
            store.resume(there.id, &PauseWhy::STARTED).await?;
        }
    }
    bosses.bus.kick(there.id).await;
    Ok(match started {
        Some(helper) => {
            logged(main.id, &helper, ask, "helper started");
            (helper, true)
        }
        None => (there, false),
    })
}

/// Whether a row of `main`'s DM holds the person's words of one of its
/// open requests but `ask`, wherever they said them, kept as their row or
/// under their own id: a helper on `ask` is briefed with none of them as
/// its own.
async fn others_words(
    store: &dyn BossStore,
    main: &Conversation,
    ask: &WorkItem,
) -> Result<impl Fn(&SessionMessage) -> bool> {
    let words: HashSet<String> = store
        .items(main.root(), true)
        .await?
        .iter()
        .filter(|other| other.id != ask.id)
        .filter_map(|other| asks::words_key(other).and_then(Via::of_dedupe))
        .map(|(_, id)| id.to_string())
        .collect();
    let root = main.root();
    Ok(move |m: &SessionMessage| {
        m.role == MessageRole::User
            && (m.external_id.as_ref().is_some_and(|id| words.contains(id))
                || words.iter().any(|id| person::row_id(root, id) == m.id))
    })
}

/// How many times a reply in a thread is tried on its row when another
/// replica changed the helper there meanwhile.
const ROW_TRIES: usize = 3;

/// What a thread of main's DM is to the person's reply in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    /// Its helper at work: it hears the reply.
    Heard,
    /// The Watch's, a channel an earlier build opened that no sweep retired
    /// yet, or no child of main's: main hears the reply, as Watch hears
    /// only notices.
    Main,
    /// No helper yet, one that ended, or a retired thread: the reply starts
    /// one there.
    Start,
}

/// What `there`, the conversation the thread of `main`'s DM is, if any, is
/// to a reply in it.
fn row_of(there: Option<&Conversation>, main: Uuid) -> Row {
    let Some(c) = there else {
        return Row::Start;
    };
    let (heard, starts) =
        c.child
            .as_ref()
            .filter(|k| k.parent == main)
            .map_or((false, false), |k| {
                (
                    k.helper && k.state == ChannelState::Open,
                    k.helper || k.is_retired(),
                )
            });
    match (heard, starts) {
        (true, _) => Row::Heard,
        (false, true) => Row::Start,
        (false, false) => Row::Main,
    }
}

/// Who hears `heard`, the person's words in the thread `thread` of `main`'s
/// DM on its row `parent` (DW-1231 §3.1): its helper at work; else the
/// helper at work beside it that main handed the row's open ask
/// ([`row_holder`]); else a helper started there, or started again, for the
/// row's open ask or, with none, the ask of their words, given them as it
/// starts, their message `shown` kept in the thread first so the files it
/// carries can be opened by the turn it wakes. The conversation, and
/// whether this call gave it their words; `None` when main hears them: it
/// heard them already, Watch's thread or a channel no sweep retired yet
/// holds the thread,
/// there is no room for another helper beside main, or none could be
/// started, the ask made of them for one forgotten again. However many
/// replicas take words in that thread at once, it has one helper, and words
/// heard already, in that thread or by the helper they were given to, are
/// given where they were heard again, never started on. The ask made of
/// them is forgotten again, while nothing holds it, when it fails.
pub(crate) async fn on_row(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
    (thread, parent): (Uuid, &str),
    (heard, shown): (&NewNotice, &SessionMessage),
    tz: Tz,
) -> Result<Option<(Conversation, bool)>> {
    let (at, words, mut made) = ((thread, parent), (heard, shown), None);
    let found = routed(bosses, sessions, main, at, words, tz, &mut made).await;
    if let (Err(_), Some(ask)) = (&found, made) {
        if let Err(e) = bosses.store.forget_unheld(ask).await {
            tracing::warn!(target: HELPERS, main = %main.id, %ask, error = %format!("{e:#}"), "the ask of a reply in a thread no helper was found for wasn't forgotten");
        }
    }
    found
}

/// [`on_row`], the ask it made of the person's words kept in `made`.
async fn routed(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
    (thread, parent): (Uuid, &str),
    (heard, shown): (&NewNotice, &SessionMessage),
    tz: Tz,
    made: &mut Option<Uuid>,
) -> Result<Option<(Conversation, bool)>> {
    let store = bosses.store.as_ref();
    let (mut tried, mut mains) = (false, false);
    for _ in 0..ROW_TRIES {
        mains = store.noticed(main.id, &heard.dedupe).await?.is_some();
        if mains {
            break;
        }
        if let Some(c) = heard_in(store, (main.id, thread), &heard.dedupe).await? {
            heard_by(store, (main.id, thread), *made, &c).await?;
            return Ok(Some((c, tried)));
        }
        let there = store.conversation(thread).await?;
        match (row_of(there.as_ref(), main.id), there) {
            (Row::Heard, Some(c)) => {
                if let Some(ask) = *made {
                    store.hand(ask, c.id).await?;
                }
                return Ok(Some((c, false)));
            }
            (Row::Main, _) => break,
            _ => {}
        }
        if let Some(c) = row_holder(store, main.id, thread, parent).await? {
            super::dm::keep_once_where(sessions, main, Via::Thread(parent), shown)?;
            let given = NewNotice {
                conversation: c.id,
                ..heard.clone()
            };
            if let Some(new) = store.record_open(&given).await? {
                heard_by(store, (main.id, thread), *made, &c).await?;
                return Ok(Some((c, new || tried)));
            }
            continue;
        }
        if let Some(c) = heard_in(store, (main.id, thread), &heard.dedupe).await? {
            heard_by(store, (main.id, thread), *made, &c).await?;
            return Ok(Some((c, tried)));
        }
        if !channels::room(store, main).await? {
            break;
        }
        let ask = match row_ask(store, main.id, thread, parent).await? {
            Some(ask) => ask,
            None => {
                let ask = reply_ask(store, thread, main.id, heard).await?;
                *made = Some(ask.id);
                ask
            }
        };
        super::dm::keep_once_where(sessions, main, Via::Thread(parent), shown)?;
        tried = true;
        match start(bosses, sessions, main, &ask, "", Some(heard), tz).await {
            Ok((helper, true)) => return Ok(Some((helper, true))),
            Ok((_, false)) => {}
            Err(e) => {
                tracing::warn!(target: HELPERS, main = %main.id, %thread, error = %format!("{e:#}"), "a helper for a reply in a thread wasn't started: its row is read again")
            }
        }
    }
    if let Some(ask) = *made {
        if !store.forget_unheld(ask).await? && !mains {
            let there = store.conversation(thread).await?;
            if let Some(c) = there.filter(|c| row_of(Some(c), main.id) == Row::Heard) {
                store.hand(ask, c.id).await?;
                return Ok(Some((c, tried)));
            }
        }
    }
    if mains {
        return Ok(None);
    }
    Ok(heard_in(store, (main.id, thread), &heard.dedupe)
        .await?
        .map(|c| (c, tried)))
}

/// The conversation that heard the person's words keyed `dedupe` already,
/// whatever became of it since: `thread`, the thread of `main`'s DM they
/// were written in, or else the helper beside `main` on another thread
/// that they were given to.
async fn heard_in(
    store: &dyn BossStore,
    (main, thread): (Uuid, Uuid),
    dedupe: &str,
) -> Result<Option<Conversation>> {
    let heard = match store.noticed(thread, dedupe).await? {
        Some(_) => Some(thread),
        None => store.noticed_beside(main, dedupe).await?,
    };
    match heard {
        Some(heard) => store.conversation(heard).await,
        None => Ok(None),
    }
}

/// `made`, the ask this call put on `main`'s list of the person's words in
/// `thread`, once `c` heard them: handed to `c` when it is that thread's
/// helper at work, left be when that helper ended, as it may be main's
/// again, and forgotten while nothing holds it when `c` is another
/// thread's, which keeps an ask of its own of them.
async fn heard_by(
    store: &dyn BossStore,
    (main, thread): (Uuid, Uuid),
    made: Option<Uuid>,
    c: &Conversation,
) -> Result<()> {
    let Some(ask) = made else {
        return Ok(());
    };
    match (c.id == thread, row_of(Some(c), main)) {
        (true, Row::Heard) => store.hand(ask, c.id).await.map(drop),
        (true, _) => Ok(()),
        (false, _) => store.forget_unheld(ask).await.map(drop),
    }
}

/// The open ask of the person's on `main`'s list whose helper hangs on the
/// row `parent` of its DM, held by main or by `thread`, the thread on it.
async fn row_ask(
    store: &dyn BossStore,
    main: Uuid,
    thread: Uuid,
    parent: &str,
) -> Result<Option<WorkItem>> {
    Ok(store.items(main, true).await?.into_iter().find(|a| {
        asks::is_ask(a) && a.held_by.is_none_or(|by| by == thread) && anchor_of(main, a).0 == parent
    }))
}

/// The helper of `main`'s at work beside `thread` that holds an open ask of
/// the person's whose helper hangs on the row `parent`, the thread on it:
/// main handed it that ask, so it hears what they say under it.
async fn row_holder(
    store: &dyn BossStore,
    main: Uuid,
    thread: Uuid,
    parent: &str,
) -> Result<Option<Conversation>> {
    let holders: Vec<Uuid> = store
        .items(main, true)
        .await?
        .into_iter()
        .filter(|a| asks::is_ask(a) && anchor_of(main, a).0 == parent)
        .filter_map(|a| a.held_by.filter(|by| *by != thread))
        .collect();
    for by in holders {
        let at_work = store
            .conversation(by)
            .await?
            .filter(|c| is_helper(c) && row_of(Some(c), main) == Row::Heard);
        if at_work.is_some() {
            return Ok(at_work);
        }
    }
    Ok(None)
}

/// The ask of `heard`, the person's words in the thread `thread` of
/// `main`'s DM, on main's list: the one a turn of the helper there would
/// make of them, from their words as the inbox keeps them. Made for a
/// helper that then wasn't started, it is forgotten again, so main, hearing
/// them, makes its own.
async fn reply_ask(
    store: &dyn BossStore,
    thread: Uuid,
    main: Uuid,
    heard: &NewNotice,
) -> Result<WorkItem> {
    let kept = NewNotice {
        text: workforce_common::financial::masked_text(&heard.text),
        ..heard.clone()
    };
    let ask = asks::asked(thread, main, &kept, store.now().await?)
        .ok_or_else(|| eyre!("the words in thread {thread} are no person's"))?;
    store.add_item(&ask).await
}

/// Whether `c` is a helper that has ended: answered, failed or stopped.
pub(crate) fn is_ended(c: &Conversation) -> bool {
    c.child
        .as_ref()
        .is_some_and(|k| k.helper && k.state != ChannelState::Open)
}

/// The person's words of `ask`: whole as it keeps them when its title
/// doesn't say all of them, else its title.
fn words_of(ask: &WorkItem) -> &str {
    match ask.detail.trim() {
        "" => ask.title.as_str(),
        _ => ask.detail.as_str(),
    }
}

/// Logs `what` of `helper`, main's `main`, at work on `ask`, under
/// [`HELPERS`]: its metadata alone.
fn logged(main: Uuid, helper: &Conversation, ask: &WorkItem, what: &str) {
    let ms_since_words = (chrono::Utc::now() - ask.created_at)
        .num_milliseconds()
        .max(0);
    tracing::info!(
        target: HELPERS,
        main = %main,
        helper = %helper.id,
        ask = %work::handle(ask.id),
        ms_since_words,
        "{what}"
    );
}

/// Gives `helper` the words `text` of `by`'s running turn, main's or its
/// Watch's, said as theirs, and the ask `ask` when it names one, to act on
/// now: given to its running turn as a follow-up, or to its next; once
/// however often the same turn says them to it as started. Whether it was
/// told: not once it has ended, one that ended meanwhile ended again unless
/// it was started again since.
pub(crate) async fn tell(
    bosses: &Bosses,
    by: &Conversation,
    helper: &Conversation,
    text: &str,
    ask: Option<&WorkItem>,
) -> Result<bool> {
    let store = bosses.store.as_ref();
    let Some(starts) = store
        .conversation(helper.id)
        .await?
        .filter(|h| !is_ended(h))
        .and_then(|h| h.child.map(|c| c.starts))
    else {
        return Ok(false);
    };
    if let Some(ask) = ask {
        if !store.hand(ask.id, helper.id).await? {
            return Ok(false);
        }
    }
    let from = match by.is_watch() {
        true => channels::WATCH_NAME,
        false => "Main",
    };
    let words = match ask {
        Some(ask) => format!(
            "{from}: {text}\nIt hands you ask {} too, which the person wrote:\n{}",
            work::handle(ask.id),
            quoted_own(words_of(ask), "the person")
        ),
        None => format!("{from}: {text}"),
    };
    let said = Uuid::new_v5(&helper.id, words.as_bytes());
    let notice = NewNotice {
        conversation: helper.id,
        kind: NoticeKind::Handed,
        source: "boss".into(),
        about: Some(channels::about(by.id)),
        dedupe: format!("{FROM_MAIN}{}:{starts}:{said}", by.latest_turn()),
        text: words,
        at: store.now().await?,
        digest: None,
    };
    let recorded = store.record(&notice).await?.is_some();
    let told = match store.conversation(helper.id).await? {
        Some(now) if is_ended(&now) => !end(bosses, &now, true).await?,
        Some(_) => true,
        None => false,
    };
    if told && recorded {
        bosses.bus.kick(helper.id).await;
    }
    Ok(told)
}

/// What the words [`tell`] gives a helper are kept by begins with.
const FROM_MAIN: &str = "main:";

/// Whether `notice` is main's words to a helper ([`tell`]).
pub(crate) fn from_main(notice: &NewNotice) -> bool {
    notice.kind == NoticeKind::Handed && notice.dedupe.starts_with(FROM_MAIN)
}

/// Stops `helper`, `service`'s, at once wherever its turn runs: ended by
/// main ([`ended`]), what it held handed back to main, open. Whether it
/// stopped: not when it was started again since it was read.
pub(crate) async fn stop(
    bosses: &Bosses,
    service: &AgentService,
    helper: &Conversation,
) -> Result<bool> {
    if !end(bosses, helper, true).await? {
        return Ok(false);
    }
    crate::gateway::steer(
        service.nats().as_ref(),
        service,
        &helper.id.to_string(),
        TurnControl::Cancel,
    )
    .await;
    if let Some(ask) = ask_of(bosses.store.as_ref(), helper).await? {
        logged(helper.root(), helper, &ask, "helper stopped");
    }
    Ok(true)
}

/// The ask `helper` answers.
async fn ask_of(store: &dyn BossStore, helper: &Conversation) -> Result<Option<WorkItem>> {
    match helper.child.as_ref().and_then(|c| c.helps()) {
        Some(ask) => store.item(ask).await,
        None => Ok(None),
    }
}

/// What an ended helper's notices not yet done are left as.
const ENDED: &str = "the helper ended";

/// Ends `helper` as it stood when read, in one step, so it takes no turn
/// again until [`start`] opens it and what comes for it meanwhile goes to
/// main: archived, what it left undone that is news to main told to it
/// ([`channels::left_for_main`]), what it was asked and left unanswered
/// asked of main ([`channels::settled`]), what it held handed back to main,
/// open, and its inbox left done. One woken after it ended is ended again, so
/// nothing is left waiting on it. Whether it ended: not when it was started
/// again since it was read, which that start goes on with.
pub(crate) async fn ended(bosses: &Bosses, helper: &Conversation) -> Result<bool> {
    end(bosses, helper, false).await
}

/// [`ended`], by main itself when `by_main`, which knows what it told the
/// helper and is not told it again.
async fn end(bosses: &Bosses, helper: &Conversation, by_main: bool) -> Result<bool> {
    let store = bosses.store.as_ref();
    let Some(starts) = helper.child.as_ref().map(|c| c.starts) else {
        return Ok(false);
    };
    let told = channels::left_for_main(store, helper, by_main).await?;
    let settled = channels::settled(bosses, std::slice::from_ref(helper)).await;
    let lapsed = channels::claims_lapsed(bosses, store.now().await?);
    let Some((_, said)) = store
        .end_helper(helper.id, starts, ENDED, &settled, lapsed, &told)
        .await?
    else {
        return Ok(false);
    };
    if said {
        bosses.bus.kick(helper.root()).await;
    }
    Ok(true)
}

/// `helper`, its ask `ask` closed: main told it answered, once, without
/// being woken, and the helper ended at once (its whole history is the
/// thread under the person's message) unless it goes on with another of
/// the person's requests or what waits for it.
pub(crate) async fn closed(bosses: &Bosses, helper: &Conversation, ask: &WorkItem) -> Result<()> {
    match goes_on(bosses.store.as_ref(), helper).await? {
        true => told_main(bosses, helper, ask).await,
        false => finished(bosses, helper, ask).await,
    }
}

/// The helper on the person's words kept under `dedupe` in the conversation
/// `main`, if one is: it holds the ask of them open.
pub(crate) async fn on_words(
    store: &dyn BossStore,
    main: Uuid,
    dedupe: &str,
) -> Result<Option<Conversation>> {
    let ask = store.item(asks::ask_id(main, dedupe)).await?;
    let holder = ask.filter(|a| a.state.is_open()).and_then(|a| a.held_by);
    Ok(match holder {
        Some(id) => store.conversation(id).await?.filter(is_helper),
        None => None,
    })
}

/// Whether `helper` has work still: one of the person's requests it holds
/// open, or what it was given or is to be given.
async fn goes_on(store: &dyn BossStore, helper: &Conversation) -> Result<bool> {
    let tally = store.tally(helper.id).await?;
    Ok(tally.pending + tally.given > 0 || holds_open(store, helper).await?)
}

/// Whether `helper` holds one of the person's requests open.
pub(crate) async fn holds_open(store: &dyn BossStore, helper: &Conversation) -> Result<bool> {
    Ok(work::held(store, helper)
        .await?
        .iter()
        .any(|i| asks::is_ask(i) && i.state.is_open()))
}

/// Main told `helper` answered `ask`, when it is done: once, unwoken.
async fn told_main(bosses: &Bosses, helper: &Conversation, ask: &WorkItem) -> Result<()> {
    if ask.state != ItemState::Done {
        return Ok(());
    }
    let said = format!("“{}” is done.", ask.title);
    channels::tell_main(bosses, helper, Event::Answered, &ask.id.to_string(), &said).await
}

/// `helper`, its ask `ask` closed, ended, main told it answered.
async fn finished(bosses: &Bosses, helper: &Conversation, ask: &WorkItem) -> Result<()> {
    told_main(bosses, helper, ask).await?;
    if ended(bosses, helper).await? {
        logged(helper.root(), helper, ask, "helper answered");
    }
    Ok(())
}

/// Hands main each of the person's requests `helper` closed, its turn kept:
/// what it closed in a turn that was is no longer its, so one it closed and
/// has still was closed in a turn that wasn't, or in one that left the
/// person's words unanswered and whose turn to answer them failed, which
/// comes before this ([`failed`]).
pub(crate) async fn hands_back(store: &dyn BossStore, helper: &Conversation) -> Result<()> {
    for ask in work::held(store, helper).await? {
        if asks::is_ask(&ask) && !ask.state.is_open() {
            store
                .hand_from(ask.id, Some(helper.id), helper.root())
                .await?;
        }
    }
    Ok(())
}

/// Opens again each of the person's requests `helper`, its turn failed, has
/// still and marked done without answering them ([`asks::no_longer_owed`]):
/// those it opened, but for the ones its end opens as it leaves main their
/// words ([`asks::opens_again`]), and those whose words are marked left, as
/// their person is told of those instead ([`asks::words_left`]).
async fn left_unanswered(store: &dyn BossStore, helper: &Conversation) -> Result<Vec<WorkItem>> {
    let mut opened = Vec::new();
    for ask in work::held(store, helper).await? {
        if asks::is_ask(&ask)
            && !ask.state.is_open()
            && !asks::no_longer_owed(&ask, helper.id)
            && !asks::opens_again(store, &ask, helper.id).await?
            && !asks::words_left(store, &ask, helper.id).await?
            && asks::reopened(store, &ask).await?
        {
            opened.push(ask);
        }
    }
    Ok(opened)
}

/// How many requests [`open_again`] names.
const NAMED_MAX: usize = 3;

/// What main is told first of the requests `opened` again as their helper
/// failed: short, as it is shown the start of what is said alone.
fn open_again(opened: &[WorkItem]) -> String {
    if opened.is_empty() {
        return String::new();
    }
    let named = opened
        .iter()
        .take(NAMED_MAX)
        .map(|a| work::handle(a.id))
        .collect::<Vec<_>>()
        .join(", ");
    let more = match opened.len().saturating_sub(NAMED_MAX) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("Open again, marked done but maybe never answered: ask {named}{more}. Answer each, or drop it if you know the person has its answer. ")
}

/// `helper`, whose turn failed with `error`: ended as answered when its ask
/// is closed, unless ending it opens the ask again, as it was never
/// answered; else ended, its request main's again, and its family woken to
/// tell the person and start it again if it should, or told that main alone
/// answers it when main is left words to answer it by
/// ([`asks::main_answers`]). Each request it marked done and never answered,
/// of words it isn't left with, as main heard them or an earlier turn of its
/// did, is opened again first ([`left_unanswered`]), and its family woken
/// for those too. Left be when it was started again meanwhile.
pub(crate) async fn failed(bosses: &Bosses, helper: &Conversation, error: &str) -> Result<()> {
    let store = bosses.store.as_ref();
    // Opened before the helper ends: a hub that stops between the two leaves
    // it at work on an open ask, never one closed unanswered.
    let mut opened = left_unanswered(store, helper).await?;
    let own = ask_of(store, helper).await?;
    let closed = own.as_ref().filter(|a| !a.state.is_open());
    // Read before the helper ends, which is done with its words.
    let main_answers = match &own {
        Some(ask) => asks::main_answers(store, ask, helper.id).await?,
        None => false,
    };
    let mains = own.as_ref().filter(|_| main_answers);
    if let Some(answered) = closed {
        if opened.is_empty() && mains.is_none() {
            return finished(bosses, helper, answered).await;
        }
        if mains.is_none() {
            told_main(bosses, helper, answered).await?;
        }
    }
    if !ended(bosses, helper).await? {
        return Ok(());
    }
    opened.retain(|a| mains.is_none_or(|own| own.id != a.id));
    let first = open_again(&opened);
    // The error comes last, as only the start of what is said is shown.
    let said = match (mains, closed) {
        (Some(ask), _) => format!(
            "Only main answers ask {}. {first}{error}.",
            work::handle(ask.id)
        ),
        (None, Some(_)) => format!("{first}{error}."),
        (None, None) => {
            let named = own
                .as_ref()
                .map(|a| format!(" (ask {})", work::handle(a.id)))
                .unwrap_or_default();
            format!(
                "{first}Its request is yours again{named}: tell the person, and start a helper on it again with {NAME} start if it should go on. {error}."
            )
        }
    };
    channels::tell_main(bosses, helper, Event::Failing, &helper.latest_turn(), &said).await?;
    if let Some(ask) = own {
        logged(helper.root(), helper, &ask, "helper failed");
    }
    Ok(())
}

/// Where a helper's word to the person goes: main's DM, as the reply to
/// the row it hangs on, the person's own message when it is theirs.
pub(crate) fn told_at(helper: &Conversation) -> (DeskTarget, Option<Uuid>) {
    let row = helper.anchor().and_then(|a| a.parse().ok());
    (person::told_target(None), row)
}

/// The asks of the person's that `helper` holds and its tell answers:
/// those `named`, each its own; else its own, said `done` the one it holds
/// open, and said where it stands the open ones of the words given to its
/// running turn, waiting or put with someone else too
/// ([`asks::given_asks`]). Those it closed already are among them, so a
/// tell told again by a turn its hub lost is known as the same answer. Why
/// not, said to the helper, when one named is no ask it holds, or it holds
/// several open and said done naming none, so one answer never closes
/// another.
pub(crate) async fn answering(
    store: &dyn BossStore,
    helper: &Conversation,
    named: &[Uuid],
    done: bool,
) -> std::result::Result<Vec<WorkItem>, String> {
    let held: Vec<WorkItem> = work::held(store, helper)
        .await
        .map_err(|_| {
            "Not told: the requests you hold couldn't be read just now; try again.".to_string()
        })?
        .into_iter()
        .filter(asks::is_ask)
        .collect();
    if let Some(other) = named.iter().find(|id| !held.iter().any(|a| a.id == **id)) {
        return Err(format!(
            "Not told: ask {} is no request of yours; name those you hold.",
            work::handle(*other)
        ));
    }
    let open: Vec<&WorkItem> = held.iter().filter(|a| a.state.is_open()).collect();
    if named.is_empty() && done && open.len() > 1 {
        return Err(format!(
            "Not told: you hold {} of their requests (ask {}): name the ones this answers with ask, so one answer never closes another.",
            open.len(),
            open.iter()
                .map(|a| work::handle(a.id))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let own = helper.child.as_ref().and_then(|c| c.helps());
    let given: Vec<Uuid> = match (named, done) {
        ([], false) => asks::given_asks(store, helper, None).await.map_err(|_| {
            "Not told: the person's words you were given couldn't be read just now; try again."
                .to_string()
        })?,
        _ => Vec::new(),
    };
    Ok(held
        .into_iter()
        .filter(|a| match named {
            [] => {
                Some(a.id) == own
                    || (done && a.state.is_open())
                    || (given.contains(&a.id) && a.state.is_open())
            }
            named => named.contains(&a.id),
        })
        .collect())
}

/// Whether the turn `helper` runs was given what the person said in its
/// thread and no work: what it tells them naming no ask is of that, and of
/// the ask it helps with only when it finishes it.
pub(crate) async fn is_on_its_thread(store: &dyn BossStore, helper: &Conversation) -> Result<bool> {
    let given = store.given(helper.id, &helper.latest_turn()).await?;
    let any = |kind| given.iter().any(|n| n.notice.kind == kind);
    Ok(any(NoticeKind::Person) && !any(NoticeKind::Handed))
}

/// The id of `helper`'s answer finishing `answers`, since it was started
/// for the `starts`th time ([`super::store::Child::starts`]): the same
/// however often it is told, so one told again by a turn its hub lost is
/// posted once.
pub(crate) fn answer_id(helper: Uuid, starts: i64, answers: &[WorkItem]) -> String {
    let mut ids: Vec<String> = answers.iter().map(|a| a.id.to_string()).collect();
    ids.sort();
    Uuid::new_v5(
        &helper,
        format!("answer:{starts}:{}", ids.join(",")).as_bytes(),
    )
    .to_string()
}

/// `helper`'s tell `text` to the person told, answering `answers`, those it
/// `named` if any: kept as replied to now, and those still open, and held as
/// they were, closed as they are now when it said it is `done` with them,
/// main told each it answered, once, without being woken: the handles of
/// those it closed. One it had marked done before it told them is kept as
/// answered too, unless it named none and has another they still wait on,
/// which it may be the answer to alone.
pub(crate) async fn answered(
    bosses: &Bosses,
    helper: &Conversation,
    answers: &[WorkItem],
    named: &[Uuid],
    done: bool,
    text: &str,
) -> Result<Vec<String>> {
    let store = bosses.store.as_ref();
    let now = store.now().await?;
    let ids: Vec<Uuid> = answers.iter().map(|a| a.id).collect();
    store.replied(&ids, now).await?;
    if !done {
        return Ok(Vec::new());
    }
    let owed: Vec<Uuid> = work::held(store, helper)
        .await?
        .iter()
        .filter(|a| asks::is_ask(a) && !asks::no_longer_owed(a, helper.id))
        .map(|a| a.id)
        .collect();
    let marked = |a: &WorkItem| {
        a.state == ItemState::Done
            && !asks::answered_whole(a)
            && (named.contains(&a.id) || owed.iter().all(|other| *other == a.id))
    };
    let mut closed = Vec::new();
    for was in answers {
        let Some(ask) = store
            .item(was.id)
            .await?
            .filter(|a| a.held_by == was.held_by)
        else {
            continue;
        };
        let kept = if ask.state.is_open() && asks::the_boss_holds(&ask) {
            asks::close(store, ask, asks::HELPER_ANSWERED, now).await?
        } else if marked(&ask) {
            asks::marked_answered(store, ask, asks::HELPER_ANSWERED, now).await?
        } else {
            false
        };
        if kept {
            let id = was.id.to_string();
            channels::tell_main(bosses, helper, Event::Answered, &id, text).await?;
            closed.push(work::handle(was.id));
        }
    }
    Ok(closed)
}

/// The asks `handles` names among the open ones of `c`'s family, by their
/// ids: an answer, said to the boss, when one is no ask of the person's. A
/// helper may name one it holds and closed too: its answer can come after it
/// marked it done ([`answered`]), and one told again names what it answered,
/// any other word on which is refused ([`none_answered`]).
pub(crate) async fn asks_named(
    store: &dyn BossStore,
    c: &Conversation,
    handles: &[String],
) -> std::result::Result<Vec<Uuid>, String> {
    if handles.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = store.items(c.root(), false).await.map_err(|_| {
        "Not told: your work list couldn't be read just now; try again.".to_string()
    })?;
    let marked = |i: &WorkItem| {
        is_helper(c) && i.held_by == c.holds() && i.state == ItemState::Done && asks::is_ask(i)
    };
    items.retain(|i| i.state.is_open() || marked(i));
    handles
        .iter()
        .map(|said| {
            let id = work::resolved(&items, said).map_err(|why| format!("Not told: {why}"))?;
            match items.iter().find(|i| i.id == id).is_some_and(asks::is_ask) {
                true => Ok(id),
                false => Err(format!(
                    "Not told: {said} is no message of the person's; ask names the handle given with their words."
                )),
            }
        })
        .collect()
}

/// Nothing when none of `answers`, the requests a helper's tell answers, that
/// it `named` was answered whole already ([`asks::answered_whole`]), nor, when
/// it named none and is no report of a `kind`, all of them were; else why it
/// is refused, naming each, so the person isn't answered twice. Not for the
/// same answer told again, which is known by [`answer_id`].
pub(crate) fn none_answered(
    named: &[Uuid],
    kind: Option<EventKind>,
    answers: &[WorkItem],
) -> std::result::Result<(), String> {
    let nothing_owed =
        named.is_empty() && kind.is_none() && answers.iter().all(asks::answered_whole);
    let already: Vec<String> = answers
        .iter()
        .filter(|a| asks::answered_whole(a) && (nothing_owed || named.contains(&a.id)))
        .map(|a| work::handle(a.id))
        .collect();
    match already.is_empty() {
        true => Ok(()),
        false => Err(format!(
            "Not told: the person has their answer to ask {} already; name only what this answers that they still wait on, if anything.",
            already.join(", ")
        )),
    }
}

/// Where in the person's DM they asked the asks `named`: a thread of it by
/// its id, or [`person::DM`]; none when it names none. Why a tell of them to
/// `place` is refused, said to the boss, when they were asked in different
/// places, or in another than that: it goes to one, so who asked elsewhere
/// would never hear their answer.
pub(crate) async fn asked_in(
    store: &dyn BossStore,
    named: &[Uuid],
    place: Option<&str>,
) -> std::result::Result<Option<String>, String> {
    let mut places = Vec::with_capacity(named.len());
    for id in named {
        let ask = store.item(*id).await.map_err(|_| {
            "Not told: their messages couldn't be read just now; try again.".to_string()
        })?;
        let thread = ask.as_ref().and_then(asks::thread);
        places.push(thread.unwrap_or_else(|| person::DM.to_string()));
    }
    let is_one = places.windows(2).all(|two| two[0] == two[1]);
    let elsewhere = place.filter(|place| places.first().is_some_and(|asked| asked != place));
    if is_one && elsewhere.is_none() {
        return Ok(places.pop());
    }
    let each: Vec<String> = named
        .iter()
        .zip(&places)
        .map(|(id, place)| format!("ask {} in {place}", work::handle(*id)))
        .collect();
    let each = each.join(", ");
    Err(match elsewhere.filter(|_| is_one) {
        Some(place) => format!(
            "Not told: they asked that elsewhere ({each}), and this goes to {place}: tell them where they asked it, leaving thread out."
        ),
        None => format!(
            "Not told: they asked those in different places ({each}), and this goes to one: tell them once for each place, naming what they asked there."
        ),
    })
}

/// Nothing when a tell of `c`'s said done in `place` closes at most one of
/// the person's messages; else why it is refused, naming each, so one
/// answer never closes another.
pub(crate) async fn one_answer(
    store: &dyn BossStore,
    c: &Conversation,
    place: &str,
) -> std::result::Result<(), String> {
    let open = asks::given_open(store, c, Some(place)).await.map_err(|_| {
        "Not told: their messages couldn't be read just now; try again.".to_string()
    })?;
    match open.as_slice() {
        [] | [_] => Ok(()),
        many => Err(format!(
            "Not told: {} of their messages are open in this turn (ask {}): name the one this answers with ask, or each it answers, so one answer never closes another.",
            many.len(),
            many.iter()
                .map(|a| work::handle(a.id))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

#[cfg(test)]
mod tests;
