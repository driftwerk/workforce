//! A boss's conversation had in Slack too (DW-868 §9.4): a thread in its
//! person's Slack DM with the boss's agent, bound to the conversation while
//! the boss runs it and the person asked for Slack (`[oversight] updates`'s
//! `also_to` names `slack`).
//!
//! - **One thread per conversation**, kept in the boss store: one replica
//!   claims its opening and posts its first message, and every other waits
//!   for it.
//! - **The person's words there are `person` notices**, as in their Desk DM
//!   ([`person::spoke_after`]), keyed by Slack's own ids, so a retry of Slack's or
//!   another replica keeps them once. An edit is given as their newer words,
//!   a delete as their taking a message back. Only the person's own Slack
//!   account, in their own DM with the agent, is heard there.
//! - **What they do there is kept before it is given**, in the
//!   conversation's line in the boss store, and given in the order they did
//!   it by one replica at a time ([`Held`]): while a message waits on its
//!   files, what they do next waits behind it, and what a replica that
//!   stopped was giving, another gives.
//! - **What the boss tells the person, and its cards, are posted there too**,
//!   made plain and safe first: no secret, no tool output, and no mention,
//!   broadcast or link markup. Its working notes never are.
//! - **A card is answered there as on Desk's buttons**, but only with answers
//!   that go to the boss as the person's words: whatever the hub would apply
//!   itself is answered in Desk.
//! - **Once the boss no longer runs it, or the person no longer asks for
//!   Slack**, the thread is let go and told so once, and what is written
//!   there is the DM's again.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use chrono_tz::Tz;
use futures::future::BoxFuture;
use futures::FutureExt;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::channels::desk::{DeskMark, DeskSpeaker};
use workforce_common::channels::{ts_instant, ChannelHint, OutboundMessage, SharedFile};
use workforce_common::session::SessionAttachment;
use workforce_desk::attachments::MAX_PER_MESSAGE;
use workforce_desk::crew::{clip, Crew, ItemRefused, REWORDED};
use workforce_desk::open_item::{OpenItem, OpenKind};
use workforce_desk::questions;
use workforce_desk::update_cadence::{self, Roundup, SectionKey};
use workforce_desk::update_write::capitalised;

use super::person::{self, Via, Waited, Words};
use super::store::{
    BossStore, Conversation, NewNotice, NewSlackLine, NoticeKind, SlackDone, SlackLine,
    SlackThread, CLOSING_LINE,
};
use super::{conversation, Bosses};
use crate::desk_crew::{goes_to_boss, CrewHub};
use crate::serve::AgentService;

/// How long a replica's claim on opening a thread holds before another may
/// take it over.
const CLAIM_LAPSES: chrono::Duration = chrono::Duration::seconds(30);
/// How long Slack is given to answer each call, and another replica to open
/// the thread: a slow or rate-limited Slack holds no post longer.
const SLACK_WITHIN: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(10)
};
/// How often a thread another replica opens is looked at again.
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// What a card's answer buttons' action ids begin with.
pub const CARD_ACTION: &str = "boss_card:";

/// The most of a card's detail a post shows, within Slack's 3,000 a block.
const DETAIL_SHOWN: usize = 2_000;
/// The most of a roundup's headline its header shows, within Slack's 150.
const HEADER_SHOWN: usize = 140;
/// The most of one line of a roundup a post shows.
const LINE_SHOWN: usize = 400;
/// The most a section of a roundup's post holds, within Slack's 3,000.
const SECTION_SHOWN: usize = 2_900;
/// The most of an answer a button shows, within Slack's 75.
const OPTION_SHOWN: usize = 70;

const NOT_LINKED: &str = "the person's Slack account isn't linked on this hub";
const NO_DM: &str = "the agent can't open a Slack DM with the person";
const NO_WORKSPACE: &str = "the agent's Slack workspace can't be told";
const UNSENT: &str = "Slack didn't take the thread's first message";
const UNTAKEN: &str = "Slack didn't take it";
const OPENING: &str = "its thread is still being opened";
const UNREAD: &str = "its thread couldn't be read just now";
const LET_GO: &str = "This thread is no longer our Desk conversation: I no longer post here, and what you write here is our ordinary Slack chat again.";
const IN_DESK: &str = "Answer that one in Desk: it changes what I may do, which Slack can't.";
const NOT_YOURS: &str = "This card isn't yours to answer.";
const NOT_HERE: &str = "This card is no longer answered here: answer it in Desk.";
const ANSWERED: &str = "That was answered already.";
/// What a card's button pressed while its boss isn't serving is answered
/// with.
pub(crate) const NOT_SERVING: &str =
    "Your boss isn't serving just now, so nothing was answered: answer it in Desk.";
pub(crate) const DELETED: &str = "The person deleted a message they had sent you in Slack: don't act on it unless they say it again.";

/// What a boss says to its person in Slack.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Post<'a> {
    /// In its own words.
    Text(&'a str),
    /// A card, with the answers it may be given there.
    Card(&'a OpenItem),
    /// A roundup, under its headline, its times in `tz`.
    Roundup {
        headline: &'a str,
        roundup: &'a Roundup,
        tz: Tz,
    },
}

/// What fetching the files of the person's message in Slack came to: the
/// files, in the order they were attached, and what is said in place of
/// each that couldn't be fetched.
struct Fetched {
    files: Vec<SessionAttachment>,
    missed: Vec<String>,
}

/// What the person did in a Slack DM thread.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Change<'a> {
    /// Wrote `text`, its secrets as markers, with `files`.
    Wrote {
        text: &'a str,
        files: &'a [SharedFile],
    },
    /// Changed a message of theirs to `text`, its secrets redacted, in the
    /// edit Slack gave the ts `at`.
    Edited { text: &'a str, at: &'a str },
    /// Deleted a message of theirs, in the event Slack gave the ts `at`.
    Deleted { at: &'a str },
}

/// A thread of a Slack DM, and who did something in it, as Slack says.
#[derive(Debug, Clone, Copy)]
pub(crate) struct At<'a> {
    pub workspace: &'a str,
    pub channel: &'a str,
    pub thread: &'a str,
    pub user: &'a str,
}

/// Something the person did in a Slack DM thread, to which message.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Heard<'a> {
    pub at: At<'a>,
    /// The message's own ts.
    pub ts: &'a str,
    pub change: Change<'a>,
}

/// A press of one of a card's buttons in a Slack DM thread.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pressed<'a> {
    pub workspace: &'a str,
    pub channel: &'a str,
    pub thread: Option<&'a str>,
    pub user: &'a str,
    pub value: Option<&'a str>,
}

/// What a press of a card's button came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answered {
    /// Given to the boss: what the card reads as now.
    Given(String),
    /// Not given: why, for the one who pressed it alone.
    Refused(String),
}

