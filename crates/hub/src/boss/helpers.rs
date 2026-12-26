//! Desk's helpers (DW-1231 §2): main, the person's front conversation,
//! answers at once and hands what takes longer to a helper, a child
//! conversation of its own for one of the person's asks. A helper is the
//! boss itself (its agent, tools, rules and memory) at work on that one
//! request beside main and the rest, durable as every child is: its inbox
//! and transcript are kept, any replica runs its turns, one at a time, in
//! a pool of slots of its own. It answers the person under their message,
//! and main hears it did without being woken.

mod tool;

use chrono_tz::Tz;
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{dm_thread_channel, DeskTarget};
use workforce_common::session::{Session, SessionStore};
use workforce_nats::chat::TurnControl;

use super::channels::{self, Event};
use super::notices::quoted_own;
use super::person::{self, Via};
use super::store::{
    BossStore, ChannelState, Conversation, ItemState, NewNotice, NoticeKind, NoticeState, PauseWhy,
    WorkItem,
};
use super::work::{self, asks};
use super::{Bosses, HELPERS};
use crate::conversation_seed::SeedScope;
use crate::serve::AgentService;

pub(crate) use tool::{HelperTool, NAME};

/// The feature a hub whose bosses have helpers offers Desk.
pub(crate) const FEATURE: &str = "boss.helpers";

/// The most characters of its ask's title a helper is named by.
const TITLE_SHOWN: usize = 60;

/// How a helper is named: by the request it answers.
pub(crate) fn name(ask: &WorkItem) -> String {
    format!("the helper on “{}”", work::clip(&ask.title, TITLE_SHOWN))
}

/// The row of main's DM the helper for `ask` hangs on, and whether it is
/// the person's own message there: words they wrote in the DM are its
/// row; words from elsewhere get one naming the request.
fn anchor_of(main: Uuid, ask: &WorkItem) -> (String, bool) {
    match asks::words_key(ask).and_then(Via::of_dedupe) {
        Some((Via::Desk, id)) => (person::row_id(main, id), true),
        _ => (
            Uuid::new_v5(&main, format!("helper:{}", ask.id).as_bytes()).to_string(),
            false,
        ),
    }
}

/// What a helper's session keeps as how many turns it had taken when it
/// was last started.
const STARTED_AT: &str = "boss_helper_started_at";

/// How many turns the helper of `session` had taken when it was last
/// started: what tells its answers apart from those of an earlier start,
/// on a request reopened since.
pub(crate) fn started_at(session: Option<&Session>) -> i64 {
    session
        .and_then(|s| s.metadata.get(STARTED_AT))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or_default()
}

/// Whether `c` is a helper.
pub(crate) fn is_helper(c: &Conversation) -> bool {
    c.child.as_ref().is_some_and(|k| k.helper)
}

/// The helper of `main`, a main conversation, for its open ask `ask`,
/// started when it has none and started again when it was closed: the
/// thread under the person's message, the ask handed to it, briefed with
/// the ask's words, `brief` (main's own words of what to do), main's
/// recent conversation, its work list and the person's words of the last
/// day, their times read in `tz`, and woken. Each step is idempotent, so a
/// replica that stops half way, or another racing it, makes one helper; one
/// already at work on `ask` is left to it, unbriefed again. The helper, and
/// whether it was briefed now.
pub(crate) async fn start(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
    ask: &WorkItem,
    brief: &str,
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
    let mut helper = store.ensure_helper(id, main, ask.id, &anchor).await?;
    if at_work(store, &helper, ask).await? {
        return Ok((helper, false));
    }
    super::conversation::mark(sessions, &session.id, &helper.key)?;
    if helper
        .child
        .as_ref()
        .is_some_and(|c| c.state != ChannelState::Open)
    {
        helper = store
            .set_channel_state(helper.id, ChannelState::Open)
            .await?
            .ok_or_else(|| eyre!("the helper {} is gone", helper.id))?;
    }
    store
        .resume(helper.id, &[PauseWhy::Stop, PauseWhy::Channels])
        .await?;
    if !own {
        super::dm::keep_once(
            sessions,
            main.id,
            &channels::anchor_row(&anchor, &helper, &name(ask)),
        )?;
    }
    store.hand(ask.id, helper.id).await?;
    sessions.merge_metadata(
        &session.id,
        serde_json::Map::from_iter([(STARTED_AT.to_string(), helper.turns.into())]),
        &[],
    )?;
    let brief = [
        Some(format!(
            "You are at work on ask {}, which the person wrote:\n{}",
            work::handle(ask.id),
            quoted_own(words_of(ask), "the person")
        )),
        (!brief.trim().is_empty())
            .then(|| format!("What main asks of you:\n{}", quoted_own(brief, "main"))),
        channels::said(sessions, main.id, None, SeedScope::Main)?,
        Some(super::runner::owed_again(store, main, None, tz).await?),
    ];
    channels::begun(
        bosses,
        &helper,
        &format!("helper:brief:{}", helper.turns),
        brief,
    )
    .await?;
    logged(main.id, &helper, ask, "helper started");
    Ok((helper, true))
}

