//! A boss's conversation had in Slack too (DW-868 §9.4): a thread in its
//! person's Slack DM with the boss's agent, bound to the conversation while
//! the boss runs it and the person asked for Slack (`[oversight] updates`'s
//! `also_to` names `slack`).
//!
//! - **One thread per conversation**, kept in the boss store: one replica
//!   claims its opening and posts its first message, and every other waits
//!   for it.
//! - **The person's words there are `person` notices**, as in their Desk DM
//!   ([`person::spoke`]), keyed by Slack's own ids, so a retry of Slack's or
//!   another replica keeps them once. An edit is given as their newer words,
//!   a delete as their taking a message back. Only the person's own Slack
//!   account, in their own DM with the agent, is heard there.
//! - **What the boss tells the person, and its cards, are posted there too**,
//!   made plain and safe first: no secret, no tool output, and no mention,
//!   broadcast or link markup. Its working notes never are.
//! - **A card is answered there as on Desk's buttons**, but only with answers
//!   that go to the boss as the person's words: whatever the hub would apply
//!   itself is answered in Desk.
//! - **Once the boss no longer runs it, or the person no longer asks for
//!   Slack**, the thread is let go and told so once, and what is written
//!   there is the DM's again.

use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono_tz::Tz;
use futures::future::BoxFuture;
use futures::FutureExt;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::channels::desk::{DeskMark, DeskSpeaker};
use workforce_common::channels::{ChannelHint, OutboundMessage};
use workforce_common::session::SessionAttachment;
use workforce_desk::crew::{clip, Crew, ItemRefused};
use workforce_desk::open_item::{OpenItem, OpenKind};
use workforce_desk::update_cadence::{self, Roundup, SectionKey};
use workforce_desk::update_write::capitalised;

use super::person::{self, Via, Words};
use super::store::{BossStore, Conversation, NewNotice, NoticeKind, SlackThread};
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
const DELETED: &str = "The person deleted a message they had sent you in Slack: don't act on it unless they say it again.";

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
/// files, in the order they were attached, and what was said in place of
/// each that couldn't be fetched.
#[derive(Debug, Default)]
pub(crate) struct Fetched {
    pub files: Vec<SessionAttachment>,
    pub missed: Vec<String>,
}

/// The files the person attached to a message in Slack: fetched only once
/// it is given to a boss's conversation.
pub(crate) trait Attached: Send + Sync {
    fn is_empty(&self) -> bool;
    /// Them, as Slack's turns take them in.
    fn fetch(&self) -> BoxFuture<'static, Fetched>;
}

impl std::fmt::Debug for dyn Attached + '_ {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attached")
            .field("empty", &self.is_empty())
            .finish()
    }
}

/// What the person did in a Slack DM thread.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Change<'a> {
    /// Wrote `text`, its secrets as markers, with `files`.
    Wrote {
        text: &'a str,
        files: &'a dyn Attached,
    },
    /// Changed a message of theirs to `text`, its secrets redacted, in the
    /// edit Slack gave the ts `at`.
    Edited { text: &'a str, at: &'a str },
    /// Deleted a message of theirs.
    Deleted,
}

/// Something the person did in a Slack DM thread: in which, by whom, to
/// which message.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Heard<'a> {
    pub workspace: &'a str,
    pub channel: &'a str,
    pub thread: &'a str,
    /// The message's own ts.
    pub ts: &'a str,
    /// Who did it, as Slack says.
    pub user: &'a str,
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
        let detail = plain(&clip(&detail, DETAIL_SHOWN));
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