/// The boss of `c`, while it runs `c` and its person asked to have it in
/// Slack.
fn in_slack(crew: &CrewHub, c: &Conversation) -> Option<Arc<AgentService>> {
    conversation::running(crew, c)
        .filter(|(_, o)| o.updates.cadence.also_to.slack)
        .map(|(service, _)| service)
}

/// Posts `post` into the Slack thread of `c`, opening it first when it has
/// none: `None` when its person doesn't have their boss in Slack, else
/// whether it went, and why not in words.
pub(crate) async fn post(
    crew: &CrewHub,
    c: &Conversation,
    post: Post<'_>,
) -> Option<Result<(), String>> {
    let bosses = crew.bosses()?;
    let service = in_slack(crew, c)?;
    let posted = async {
        let thread = thread(&service, bosses.store.as_ref(), c).await?;
        let (text, blocks) = match post {
            Post::Text(text) => (plain(text), Vec::new()),
            Post::Card(item) => card(item, crew.acts_fully(&c.key.agent)),
            Post::Roundup {
                headline,
                roundup: r,
                tz,
            } => roundup(headline, r, tz),
        };
        send(&service, &thread, &text, blocks).await
    };
    Some(posted.await)
}

/// [`post`]s into the thread of the boss `agent`'s conversation with the
/// person whose Desk this hub's is.
pub(crate) async fn post_as(
    crew: &CrewHub,
    agent: &str,
    post: Post<'_>,
) -> Option<Result<(), String>> {
    let bosses = crew.bosses()?;
    let (service, o) = crew.overseer_named(agent)?;
    let key = conversation::key_of(crew, &service, &o)?;
    let c = bosses
        .store
        .find(&key)
        .await
        .inspect_err(|e| {
            tracing::warn!(agent, error = %format!("{e:#}"), "a boss's conversation wasn't read for its Slack thread");
        })
        .ok()??;
    self::post(crew, &c, post).await
}

/// What a post into a Slack thread that may not have gone says beside
/// `done`, what was done anyway: nothing when there is no thread to post
/// in, else where it went or why it didn't go there.
pub(crate) fn said_with(done: &str, slack: Option<Result<(), String>>) -> String {
    match slack {
        None => done.to_string(),
        Some(Ok(())) => format!("{done} It is in your Slack thread with them too."),
        Some(Err(why)) => format!("{done} It isn't in your Slack thread with them: {why}."),
    }
}

/// The link to `c`'s Slack thread, once one is open and `service`'s Slack
/// surface for its workspace knows how to link to it.
pub(crate) async fn permalink(
    service: &AgentService,
    store: &dyn BossStore,
    c: &Conversation,
) -> eyre::Result<Option<String>> {
    let Some(t) = store.slack_thread(c.id).await? else {
        return Ok(None);
    };
    let Some(ts) = t.ts.as_deref() else {
        return Ok(None);
    };
    let key = workforce_common::channels::SurfaceKey::workspace("slack", t.workspace.as_str());
    Ok(service
        .surface_registry
        .read()
        .await
        .get(&key)
        .and_then(|surface| surface.permalink(&t.channel, ts)))
}

/// `c`'s thread, opened: kept, or opened now, or once the replica opening
/// it has. One in a DM no longer its person's is let go unsaid and another
/// opened in theirs.
async fn thread(
    service: &AgentService,
    store: &dyn BossStore,
    c: &Conversation,
) -> Result<SlackThread, String> {
    let deadline = tokio::time::Instant::now() + SLACK_WITHIN;
    loop {
        let now = store.now().await.map_err(unread)?;
        match store.slack_thread(c.id).await.map_err(unread)? {
            Some(t) if t.ts.is_some() => {
                let key = key_of(&t);
                let owned = crate::boss_links::slack::thread_owned_by(service, &c.key.person, &key);
                match within(owned).await.flatten() {
                    Some(true) => return Ok(t),
                    Some(false) => {
                        store.drop_slack_thread(&t).await.map_err(unread)?;
                    }
                    None => return Err(NO_DM.into()),
                }
            }
            Some(t) if t.claimed_at >= now - CLAIM_LAPSES => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(OPENING.into());
                }
                tokio::time::sleep(LOOK_AGAIN).await;
            }
            _ => {
                if let Some(t) = open(service, store, c, now).await? {
                    return Ok(t);
                }
            }
        }
    }
}

/// Opens `c`'s thread in its person's DM with `service`'s agent, once this
/// replica claims its opening: `None` when another did first.
async fn open(
    service: &AgentService,
    store: &dyn BossStore,
    c: &Conversation,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<SlackThread>, String> {
    let user = service.resolve_platform_user_id(&c.key.person);
    if user.is_empty() {
        return Err(NOT_LINKED.into());
    }
    let registry = service.surface_registry.read().await;
    let (surface, dm) = within(registry.resolve_user_dm("slack", &user, ChannelHint::default()))
        .await
        .and_then(Result::ok)
        .ok_or(NO_DM)?;
    let workspace = registry
        .workspace_of("slack", &dm)
        .await
        .ok_or(NO_WORKSPACE)?;
    drop(registry);
    let first_line = first_line(service, store, c).await.map_err(unread)?;
    let Some(claimed_at) = store
        .claim_slack_thread(c.id, &workspace, &dm, now - CLAIM_LAPSES)
        .await
        .map_err(unread)?
    else {
        return Ok(None);
    };
    let claim = SlackThread {
        conversation: c.id,
        workspace,
        channel: dm,
        ts: None,
        claimed_at,
    };
    let first = OutboundMessage::text(&claim.channel, first_line);
    // A first message Slack refused is let go at once; one it was too slow
    // to answer may have gone, so its claim is left to lapse rather than
    // another sent straight after it.
    let ts = match within(surface.send_message(&first)).await {
        Some(Ok(sent)) => sent.message_id,
        Some(Err(_)) => {
            if let Err(e) = store.drop_slack_thread(&claim).await {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a Slack thread Slack didn't open wasn't let go");
            }
            return Err(UNSENT.into());
        }
        None => return Err(UNSENT.into()),
    };
    let opened = store
        .open_slack_thread(c.id, claimed_at, &ts)
        .await
        .map_err(unread)?;
    Ok(opened.then_some(SlackThread {
        ts: Some(ts),
        ..claim
    }))
}

/// The thread's first message: what it is. A channel's names its work and
/// ticket.
async fn first_line(
    service: &AgentService,
    store: &dyn BossStore,
    c: &Conversation,
) -> eyre::Result<String> {
    let plain = crate::boss_links::slack::slack_plain;
    let name = plain(&crate::desk_crew::name_of(service));
    let item = match c.child.as_ref().and_then(|c| c.item) {
        Some(item) => store.item(item).await?,
        None => None,
    };
    Ok(match (&c.child, item) {
        (None, _) => format!(
            "*{name} · Desk*\nThis thread is our Desk conversation: what you write here reaches me as it does in Desk, and what I tell you there I post here too."
        ),
        (Some(_), Some(work)) => {
            let ticket = work.ticket.map(|t| format!(" · {}", plain(&t))).unwrap_or_default();
            format!(
                "*{} · {name}*{ticket}\nThis thread is the channel for this work: what you write here reaches me there, and what I tell you there I post here too.",
                plain(&work.title)
            )
        }
        (Some(_), None) => format!(
            "*{name} · a thread of our Desk conversation*\nWhat you write here reaches me in that thread, and what I tell you there I post here too."
        ),
    })
}

/// What the Slack thread of a retired channel or thread says last
/// ([`CLOSING_LINE`]).
pub(crate) const CLOSING: &str = "This work moved to your main conversation with Desk.";

/// How many of the children owed [`CLOSING`] are read at once.
const CLOSING_PER_PAGE: usize = 50;

/// How long after a child is retired [`CLOSING`] is tried again when Slack
/// doesn't take it: a thread gone or a token revoked never will.
const CLOSING_TRIED_FOR: chrono::Duration = chrono::Duration::days(1);

/// Says [`CLOSING`] once in the Slack thread of each child retired with one
/// ([`BossStore::retire`]): owed again when Slack didn't take it, for
/// [`CLOSING_TRIED_FOR`]; let go when the thread is gone or its person no
/// longer has their boss in Slack; kept for later while their boss's config
/// isn't read yet. What the person writes there after it reaches main
/// ([`bound`]).
pub(crate) async fn close_retired(crew: &CrewHub, bosses: &Bosses) {
    let store = bosses.store.as_ref();
    let mut after = None;
    loop {
        let owed = match store.owed(CLOSING_LINE, after, CLOSING_PER_PAGE).await {
            Ok(owed) => owed,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the retired channels owed a last line in Slack couldn't be read");
                return;
            }
        };
        let Some(last) = owed.last().map(|c| c.id) else {
            return;
        };
        for c in &owed {
            if let Err(e) = closed(crew, store, c).await {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a retired channel's last line in Slack wasn't said: the next sweep tries again");
            }
        }
        after = Some(last);
    }
}