/// Whether `helper` is open and at work on `ask` already: it holds it, and
/// has what it was given or is to be given.
async fn at_work(store: &dyn BossStore, helper: &Conversation, ask: &WorkItem) -> Result<bool> {
    if is_ended(helper) || ask.held_by != Some(helper.id) {
        return Ok(false);
    }
    let tally = store.tally(helper.id).await?;
    Ok(tally.pending + tally.given > 0)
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

/// Gives `helper` the words `text` of `main`'s running turn, and the ask
/// `ask` when it names one, to act on now: given to its running turn as a
/// follow-up, or to its next; once however often the same turn says them.
/// Whether it was told: not once it has ended, one that ended meanwhile
/// ended again.
pub(crate) async fn tell(
    bosses: &Bosses,
    main: &Conversation,
    helper: &Conversation,
    text: &str,
    ask: Option<&WorkItem>,
) -> Result<bool> {
    let store = bosses.store.as_ref();
    let now = store.conversation(helper.id).await?;
    if now.is_none_or(|h| is_ended(&h)) {
        return Ok(false);
    }
    if let Some(ask) = ask {
        if !store.hand(ask.id, helper.id).await? {
            return Ok(false);
        }
    }
    let words = match ask {
        Some(ask) => format!(
            "Main: {text}\nIt hands you ask {} too, which the person wrote:\n{}",
            work::handle(ask.id),
            quoted_own(words_of(ask), "the person")
        ),
        None => format!("Main: {text}"),
    };
    let said = Uuid::new_v5(&helper.id, words.as_bytes());
    let notice = NewNotice {
        conversation: helper.id,
        kind: NoticeKind::Handed,
        source: "boss".into(),
        about: Some(channels::about(main.id)),
        dedupe: format!("main:{}:{said}", main.latest_turn()),
        text: words,
        at: store.now().await?,
        digest: None,
    };
    let recorded = store.record(&notice).await?.is_some();
    match store.conversation(helper.id).await? {
        Some(now) if !is_ended(&now) => {
            if recorded {
                bosses.bus.kick(helper.id).await;
            }
            Ok(true)
        }
        Some(now) => ended(bosses, &now).await.map(|_| false),
        None => Ok(false),
    }
}

/// Stops `helper`, `service`'s, at once wherever its turn runs: ended
/// ([`ended`]), what it held handed back to main, open.
pub(crate) async fn stop(
    bosses: &Bosses,
    service: &AgentService,
    helper: &Conversation,
) -> Result<()> {
    let store = bosses.store.as_ref();
    store.pause(helper.id, PauseWhy::Stop, None).await?;
    crate::gateway::steer(
        service.nats().as_ref(),
        service,
        &helper.id.to_string(),
        TurnControl::Cancel,
    )
    .await;
    if let Some(ask) = ended(bosses, helper).await? {
        logged(helper.root(), helper, &ask, "helper stopped");
    }
    Ok(())
}

/// Hands back to main everything `helper` holds, its ask with it, as main
/// acts on them again: its ask.
async fn handed_back(store: &dyn BossStore, helper: &Conversation) -> Result<Option<WorkItem>> {
    for item in work::held(store, helper).await? {
        store.hand(item.id, helper.root()).await?;
    }
    match helper.child.as_ref().and_then(|c| c.helps()) {
        Some(ask) => store.item(ask).await,
        None => Ok(None),
    }
}

/// What an ended helper's notices not yet done are left as.
const ENDED: &str = "the helper ended";

/// Ends `helper`, archived first, so it takes no turn again until [`start`]
/// opens it and what comes for it meanwhile goes to main: the person's
/// words it has not answered told to main, what it held handed back to
/// main, open, and what else waits for it left done. Its ask. One woken
/// after it ended is ended again, so nothing is left waiting on it.
pub(crate) async fn ended(bosses: &Bosses, helper: &Conversation) -> Result<Option<WorkItem>> {
    let store = bosses.store.as_ref();
    store
        .set_channel_state(helper.id, ChannelState::Archived)
        .await?;
    for words in store
        .person_words(helper.id, helper.created_at)
        .await?
        .into_iter()
        .filter(|n| n.state != NoticeState::Done)
    {
        let (key, text) = (&words.notice.dedupe, &words.notice.text);
        channels::tell_main(bosses, helper, Event::Wrote, key, text).await?;
    }
    let ask = handed_back(store, helper).await?;
    store.hand_back(helper.id, ENDED).await?;
    Ok(ask)
}

/// `helper`, its ask `ask` closed: main told it answered, once, without
/// being woken, and the helper ended at once (its whole history is the
/// thread under the person's message) unless it goes on with another of
/// the person's requests or what waits for it.
pub(crate) async fn closed(bosses: &Bosses, helper: &Conversation, ask: &WorkItem) -> Result<()> {
    let store = bosses.store.as_ref();
    let more = work::held(store, helper)
        .await?
        .iter()
        .any(|i| asks::is_ask(i) && i.state.is_open());
    let tally = store.tally(helper.id).await?;
    if more || tally.pending + tally.given > 0 {
        return told_main(bosses, helper, ask).await;
    }
    finished(bosses, helper, ask).await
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
    ended(bosses, helper).await?;
    logged(helper.root(), helper, ask, "helper answered");
    Ok(())
}

/// `helper`, whose turn failed with `error`: ended as answered when its ask
/// is closed, else ended, its request main's again, and main woken to tell
/// the person and start it again if it should.
pub(crate) async fn failed(bosses: &Bosses, helper: &Conversation, error: &str) -> Result<()> {
    let store = bosses.store.as_ref();
    let own = match helper.child.as_ref().and_then(|c| c.helps()) {
        Some(ask) => store.item(ask).await?,
        None => None,
    };
    if let Some(answered) = own.filter(|a| !a.state.is_open()) {
        return finished(bosses, helper, &answered).await;
    }
    let ask = ended(bosses, helper).await?;
    let said = format!(
        "{error}. Its request is yours again: tell the person, and start a helper on it again with {NAME} start if it should go on."
    );
    channels::tell_main(bosses, helper, Event::Failing, &helper.latest_turn(), &said).await?;
    if let Some(ask) = ask {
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
/// those `named`, each its own; else its own, and said `done`, the one it
/// holds open. Those it closed already are among them, so a tell told
/// again by a turn its hub lost is known as the same answer. Why not, said
/// to the helper, when one named is no ask it holds, or it holds several
/// open and said done naming none, so one answer never closes another.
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
    Ok(held
        .into_iter()
        .filter(|a| match named {
            [] => Some(a.id) == own || (done && a.state.is_open()),
            named => named.contains(&a.id),
        })
        .collect())
}

/// The id of `helper`'s answer finishing `answers`, since it was last
/// started at `started` turns ([`started_at`]): the same however often it
/// is told, so one told again by a turn its hub lost is posted once.
pub(crate) fn answer_id(helper: Uuid, started: i64, answers: &[WorkItem]) -> String {
    let mut ids: Vec<String> = answers.iter().map(|a| a.id.to_string()).collect();
    ids.sort();
    Uuid::new_v5(
        &helper,
        format!("answer:{started}:{}", ids.join(",")).as_bytes(),
    )
    .to_string()
}

/// `helper`'s tell `text` to the person told, answering `answers`: kept as
/// replied to now, and those still open closed when it said it is `done`
/// with them, main told each it answered, once, without being woken: the
/// handles of those it closed.
pub(crate) async fn answered(
    bosses: &Bosses,
    helper: &Conversation,
    answers: &[WorkItem],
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
    let mut closed = Vec::new();
    for ask in answers
        .iter()
        .filter(|a| a.state.is_open() && asks::the_boss_holds(a))
    {
        asks::close(store, ask.clone(), ANSWERED, now).await?;
        channels::tell_main(bosses, helper, Event::Answered, &ask.id.to_string(), text).await?;
        closed.push(work::handle(ask.id));
    }
    Ok(closed)
}

/// The asks `handles` names among those of `c`'s family, by their ids: an
/// answer, said to the boss, when one is no ask of the person's.
pub(crate) async fn asks_named(
    store: &dyn BossStore,
    c: &Conversation,
    handles: &[String],
) -> std::result::Result<Vec<Uuid>, String> {
    if handles.is_empty() {
        return Ok(Vec::new());
    }
    let items = store.items(c.root(), true).await.map_err(|_| {
        "Not told: your work list couldn't be read just now; try again.".to_string()
    })?;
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

/// What shows an ask done that a helper answered.
const ANSWERED: &str = "Your helper told the person it was done.";

#[cfg(test)]
mod tests;