/// Gives what the person did in a boss's Slack thread to its conversation:
/// `None` when the thread isn't one now, so it is the DM's as before, else
/// what they are answered in the thread when it wasn't kept. What waits on
/// files, or behind what does, is given apart from Slack's events, and its
/// answer said in the thread ([`Given::later`]): a hub stopping meanwhile
/// drops it, as it does a turn of Slack's running then.
pub(crate) async fn heard(service: &Arc<AgentService>, h: Heard<'_>) -> Option<Result<(), String>> {
    let crew = crate::desk_crew::for_service(service)?;
    let bosses = crew.bosses()?.clone();
    let store = bosses.store.as_ref();
    let t = store
        .slack_thread_at(h.workspace, h.channel, h.thread)
        .await
        .inspect_err(|e| {
            tracing::warn!(error = %format!("{e:#}"), "a Slack thread wasn't looked up as a boss's: what was said there is the DM's");
        })
        .ok()??;
    let c = store
        .conversation(t.conversation)
        .await
        .inspect_err(|e| {
            tracing::warn!(conversation = %t.conversation, error = %format!("{e:#}"), "a boss's Slack thread's conversation wasn't read: what was said there is the DM's");
        })
        .ok()??;
    // The thread is one this hub opened in the person's DM, and Slack says
    // it is their account as linked now that spoke in it.
    let person = service.resolve_platform_user_id(&c.key.person);
    if c.key.agent != service.agent_id.as_str() || person.is_empty() || h.user != person {
        return None;
    }
    if in_slack(&crew, &c).is_none() {
        let_go(service, store, &t).await;
        return None;
    }
    let id = format!("{}:{}:{}", h.workspace, h.channel, h.ts);
    let done = match h.change {
        Change::Wrote { text, files } => {
            if crate::commands::command_of(text, !files.is_empty()).is_some() {
                return None;
            }
            Done::Wrote {
                id,
                text: text.to_string(),
                fetching: (!files.is_empty()).then(|| files.fetch()),
            }
        }
        Change::Edited { text, at } => Done::Edited {
            id: format!("{id}:edited:{at}"),
            text: text.to_string(),
        },
        Change::Deleted => Done::Deleted { id },
    };
    let given = Given {
        service: Arc::clone(service),
        crew,
        bosses,
        c,
        t,
    };
    let conversation = given.c.id;
    Some(match done.fetches() || waiting(conversation) {
        true => {
            in_line(conversation, Box::pin(given.later(done)));
            Ok(())
        }
        false => given.now(done).await,
    })
}

/// What the person did in a boss's Slack thread, to be given to its
/// conversation.
enum Done {
    /// Wrote `text`, its message `id`, with the files `fetching` fetches.
    Wrote {
        id: String,
        text: String,
        fetching: Option<BoxFuture<'static, Fetched>>,
    },
    Edited {
        id: String,
        text: String,
    },
    Deleted {
        id: String,
    },
}

impl Done {
    /// Whether giving it waits on its files.
    fn fetches(&self) -> bool {
        matches!(
            self,
            Self::Wrote {
                fetching: Some(_),
                ..
            }
        )
    }
}

/// The conversation a boss's Slack thread `t` is had in, which what the
/// person does there is given to.
struct Given {
    service: Arc<AgentService>,
    crew: Arc<CrewHub>,
    bosses: Bosses,
    c: Conversation,
    t: SlackThread,
}

impl Given {
    /// Gives `done`: else what the person is answered with.
    async fn now(&self, done: Done) -> Result<(), String> {
        match done {
            Done::Wrote { id, text, fetching } => self.wrote(id, &text, fetching).await,
            Done::Edited { id, text } => self.spoke(words(id, &text, true)).await,
            Done::Deleted { id } => self.told(&format!("{id}:deleted"), DELETED).await,
        }
    }

    /// [`Given::now`], apart from Slack's events, which fetching a large
    /// file would hold up: telling the person in the thread when it wasn't
    /// kept, ran too long or failed.
    async fn later(self, done: Done) {
        let conversation = self.c.id;
        let given = AssertUnwindSafe(self.now(done)).catch_unwind();
        let why = match tokio::time::timeout(LINE_WITHIN, given).await {
            Ok(Ok(Ok(()))) => return,
            Ok(Ok(Err(why))) => why,
            Ok(Err(_)) => {
                tracing::error!(%conversation, "giving what the person did in a boss's Slack thread panicked");
                person::UNKEPT.to_string()
            }
            Err(_) => {
                tracing::error!(%conversation, "giving what the person did in a boss's Slack thread took too long");
                person::UNKEPT.to_string()
            }
        };
        if let Err(e) = send(&self.service, &self.t, &why, Vec::new()).await {
            tracing::warn!(%conversation, error = %e, "what a boss's Slack thread didn't keep wasn't said there");
        }
    }