/// Says [`CLOSING`] in `c`'s Slack thread, as [`close_retired`] says.
async fn closed(crew: &CrewHub, store: &dyn BossStore, c: &Conversation) -> eyre::Result<()> {
    let service = match in_slack(crew, c) {
        Some(service) => Some(service),
        None if crew.oversight_read(&c.key.agent) => None,
        None => return Ok(()),
    };
    let thread = store.slack_thread(c.id).await?.filter(|t| t.ts.is_some());
    let tried_since = store.now().await? - CLOSING_TRIED_FOR;
    if !store.claim_owed(c.id, CLOSING_LINE).await? {
        return Ok(());
    }
    let (Some(service), Some(t)) = (service, thread) else {
        return Ok(());
    };
    if send(&service, &t, CLOSING, Vec::new()).await.is_ok() {
        return Ok(());
    }
    let retrying = c
        .child
        .as_ref()
        .and_then(|k| k.retired_at)
        .is_some_and(|at| at > tried_since);
    if retrying {
        store.owe_again(c.id, CLOSING_LINE).await?;
    }
    Ok(())
}

/// `t`'s session key, as Slack's dispatch keys a DM thread.
fn key_of(t: &SlackThread) -> String {
    crate::slack_manager::thread_session_key(
        &t.workspace,
        &t.channel,
        t.ts.as_deref().unwrap_or(""),
    )
}

/// Posts `text`, with `blocks` when there are any, into `t`.
async fn send(
    service: &AgentService,
    t: &SlackThread,
    text: &str,
    blocks: Vec<Value>,
) -> Result<(), String> {
    let key = key_of(t);
    let posted = crate::boss_links::slack::post_blocks_in_thread(service, &key, text, blocks);
    match within(posted).await {
        Some(Ok(())) => Ok(()),
        Some(Err(e)) => {
            tracing::warn!(conversation = %t.conversation, error = %e, "a boss's post wasn't taken by Slack");
            Err(UNTAKEN.into())
        }
        None => {
            tracing::warn!(conversation = %t.conversation, "Slack didn't answer a boss's post in time");
            Err(UNTAKEN.into())
        }
    }
}

/// Tells the person `text` in the Slack thread of `c`, which its boss no
/// longer runs, when it has one: their DM says it too, so one Slack doesn't
/// take is let go.
pub(crate) async fn told_left(
    service: &AgentService,
    store: &dyn BossStore,
    c: &Conversation,
    text: &str,
) {
    match store.slack_thread(c.id).await {
        // What Slack didn't take is warned of as it is sent.
        Ok(Some(thread)) => drop(send(service, &thread, &plain(text), Vec::new()).await),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's Slack thread couldn't be read: its person is told in their DM alone");
        }
    }
}

/// `call`'s answer, unless Slack takes longer than [`SLACK_WITHIN`].
async fn within<T>(call: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::time::timeout(SLACK_WITHIN, call).await.ok()
}

fn unread(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's Slack thread couldn't be read");
    UNREAD.into()
}

/// `text` safe to show in Slack: out of the fences outside content is kept
/// in, with no tool output, its secrets and their markers redacted, its
/// broadcasts defused, and no control character but a line's end.
fn safe(text: &str) -> String {
    let text = workforce_agent::security::external_content::unfenced(text);
    let text = crate::slack_manager::sanitize_outbound_logged(&text);
    crate::slack_blocks::card_text(&text)
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect()
}

/// `text` as Slack shows it plainly, lines kept: [`safe`], with `&`, `<`
/// and `>` escaped so no mention, link or channel markup in it works.
fn plain(text: &str) -> String {
    safe(text)
        .chars()
        .fold(String::with_capacity(text.len()), |mut out, c| {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                c => out.push(c),
            }
            out
        })
}

/// `item`, a boss's card, as a Slack post: its notification text and its
/// blocks. Its answers that go to the boss as the person's words are
/// buttons; any the hub would apply itself, or none at all, leave it to
/// Desk.
fn card(item: &OpenItem, full: bool) -> (String, Vec<Value>) {
    let lead = match item.kind {
        OpenKind::Todo => "For you",
        _ => "Needs you",
    };
    let headline = plain(&item.headline());
    let mut blocks = vec![json!({
        "type": "section",
        "text": { "type": "mrkdwn", "text": format!("*{lead}.* {headline}") },
    })];
    if let Some(detail) = item.detail() {
        // A form too long to show whole shows the questions that fit.
        let form = &item.layout.questions;
        let detail = match questions::listed(form).chars().count() > DETAIL_SHOWN {
            true => questions::listed_within(form, DETAIL_SHOWN),
            false => clip(&detail, DETAIL_SHOWN),
        };
        let detail = plain(&detail);
        blocks.push(json!({
            "type": "context",
            "elements": [{ "type": "mrkdwn", "text": detail }],
        }));
    }
    let options = item.offer(full).options;
    let buttons: Vec<Value> = options
        .iter()
        .filter(|o| goes_to_boss(item, o))
        .enumerate()
        .map(|(n, o)| {
            json!({
                "type": "button",
                "text": { "type": "plain_text", "text": clip(&safe(o), OPTION_SHOWN), "emoji": true },
                "action_id": format!("{CARD_ACTION}{n}"),
                "value": format!("{}:{}", item.id, answer_key(o)),
            })
        })
        .collect();
    let in_desk = match item.kind {
        OpenKind::Todo => Some("Mark it done in Desk."),
        _ if buttons.len() < options.len() || options.is_empty() => Some("Answer it in Desk."),
        _ => None,
    };
    if let Some(in_desk) = in_desk {
        blocks.push(json!({
            "type": "context",
            "elements": [{ "type": "mrkdwn", "text": in_desk }],
        }));
    }
    if !buttons.is_empty() {
        blocks.push(json!({ "type": "actions", "elements": buttons }));
    }
    (format!("{lead}: {headline}"), blocks)
}

/// A roundup under `headline` as a Slack post, its times in `tz`: its
/// headline, a section of plain bullets for each of its own, as many whole
/// ones as fit and the rest counted, what it left out as routine, and when
/// the next comes. Its cards follow it, each a post of its own with its
/// buttons.
fn roundup(headline: &str, r: &Roundup, tz: Tz) -> (String, Vec<Value>) {
    let header = Some(safe(headline))
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| r.plain_headline());
    let sections = r.sections.iter().map(|s| {
        let title = format!("*{}*", plain(&s.title));
        let bullets: Vec<String> = s
            .lines
            .iter()
            .map(|l| update_cadence::line(l).replace("**", "*"))
            .map(|l| format!("• {}", plain(&clip(&l, LINE_SHOWN))))
            .collect();
        let room = SECTION_SHOWN - title.len();
        let shown: Vec<&str> = bullets
            .iter()
            .scan(0, |used, b| {
                *used += b.len() + 1;
                (*used <= room).then_some(b.as_str())
            })
            .collect();
        let more = (shown.len() < bullets.len())
            .then(|| format!("…and {} more in Desk", bullets.len() - shown.len()));
        let text = std::iter::once(title.as_str())
            .chain(shown)
            .chain(more.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        json!({ "type": "section", "text": { "type": "mrkdwn", "text": text } })
    });
    let context = |text: String| json!({ "type": "context", "elements": [{ "type": "mrkdwn", "text": text }] });
    let routine = (r.routine > 0).then(|| context(r.routine_said()));
    let footer = [
        r.next
            .map(|at| format!("next roundup {}", at.with_timezone(&tz).format("%H:%M"))),
        r.sections
            .iter()
            .any(|s| s.key == SectionKey::UpToYou)
            .then(|| "answer the cards in Desk or here".to_string()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    let footer = (!footer.is_empty()).then(|| context(capitalised(&footer)));
    let blocks = std::iter::once(json!({
        "type": "header",
        "text": { "type": "plain_text", "text": clip(&header, HEADER_SHOWN), "emoji": true },
    }))
    .chain(sections)
    .chain(routine)
    .chain(footer)
    .collect();
    (
        plain(&clip(&update_cadence::render(&header, r), DETAIL_SHOWN)),
        blocks,
    )
}

/// A boss's Slack thread, its conversation and who runs it: whose what is
/// done there is.
pub(crate) struct Bound {
    crew: Arc<CrewHub>,
    bosses: Bosses,
    c: Conversation,
    t: SlackThread,
}

/// The boss conversation of `agent`'s, on `crew`'s hub, that the thread `at`
/// is had in, when it is `at`'s own person's: `None` when it isn't, so what
/// is done there is the DM's, else what they are answered when that couldn't
/// be read. While the agent isn't live it is still its boss's, who the
/// person is on Slack read from `identities`.
pub(crate) async fn bound(
    crew: &Arc<CrewHub>,
    agent: &str,
    identities: Option<&Arc<dyn workforce_identity::store::IdentityStore>>,
    at: At<'_>,
) -> Option<Result<Bound, String>> {
    let bosses = crew.bosses()?.clone();
    let store = bosses.store.as_ref();
    let service = crew.service(agent);
    let read: eyre::Result<Option<(SlackThread, Conversation, String)>> = async {
        let t = store
            .slack_thread_at(at.workspace, at.channel, at.thread)
            .await?;
        let Some(t) = t else {
            return Ok(None);
        };
        let Some(c) = store.conversation(t.conversation).await? else {
            return Ok(None);
        };
        let main = c
            .child
            .as_ref()
            .filter(|k| !k.hears_the_person())
            .map(|k| k.parent);
        let c = match main {
            Some(main) => match store.conversation(main).await? {
                Some(main) => main,
                None => return Ok(None),
            },
            None => c,
        };
        let identities = service
            .as_ref()
            .and_then(|service| service.identity_store.read().clone())
            .or_else(|| identities.cloned());
        let person = crate::serve::read_platform_user_id(&c.key.person, identities)?;
        Ok(Some((t, c, person)))
    }
    .await;
    let (t, c, person) = match read {
        Ok(found) => found?,
        Err(e) => {
            // Only a boss has threads: any other agent's DM is as ever. One
            // that isn't live may be a boss.
            if service.is_some() {
                crew.overseer_named(agent)?;
            }
            tracing::warn!(error = %format!("{e:#}"), "whether a Slack thread is a boss's couldn't be read: its person is asked to say it again");
            return Some(Err(person::UNKEPT.into()));
        }
    };
    // The thread is one this hub opened in the person's DM, and Slack says
    // it is their account as linked now that spoke in it.
    if c.key.agent != agent || person.is_empty() || at.user != person {
        return None;
    }
    if let Some(service) = &service {
        // Read first: what is asked after it is then never of a config that
        // couldn't be.
        if crew.oversight_read(agent) && in_slack(crew, &c).is_none() {
            let_go(service, store, t).await;
            return None;
        }
    }
    let crew = Arc::clone(crew);
    Some(Ok(Bound { crew, bosses, c, t }))
}

/// Gives what the person did in a boss's Slack thread to its conversation:
/// `None` when the thread isn't one now, so it is the DM's as before, else
/// what they are answered when it wasn't kept.
#[cfg(test)]
pub(crate) async fn heard(service: &Arc<AgentService>, h: Heard<'_>) -> Option<Result<(), String>> {
    if let Change::Wrote { text, files } = h.change {
        if crate::commands::command_of(text, !files.is_empty()).is_some() {
            return None;
        }
    }
    let crew = crate::desk_crew::for_service(service)?;
    let agent = service.agent_id.as_str();
    let bound = match bound(&crew, agent, None, h.at).await? {
        Ok(bound) => bound,
        Err(why) => return Some(Err(why)),
    };
    if let Err(why) = bound.keep(h.ts, h.change).await {
        return Some(Err(why));
    }
    // Given by the time this returns, unless that waits on files.
    let Bound {
        crew, bosses, c, ..
    } = bound;
    if let Some(held) = Held::next(&crew, &bosses, c.id).await {
        let on_files = held.waits_on_files();
        let giving = tokio::spawn(async move {
            let then = held.give().await;
            give_on(crew, bosses, c.id, then).await;
        });
        if !on_files {
            giving.await.expect("given");
        }
    }
    Some(Ok(()))
}

/// How what the person did waits to be given.
pub(crate) struct Waits {
    /// Whether a replica is giving it.
    pub(crate) held: bool,
    /// How long the longest waiting has.
    pub(crate) waited: chrono::Duration,
}

impl Bound {
    /// Keeps `change`, done to the message `ts`, in the conversation's line,
    /// so no restart loses it, for [`Self::give`] to give: else what the
    /// person is answered with.
    pub(crate) async fn keep(&self, ts: &str, change: Change<'_>) -> Result<(), String> {
        let Self { bosses, c, t, .. } = self;
        let id = format!("{}:{}:{ts}", t.workspace, t.channel);
        let (key, at, done) = match change {
            Change::Wrote { text, files } if text.trim().is_empty() && files.is_empty() => {
                return Ok(())
            }
            Change::Wrote { text, files } => (
                id.clone(),
                ts,
                SlackDone::Wrote {
                    id,
                    text: text.to_string(),
                    files: files.to_vec(),
                },
            ),
            Change::Edited { text, at } => {
                let id = format!("{id}{EDITED}{at}");
                let text = text.to_string();
                (id.clone(), at, SlackDone::Edited { id, text })
            }
            Change::Deleted { at } => (deleted_key(&id), at, SlackDone::Deleted { id }),
        };
        let line = NewSlackLine {
            conversation: c.id,
            key,
            said_at: ts_instant(at).unwrap_or_else(chrono::Utc::now),
            workspace: t.workspace.clone(),
            channel: t.channel.clone(),
            thread: t.ts.clone().unwrap_or_default(),
            done,
        };
        if let Err(e) = bosses.store.put_line(&line).await {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "what the person did in a boss's Slack thread wasn't kept");
            return Err(person::UNKEPT.into());
        }
        Ok(())
    }

    /// The conversation had in the thread.
    pub(crate) fn conversation(&self) -> Uuid {
        self.c.id
    }

    /// Gives what waits in its line, unless another replica is.
    pub(crate) async fn give(self) {
        give_waiting(self.crew, self.bosses, self.c.id).await;
    }

    /// Whether the boss's agent is live here.
    pub(crate) fn is_live(&self) -> bool {
        self.crew.service(&self.c.key.agent).is_some()
    }

    /// How what is still in its line waits: `None` when nothing is.
    pub(crate) async fn waits(&self) -> eyre::Result<Option<Waits>> {
        let store = self.bosses.store.as_ref();
        let Some(waits) = store.line_waits(self.c.id).await? else {
            return Ok(None);
        };
        Ok(Some(Waits {
            held: waits.held,
            waited: store.now().await? - waits.since,
        }))
    }

    /// Waits until the boss's agent, which isn't live, is, while it is
    /// starting and for no longer than `within`: whether the wait is over,
    /// as it is too once this hub is stopping, which leaves what waits to
    /// another.
    pub(crate) async fn back(&self, within: Duration) -> bool {
        tokio::select! {
            () = self.crew.stopping().cancelled() => true,
            back = self.crew.once_serving(&self.c.key.agent, within) => back,
        }
    }
}

/// What the id of an edit of the person's message has after that one's,
/// before when it was made.
const EDITED: &str = ":edited:";
/// What the key of its deletion has after its id.
const GONE: &str = ":deleted";

/// The key a deletion of the person's message `id` is kept and told by.
fn deleted_key(id: &str) -> String {
    format!("{id}{GONE}")
}

/// The notice key of the person's message as they first sent it, by the key
/// of its notice or of an edit's or a deletion's of it, `dedupe`.
pub(crate) fn first_key(dedupe: &str) -> &str {
    dedupe
        .strip_suffix(GONE)
        .or_else(|| dedupe.rsplit_once(EDITED).map(|(first, _)| first))
        .unwrap_or(dedupe)
}

/// How long a replica's claim on a conversation's Slack line holds unless
/// renewed, and how often it is: what a replica that died was giving is
/// another's to give this long after.
const HELD_FOR: Duration = Duration::from_secs(60);
const RENEWED_EVERY: Duration = Duration::from_secs(20);
/// How long something waits in a Slack line before the sweep gives it.
pub(crate) const SWEPT_AFTER: chrono::Duration = chrono::Duration::seconds(10);
/// The longest one try at giving something runs, its files' download
/// included: past it the claim lapses and it is tried again.
const LINE_WITHIN: Duration = Duration::from_secs(10 * 60);
/// The longest a message's files are given to download.
const FILES_WITHIN: Duration = Duration::from_secs(5 * 60);
/// How often a message's files are fetched before it is given without them.
const FETCH_TRIES: i32 = 3;
/// How long a message's files wait for a replica that can reach Slack,
/// from when one first couldn't.
const REACHED_WITHIN: chrono::Duration = chrono::Duration::minutes(10);
/// How often, and for how long, giving something is tried before its person
/// is told it couldn't be.
const GIVE_TRIES: i32 = 6;
const GIVEN_WITHIN: chrono::Duration = chrono::Duration::hours(1);
/// How long the person is tried to be told something couldn't be given,
/// before what waits behind it goes ahead.
const TOLD_WITHIN: chrono::Duration = chrono::Duration::days(1);
/// How long after a try that failed the next is, times how many failed, and
/// the longest that gets.
const AGAIN_AFTER: Duration = Duration::from_secs(5);
const AGAIN_WITHIN: Duration = Duration::from_secs(60);
/// The most of the person's words quoted back to them.
const QUOTED: usize = 120;

/// Gives what waits in the Slack line of each conversation this hub's
/// bosses run and no replica is giving, once it has waited `waited`: what a
/// replica that stopped left, each in a task of its own, returned.
pub(crate) async fn sweep(
    crew: &Arc<CrewHub>,
    bosses: &Bosses,
    waited: chrono::Duration,
) -> Vec<tokio::task::JoinHandle<()>> {
    let store = bosses.store.as_ref();
    let waiting = async { store.lines_waiting(store.now().await? - waited).await };
    match waiting.await {
        Ok(waiting) => waiting
            .into_iter()
            .map(|c| tokio::spawn(give_waiting(Arc::clone(crew), bosses.clone(), c)))
            .collect(),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "what waits in bosses' Slack threads couldn't be read");
            Vec::new()
        }
    }
}