    /// Gives the person's message `id`, `text` with the files `fetching`
    /// fetches, kept by reference as a Desk upload is, and what the hub
    /// says of those the boss can't see, once however often Slack sends it.
    /// Sent again, it is given with the files its row kept.
    async fn wrote(
        &self,
        id: String,
        text: &str,
        fetching: Option<BoxFuture<'static, Fetched>>,
    ) -> Result<(), String> {
        let sessions = &self.service.sessions;
        let fetched = match fetching {
            Some(fetching) => match person::kept(sessions.as_ref(), &self.c, &id) {
                Some(files) => Fetched {
                    files,
                    missed: Vec::new(),
                },
                None => fetching.await,
            },
            None => Fetched::default(),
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
        let unseen = (!unseen.is_empty()).then(|| person::unseen(&unseen.join("\n")));
        if text.trim().is_empty() && files.is_empty() && unseen.is_none() {
            return Ok(());
        }
        let said = words(id, text, false);
        self.spoke(Words {
            files: &files,
            mark: DeskMark {
                files: shown,
                ..said.mark
            },
            unseen,
            ..said
        })
        .await
    }

    async fn spoke(&self, words: Words<'_>) -> Result<(), String> {
        let sessions = self.service.sessions.as_ref();
        person::spoke(Some(&*self.crew), &self.bosses, sessions, &self.c, words).await
    }

    /// Tells the conversation `text`, the hub's of what the person did in
    /// Slack, keyed `key` so it is told once.
    async fn told(&self, key: &str, text: &str) -> Result<(), String> {
        let notice = NewNotice {
            conversation: self.c.id,
            kind: NoticeKind::Person,
            source: Via::Slack.source().into(),
            about: None,
            dedupe: Via::Slack.dedupe(key),
            text: text.into(),
            at: chrono::Utc::now(),
        };
        match self.bosses.store.record(&notice).await {
            Ok(Some(_)) => {
                self.bosses.bus.kick(self.c.id).await;
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e) => {
                tracing::warn!(conversation = %self.c.id, error = %format!("{e:#}"), "what the person did in Slack wasn't kept for their boss");
                Err(person::UNKEPT.into())
            }
        }
    }
}

/// The longest one thing the person did in a boss's Slack thread is given
/// to reach its conversation, its files' download included, before they
/// are told it wasn't kept and what they did next goes ahead of it.
const LINE_WITHIN: Duration = Duration::from_secs(10 * 60);

/// What is still to be given to one conversation from its Slack thread.
type Line = VecDeque<BoxFuture<'static, ()>>;

/// What is still to be given to each conversation from its Slack thread,
/// in the order the person did it: while one message waits on its files,
/// what they do next waits behind it. The order is this replica's: what
/// Slack hands another meanwhile is given there as it comes.
static LINES: LazyLock<parking_lot::Mutex<HashMap<Uuid, Line>>> = LazyLock::new(Default::default);

/// Whether anything waits to be given to `conversation`.
fn waiting(conversation: Uuid) -> bool {
    LINES.lock().contains_key(&conversation)
}

/// Gives `job` to `conversation` after whatever waits for it.
fn in_line(conversation: Uuid, job: BoxFuture<'static, ()>) {
    let mut lines = LINES.lock();
    match lines.get_mut(&conversation) {
        Some(line) => line.push_back(job),
        None => {
            lines.insert(conversation, VecDeque::from([job]));
            tokio::spawn(async move {
                while let Some(job) = next(conversation) {
                    if AssertUnwindSafe(job).catch_unwind().await.is_err() {
                        tracing::error!(%conversation, "answering in a boss's Slack thread panicked");
                    }
                }
            });
        }
    }
}

/// What `conversation` is given next, its line let go once none is left.
fn next(conversation: Uuid) -> Option<BoxFuture<'static, ()>> {
    let mut lines = LINES.lock();
    let job = lines.get_mut(&conversation)?.pop_front();
    if job.is_none() {
        lines.remove(&conversation);
    }
    job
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
    }
}

/// Lets `t` go, its boss no longer having its conversation in Slack: told
/// so once, in the thread, by whichever replica let it go.
async fn let_go(service: &AgentService, store: &dyn BossStore, t: &SlackThread) {
    match store.drop_slack_thread(t).await {
        Ok(true) => {
            if let Err(why) = send(service, t, LET_GO, Vec::new()).await {
                tracing::warn!(conversation = %t.conversation, why, "a Slack thread let go of wasn't told so");
            }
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