/// Gives what waits in `conversation`'s Slack line, oldest first, until
/// nothing does, or it is another replica's or a later sweep's to give.
async fn give_waiting(crew: Arc<CrewHub>, bosses: Bosses, conversation: Uuid) {
    give_on(crew, bosses, conversation, Then::Next).await;
}

/// [`give_waiting`], after a try that said what comes `then`.
async fn give_on(crew: Arc<CrewHub>, bosses: Bosses, conversation: Uuid, mut then: Then) {
    loop {
        match then {
            Then::Next => {}
            Then::Again(after) => tokio::select! {
                () = crew.stopping().cancelled() => return,
                () = tokio::time::sleep(after) => {}
            },
            Then::Leave => return,
        }
        let Some(held) = Held::next(&crew, &bosses, conversation).await else {
            return;
        };
        then = held.give().await;
    }
}

/// What comes after a try at giving what waits.
enum Then {
    /// What waits behind it.
    Next,
    /// It again, this long from now: it failed.
    Again(Duration),
    /// Nothing here: it is another replica's, or a later sweep's.
    Leave,
}

/// Who gives what waits in a conversation's Slack line, here.
enum Giver {
    /// Its boss, which runs it.
    Boss(Arc<AgentService>),
    /// Its agent, live here and no longer running it: its person is told.
    Left(Arc<AgentService>),
}

impl Giver {
    /// `None` while its agent isn't live here, as while it restarts, or
    /// whether it runs it can't be read: another replica's to give, or this
    /// one's once it can.
    fn of(crew: &CrewHub, c: &Conversation) -> Option<Self> {
        // Read first: a boss is then never taken to have left because its
        // config couldn't be.
        let read = crew.oversight_read(&c.key.agent);
        match conversation::running(crew, c) {
            Some((service, _)) => Some(Self::Boss(service)),
            None => crew.service(&c.key.agent).filter(|_| read).map(Self::Left),
        }
    }

    fn service(&self) -> &Arc<AgentService> {
        match self {
            Self::Boss(service) | Self::Left(service) => service,
        }
    }
}

/// What a try at giving something came to.
enum Came {
    /// Given, or its person told it wasn't.
    Given,
    /// Left as it was for another try: `unreached` when Slack couldn't be
    /// reached for its files.
    Left { unreached: bool },
    /// Another replica's by now.
    Lost,
}

/// Something the person did in a boss's Slack thread, claimed to be given
/// to its conversation. A shutdown waits until it is given or let go.
struct Held {
    crew: Arc<CrewHub>,
    bosses: Bosses,
    c: Conversation,
    giver: Giver,
    line: SlackLine,
    _settling: crate::shutdown::Settling,
}

impl Held {
    /// The oldest of what waits in `conversation`'s line, claimed: `None`
    /// when nothing does, when it isn't this hub's to give, or once this hub
    /// is stopping, which leaves it to another.
    async fn next(crew: &Arc<CrewHub>, bosses: &Bosses, conversation: Uuid) -> Option<Self> {
        if crew.stopping().is_cancelled() {
            return None;
        }
        let settling = crate::shutdown::Settling::begin();
        let store = bosses.store.as_ref();
        let claimed: eyre::Result<Option<(Conversation, Giver, SlackLine)>> = async {
            let Some(c) = store.conversation(conversation).await? else {
                return Ok(None);
            };
            let Some(giver) = Giver::of(crew, &c) else {
                return Ok(None);
            };
            let line = store
                .take_line(conversation, Uuid::new_v4(), HELD_FOR)
                .await?;
            Ok(line.map(|line| (c, giver, line)))
        }
        .await;
        let (c, giver, line) = claimed
            .inspect_err(|e| {
                tracing::warn!(%conversation, error = %format!("{e:#}"), "what waits in a boss's Slack thread wasn't claimed: it is tried again");
            })
            .ok()??;
        Some(Self {
            crew: Arc::clone(crew),
            bosses: bosses.clone(),
            c,
            giver,
            line,
            _settling: settling,
        })
    }

    fn store(&self) -> &dyn BossStore {
        self.bosses.store.as_ref()
    }

    /// Whether giving it waits on its files.
    #[cfg(test)]
    fn waits_on_files(&self) -> bool {
        matches!(&self.line.line.done, SlackDone::Wrote { files, .. } if !files.is_empty())
    }

    /// Gives it, its claim renewed meanwhile, and drops it from the line:
    /// what comes then. What failed stays, claimed until it is tried again,
    /// so nothing goes ahead of it.
    async fn give(self) -> Then {
        let conversation = self.c.id;
        let giving: BoxFuture<'_, _> = Box::pin(AssertUnwindSafe(self.given()).catch_unwind());
        let came = tokio::select! {
            came = tokio::time::timeout(LINE_WITHIN, giving) => came,
            () = self.lapsed() => Ok(Ok(Ok(Came::Lost))),
        };
        let (id, holder) = (self.line.id, self.line.holder);
        let then = match came {
            Ok(Ok(Ok(Came::Given))) => self.store().drop_line(id, holder).await.map(|_| Then::Next),
            Ok(Ok(Ok(Came::Left { unreached }))) => self
                .store()
                .leave_line(id, holder, unreached)
                .await
                .map(|_| Then::Leave),
            Ok(Ok(Ok(Came::Lost))) => {
                tracing::warn!(%conversation, "another replica gives what this one was giving a boss from Slack");
                Ok(Then::Leave)
            }
            Ok(Ok(Err(e))) => {
                tracing::warn!(%conversation, tries = self.line.tries, error = %format!("{e:#}"), "what the person did in a boss's Slack thread wasn't given: it is tried again");
                let tries = u32::try_from(self.line.tries).unwrap_or(1);
                let after = AGAIN_AFTER.saturating_mul(tries).min(AGAIN_WITHIN);
                self.store()
                    .renew_line(id, holder, after)
                    .await
                    .map(|held| {
                        if held {
                            Then::Again(after)
                        } else {
                            Then::Leave
                        }
                    })
            }
            Ok(Err(_)) => {
                tracing::error!(%conversation, tries = self.line.tries, "giving what the person did in a boss's Slack thread panicked");
                Ok(Then::Leave)
            }
            Err(_) => {
                tracing::error!(%conversation, tries = self.line.tries, "giving what the person did in a boss's Slack thread took too long");
                Ok(Then::Leave)
            }
        };
        then.unwrap_or_else(|e| {
            // Given again once the claim lapses, it is told once all the same.
            tracing::warn!(%conversation, error = %format!("{e:#}"), "a boss's Slack line wasn't brought up to date");
            Then::Leave
        })
    }

    /// Renews the claim until it is found to be held no more.
    async fn lapsed(&self) {
        loop {
            tokio::time::sleep(RENEWED_EVERY).await;
            let renewed = self
                .store()
                .renew_line(self.line.id, self.line.holder, HELD_FOR);
            match renewed.await {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => {
                    tracing::warn!(conversation = %self.c.id, error = %format!("{e:#}"), "a claim on a boss's Slack line wasn't renewed");
                }
            }
        }
    }

    async fn given(&self) -> eyre::Result<Came> {
        let service = match &self.giver {
            Giver::Boss(service) => service,
            // Its conversation has it: the line is done with it.
            Giver::Left(_) if self.recorded().await? => return Ok(Came::Given),
            Giver::Left(_) => {
                return self
                    .refused("Your boss no longer has this conversation, so this didn't reach it")
                    .await
            }
        };
        if self.line.tries > GIVE_TRIES
            && self.store().now().await? - self.line.taken_in_at > GIVEN_WITHIN
        {
            return self
                .refused("This couldn't be given to your boss, so send it again")
                .await;
        }
        match &self.line.line.done {
            SlackDone::Wrote { id, text, files } => self.wrote(service, id, text, files).await,
            SlackDone::Edited { id, text } => {
                self.spoke(service, words(id.clone(), text, true)).await
            }
            SlackDone::Deleted { id } => self.told(&deleted_key(id), DELETED).await,
        }
    }

    /// Whether its conversation has it, and it wasn't handed back there.
    async fn recorded(&self) -> eyre::Result<bool> {
        let key = Via::Slack.dedupe(&self.line.line.key);
        let given = self.store().noticed(self.c.id, &key).await?;
        Ok(given.is_some_and(|n| n.note.as_deref() != Some(conversation::HANDED_BACK)))
    }

    /// Tells the person, in the thread, `why` what they did wasn't given,
    /// quoting it: it stays unless Slack took that, or hasn't for
    /// [`TOLD_WITHIN`], as when the thread is gone.
    async fn refused(&self, why: &str) -> eyre::Result<Came> {
        let line = &self.line.line;
        let what = match &line.done {
            SlackDone::Wrote { text, files, .. } if text.trim().is_empty() => files
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            SlackDone::Wrote { text, .. } => text.clone(),
            SlackDone::Edited { text, .. } => format!("(edited) {text}"),
            SlackDone::Deleted { .. } => "(a message you deleted)".to_string(),
        };
        let thread = SlackThread {
            conversation: line.conversation,
            workspace: line.workspace.clone(),
            channel: line.channel.clone(),
            ts: Some(line.thread.clone()),
            claimed_at: self.line.taken_in_at,
        };
        let text = format!("{why}: “{}”", plain(&clip(&safe(&what), QUOTED)));
        if let Err(e) = send(self.giver.service(), &thread, &text, Vec::new()).await {
            let waited = self.store().now().await? - self.line.taken_in_at;
            eyre::ensure!(
                self.line.tries > GIVE_TRIES && waited > TOLD_WITHIN,
                "its person couldn't be told it wasn't given: {e}"
            );
            tracing::error!(conversation = %self.c.id, why, error = %e, "something the person did in a boss's Slack thread was dropped: neither its boss nor its person could be told");
            return Ok(Came::Given);
        }
        tracing::warn!(conversation = %self.c.id, why, "something the person did in a boss's Slack thread was told as not given");
        Ok(Came::Given)
    }

    /// Gives the person's message `id`, `text` with `files`, kept by
    /// reference as a Desk upload is, and what the hub says of those the
    /// boss can't see, once however often it is tried: with the files its
    /// row kept, and what was said of the others, when it has one already.
    async fn wrote(
        &self,
        service: &Arc<AgentService>,
        id: &str,
        text: &str,
        files: &[SharedFile],
    ) -> eyre::Result<Came> {
        if files.is_empty() {
            return self
                .spoke(service, words(id.to_string(), text, false))
                .await;
        }
        // One it couldn't fetch may have held what they said, too.
        let recorded = files
            .iter()
            .any(|file| crate::message_origin::is_recording(&file.mimetype));
        let sessions = &service.sessions;
        let kept =
            person::kept(sessions.as_ref(), &self.c, id).or_else(|| self.line.fetched.clone());
        let fetched = match kept {
            Some(files) => Fetched {
                files,
                missed: self.line.missed.clone().unwrap_or_default(),
            },
            None => match self.fetched(service, files).await? {
                Ok(fetched) => fetched,
                Err(left) => return Ok(left),
            },
        };
        let files = crate::desk_attachments::by_reference(
            &self.c.key.agent,
            &self.c.key.person,
            fetched.files,
        )
        .await;
        let (files, shown, unopened) = person::openable(sessions, &self.c, &files).await;
        let unseen: Vec<String> = fetched
            .missed
            .into_iter()
            .chain(person::not_opened(&unopened))
            .collect();
        // Kept before its row is, so a try after this one says it too, and
        // fetches nothing again unless a file is held inline.
        let by_reference = files.iter().all(|f| f.artifact_id.is_some());
        let still_held = self
            .store()
            .note_line(
                self.line.id,
                self.line.holder,
                &unseen,
                by_reference.then_some(files.as_slice()),
            )
            .await?;
        if !still_held {
            return Ok(Came::Lost);
        }
        let unseen = (!unseen.is_empty()).then(|| person::unseen(&unseen.join("\n")));
        if text.trim().is_empty() && files.is_empty() && unseen.is_none() {
            return Ok(Came::Given);
        }
        let said = words(id.to_string(), text, false);
        let origin = match recorded {
            true => Some(crate::message_origin::of_recording()),
            false => said.origin,
        };
        self.spoke(
            service,
            Words {
                files: &files,
                mark: DeskMark {
                    files: shown,
                    ..said.mark
                },
                unseen,
                origin,
                ..said
            },
        )
        .await
    }

    /// `files` fetched through the hub's Slack surface for their workspace,
    /// or how the try ends when they weren't: this hub is stopping, or it
    /// can't reach Slack yet.
    async fn fetched(
        &self,
        service: &AgentService,
        files: &[SharedFile],
    ) -> eyre::Result<Result<Fetched, Came>> {
        let none = |why: &str| Fetched {
            files: Vec::new(),
            missed: files.iter().map(|f| unfetched(&f.name, why)).collect(),
        };
        let key = workforce_common::channels::SurfaceKey::workspace(
            "slack",
            self.line.line.workspace.as_str(),
        );
        let surface = service.surface_registry.read().await.get(&key).cloned();
        let Some(surface) = surface else {
            let now = self.store().now().await?;
            let waited = self.line.unfetched_since.map(|since| now - since);
            return Ok(match waited.is_some_and(|w| w > REACHED_WITHIN) {
                true => Ok(none("no Slack workspace could fetch it")),
                false => Err(Came::Left { unreached: true }),
            });
        };
        let begun = self
            .store()
            .fetching_line(self.line.id, self.line.holder)
            .await?;
        match begun {
            None => return Ok(Err(Came::Lost)),
            Some(begun) if begun > FETCH_TRIES => {
                return Ok(Ok(none("it couldn't be taken in after several tries")));
            }
            Some(_) => {}
        }
        let (sent, over) = files.split_at(files.len().min(MAX_PER_MESSAGE));
        let (agent, person) = (&self.c.key.agent, &self.c.key.person);
        let fetching =
            futures::future::join_all(sent.iter().map(|f| surface.fetch_shared(f, agent, person)));
        let got = tokio::select! {
            biased;
            () = self.crew.stopping().cancelled() => {
                return Ok(Err(Came::Left { unreached: false }));
            }
            got = tokio::time::timeout(FILES_WITHIN, fetching) => got,
        };
        let Ok(got) = got else {
            return Ok(Ok(none("fetching it took too long")));
        };
        let mut fetched = Fetched {
            files: Vec::new(),
            missed: over
                .iter()
                .map(|f| {
                    let why = format!("a message carries at most {MAX_PER_MESSAGE} files");
                    unfetched(&f.name, &why)
                })
                .collect(),
        };
        for file in got {
            match file {
                Ok(file) => fetched.files.push(file),
                Err(why) => fetched.missed.push(why),
            }
        }
        Ok(Ok(fetched))
    }

    /// Gives the person's `words`, as their conversation stands now: they
    /// may have waited long enough for its Stop to have changed.
    async fn spoke(&self, service: &AgentService, words: Words<'_>) -> eyre::Result<Came> {
        let Some(c) = self.store().conversation(self.c.id).await? else {
            return Ok(Came::Lost);
        };
        let waited = Waited {
            since: Some(self.line.taken_in_at),
            again: self.line.tries > 1,
        };
        person::spoke_after(
            Some(&*self.crew),
            &self.bosses,
            service.sessions.as_ref(),
            &c,
            words,
            waited,
        )
        .await
        .map_err(|why| eyre::eyre!(why))?;
        Ok(Came::Given)
    }

    /// Tells the conversation `text`, the hub's of what the person did in
    /// Slack, keyed `key` so it is told once.
    async fn told(&self, key: &str, text: &str) -> eyre::Result<Came> {
        let notice = NewNotice {
            conversation: self.c.id,
            kind: NoticeKind::Person,
            source: Via::Slack.source().into(),
            about: None,
            dedupe: Via::Slack.dedupe(key),
            text: text.into(),
            at: chrono::Utc::now(),
            digest: None,
        };
        if self.store().record(&notice).await?.is_some() || self.line.tries > 1 {
            self.bosses.bus.kick(self.c.id).await;
        }
        Ok(Came::Given)
    }
}

/// What a boss is told of the person's file `name` that wasn't fetched,
/// and `why`.
fn unfetched(name: &str, why: &str) -> String {
    format!("The person attached {name:?} in Slack, but {why}: you have not seen it, so ask them to send it again.")
}

/// The person's `text` in Slack, Slack's `id` for it, as their DM shows it.
fn words(id: String, text: &str, edited: bool) -> Words<'_> {
    Words {
        id,
        text,
        shown: text,
        mark: DeskMark {
            speaker: Some(DeskSpeaker::Person),
            edited,
            ..DeskMark::default()
        },
        trust: None,
        via: Via::Slack,
        files: &[],
        unseen: None,
        spoken: false,
        origin: Some(crate::message_origin::of_slack(std::iter::empty())),
    }
}

/// Lets `t` go, its boss no longer having its conversation in Slack: told
/// so once, in the thread, by whichever replica let it go, apart from the
/// caller, whose next events never wait for Slack to take it.
async fn let_go(service: &Arc<AgentService>, store: &dyn BossStore, t: SlackThread) {
    match store.drop_slack_thread(&t).await {
        Ok(true) => {
            let service = Arc::clone(service);
            let settling = crate::shutdown::Settling::begin();
            tokio::spawn(async move {
                let _settling = settling;
                if let Err(why) = send(&service, &t, LET_GO, Vec::new()).await {
                    tracing::warn!(conversation = %t.conversation, why, "a Slack thread let go of wasn't told so");
                }
            });
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(conversation = %t.conversation, error = %format!("{e:#}"), "a Slack thread its boss no longer has wasn't let go");
        }
    }
}

/// Answers a boss's card as the person pressed it in its Slack thread, as
/// Desk's buttons do: only one of its answers that goes to the boss as their
/// words, from their own account, in the thread of a conversation its boss
/// has in Slack.
pub(crate) async fn pressed(service: &Arc<AgentService>, p: Pressed<'_>) -> Answered {
    let refused = |why: &str| Answered::Refused(why.into());
    let Some(crew) = crate::desk_crew::for_service(service) else {
        return refused(NOT_HERE);
    };
    let Some(bosses) = crew.bosses() else {
        return refused(NOT_HERE);
    };
    let store = bosses.store.as_ref();
    let bound = match p.thread {
        Some(thread) => store.slack_thread_at(p.workspace, p.channel, thread).await,
        None => Ok(None),
    };
    let c = match bound {
        Ok(Some(t)) => store.conversation(t.conversation).await,
        Ok(None) => return refused(NOT_HERE),
        Err(e) => Err(e),
    };
    let c = match c {
        Ok(Some(c)) if in_slack(&crew, &c).is_some() => c,
        Ok(_) => return refused(NOT_HERE),
        Err(e) => return refused(&unread(e)),
    };
    if service.resolve_platform_user_id(&c.key.person) != p.user {
        return refused(NOT_YOURS);
    }
    let Some((id, key)) = p.value.and_then(button_of) else {
        return refused(NOT_HERE);
    };
    let item = match crew.desk().store().open_item(id).await {
        Ok(Some(item)) if item.boss == c.key.agent => item,
        Ok(_) => return refused(NOT_HERE),
        Err(e) => return refused(&unread(e)),
    };
    let offered = item.offer(crew.acts_fully(&c.key.agent)).options;
    let Some(answer) = offered.iter().find(|o| answer_key(o) == key) else {
        return refused(NOT_HERE);
    };
    if !goes_to_boss(&item, answer) {
        return refused(IN_DESK);
    }
    match Crew::answer_item(crew.as_ref(), id, answer).await {
        Ok(_) => Answered::Given(format!(
            "*{}*\nYou answered: {}",
            plain(&item.headline()),
            plain(answer)
        )),
        Err(ItemRefused::Closed) => refused(ANSWERED),
        Err(ItemRefused::NotFound) => refused(NOT_HERE),
        Err(ItemRefused::Reworded) => Answered::Refused(REWORDED.into()),
        Err(ItemRefused::Cant(why)) => Answered::Refused(why),
    }
}

/// The card and the [`answer_key`] of its answer a button's `value` names.
fn button_of(value: &str) -> Option<(Uuid, &str)> {
    let (id, key) = value.split_once(':')?;
    Some((id.parse().ok()?, key)).filter(|_| !key.is_empty())
}

/// What a button names `answer` by: its very words, so a card whose answers
/// changed since it was posted is never answered with another.
pub(crate) fn answer_key(answer: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, answer.as_bytes())
        .simple()
        .to_string()
}

#[cfg(test)]
mod tests;
