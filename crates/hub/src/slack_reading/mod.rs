//! Reading a person's Slack as them, with the token their sign-in kept
//! ([`crate::desk_connections::slack`]). What they let agents read in each
//! workspace ([`rules`]) is all a read gives. Slack's text comes back
//! fenced as outside content, and each message read is kept
//! ([`store::Quote`]) for Desk to draw as a card in the conversation. A
//! method Slack limited in a workspace waits on every replica. Posting for
//! the person goes through drafts they send ([`sending`], [`post`]).

mod answers;
pub mod api;
pub mod bots;
mod desk_send;
mod draft_tool;
mod drafts;
mod post;
mod routes;
pub mod rules;
pub mod sending;
pub mod store;
pub(crate) mod tell;
mod tools;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use tracing::warn;
use workforce_agent::security::external_content::wrap_external_content;
use workforce_common::settings::WorkforceConfig;
use workforce_skills::adapters::slack::formatting::{collect_ref_ids, finalize_inbound_text};
use workforce_skills::adapters::slack::inbound::compose_message_text;
use workforce_skills::adapters::slack::surface::{message_match_from_json, user_summary_from_json};

use crate::desk_connections::slack::Workspace;
use api::{Failed, HttpSlack, SlackApi, DEFAULT_WAIT};
use rules::{is_channel_id, readable, Place, Read, Reading};
use store::{PgSlackRules, Quote};

pub use answers::{Answer, Answered};
pub use desk_send::drafting;
pub use routes::routes;

/// Gives `service`'s agent the reads of its person's Slack, and drafting
/// posts for them.
pub fn register(service: &crate::serve::AgentService) {
    tools::register(service);
    draft_tool::register(service);
}

/// How long a person's name, as Slack gave it, is used before it is asked
/// again.
const NAMES_LAST: Duration = Duration::from_secs(3600);
/// The most names one read asks Slack for: the rest show as Slack's ids.
const NAMES_A_READ: usize = 30;
/// The most names kept for every workspace on the hub.
const NAMES_KEPT: usize = 10_000;
/// The most messages one read gives.
pub const MOST: u32 = 100;
/// How much of a message is kept for its card.
const QUOTED_CHARS: usize = 4000;
/// The longest Desk waits on a limit, whatever Slack asked.
const MOST_WAIT: Duration = Duration::from_secs(3600);

/// One Slack message as a read gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Said {
    pub channel_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// Who wrote it, by the name Slack shows.
    pub user_name: String,
    /// What it says, fenced as outside content; none when withheld.
    pub text: String,
    pub ts: String,
    /// It is in a direct message, or a group one.
    pub dm: bool,
    /// The people it mentions, by id.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_ts: Option<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub replies: i32,
    /// Where Slack shows it; none when withheld.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permalink: Option<String>,
    /// The line that shows it to the person as a card in the reply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card: Option<String>,
    /// The person's own message where agents may not read: only that they
    /// wrote there, when, and in which thread, never what, the channel's
    /// name or its link.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub withheld: bool,
}

fn is_zero(n: &i32) -> bool {
    *n == 0
}

/// What one read gave.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Page {
    pub messages: Vec<Said>,
    /// How many messages it found that agents may not read.
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub left_out: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

/// A search of one workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    pub query: String,
    pub count: u32,
    pub cursor: Option<String>,
    pub newest_first: bool,
    /// Whether each message it gives is kept for a card.
    pub cards: bool,
}

/// A read of a conversation, or of one thread in it (`thread`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    /// Its id, or the name of a channel the person chose (`#ops`).
    pub channel: String,
    pub thread: Option<String>,
    pub limit: u32,
    pub oldest: Option<String>,
    pub latest: Option<String>,
    pub cursor: Option<String>,
    pub cards: bool,
}

/// A message as Slack gave it, before its names are put in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Raw {
    channel: String,
    channel_name: Option<String>,
    direct: bool,
    user_id: Option<String>,
    username: Option<String>,
    text: String,
    ts: String,
    thread_ts: Option<String>,
    mentions: Vec<String>,
    replies: i32,
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

impl Raw {
    /// One of a search's matches.
    fn matched(v: &Value) -> Self {
        let m = message_match_from_json(v);
        let direct = m.dm || v["channel"]["is_mpim"].as_bool().unwrap_or(false);
        Self {
            channel: m.channel_id,
            channel_name: m.channel_name.filter(|_| !direct),
            direct,
            user_id: m.user_id,
            username: m.user_name,
            text: m.text,
            ts: m.ts,
            thread_ts: m.thread_ts,
            mentions: m.mentions,
            replies: 0,
        }
    }

    /// One message of conversation `channel`.
    fn of(v: &Value, channel: &str, channel_name: Option<&str>, direct: bool) -> Self {
        let text = compose_message_text(v);
        let mut mentions = HashSet::new();
        collect_ref_ids(&text, &mut mentions, &mut HashSet::new());
        let mut mentions: Vec<String> = mentions.into_iter().collect();
        mentions.sort();
        Self {
            channel: channel.to_string(),
            channel_name: channel_name.map(str::to_string),
            direct,
            user_id: str_of(v, "user"),
            username: str_of(v, "username").or_else(|| str_of(&v["bot_profile"], "name")),
            text,
            ts: str_of(v, "ts").unwrap_or_default(),
            thread_ts: str_of(v, "thread_ts"),
            mentions,
            replies: v["reply_count"]
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .unwrap_or(0),
        }
    }

    fn place(&self) -> Place<'_> {
        match self.direct {
            true => Place::Direct,
            false => Place::Channel(&self.channel),
        }
    }

    fn mentions(&self, user: &str) -> bool {
        self.mentions.iter().any(|m| m == user)
    }
}

/// Where Slack shows message `ts` of `channel`, in `thread` when it is a
/// reply in one.
fn permalink(ws: &Workspace, channel: &str, ts: &str, thread: Option<&str>) -> String {
    let base = ws
        .url
        .as_deref()
        .filter(|u| u.starts_with("https://"))
        .map(|u| u.trim_end_matches('/'));
    match base {
        Some(base) => {
            let at = format!("{base}/archives/{channel}/p{}", ts.replace('.', ""));
            match thread.filter(|t| *t != ts) {
                Some(thread) => format!("{at}?thread_ts={thread}&cid={channel}"),
                None => at,
            }
        }
        None => format!(
            "https://slack.com/app_redirect?team={}&channel={channel}",
            ws.team
        ),
    }
}

/// The line that shows message `id` as a card: by whom, and where.
fn card(id: uuid::Uuid, author: &str, place: &str) -> String {
    let label: String = format!("{author} in {place}")
        .chars()
        .filter(|c| !matches!(c, '[' | ']' | '{' | '}' | '\n'))
        .collect();
    format!("::slack[{label}]{{id={id}}}")
}

fn where_of(direct: bool, channel_name: Option<&str>) -> String {
    match (direct, channel_name) {
        (true, _) => "a direct message".to_string(),
        (false, Some(name)) => format!("#{name}"),
        (false, None) => "a channel".to_string(),
    }
}

/// The name Slack shows for a user.
fn name_of(user: &Value) -> Option<String> {
    let u = user_summary_from_json(user);
    u.display_name
        .or(u.real_name)
        .or_else(|| (!u.name.is_empty()).then_some(u.name))
}

pub struct Reader {
    api: Arc<dyn SlackApi>,
    store: Arc<PgSlackRules>,
    names: Mutex<HashMap<(String, String), (String, Instant)>>,
}

impl Reader {
    pub fn new(api: Arc<dyn SlackApi>, store: Arc<PgSlackRules>) -> Self {
        Self {
            api,
            store,
            names: Mutex::new(HashMap::new()),
        }
    }

    pub fn store(&self) -> &PgSlackRules {
        &self.store
    }

    /// Slack's `method` in `ws`, as the person; never while Slack asked
    /// Desk to wait with it there, on any replica.
    async fn call(
        &self,
        ws: &Workspace,
        method: &str,
        query: &[(&str, String)],
    ) -> Result<Value, Failed> {
        self.rested(
            ws,
            method,
            self.api.call(ws.token.expose_secret(), method, query),
        )
        .await
    }

    /// [`Reader::call`] for a write, with `body`.
    async fn post(&self, ws: &Workspace, method: &str, body: &Value) -> Result<Value, Failed> {
        self.rested(
            ws,
            method,
            self.api.post(ws.token.expose_secret(), method, body),
        )
        .await
    }

    /// `called`, Slack's `method` in `ws`, unless Slack asked Desk to wait
    /// with it there; a wait it asks for now is kept for every replica.
    async fn rested(
        &self,
        ws: &Workspace,
        method: &str,
        called: impl std::future::Future<Output = Result<Value, Failed>>,
    ) -> Result<Value, Failed> {
        let now = Utc::now();
        match self.store.resting(&ws.team, method, now).await {
            Ok(Some(until)) => {
                return Err(Failed::Limited(
                    (until - now).to_std().unwrap_or(DEFAULT_WAIT),
                ))
            }
            Ok(None) => {}
            Err(e) => warn!(error = %format!("{e:#}"), "Slack's waits couldn't be read"),
        }
        let called = called.await;
        if let Err(Failed::Limited(wait)) = &called {
            let until = now
                + chrono::Duration::from_std((*wait).min(MOST_WAIT))
                    .unwrap_or(chrono::Duration::zero());
            if let Err(e) = self.store.rest(&ws.team, method, until).await {
                warn!(error = %format!("{e:#}"), "a wait Slack asked for wasn't kept");
            }
        }
        called
    }

    /// What `person` lets agents read in `ws`.
    pub async fn reading(&self, person: &str, ws: &Workspace) -> Result<Reading, String> {
        self.store.reading(person, &ws.team).await.map_err(|e| {
            warn!(error = %format!("{e:#}"), "what a person lets agents read in Slack couldn't be read");
            format!(
                "Desk couldn't read what you let agents read in {}.",
                ws.name
            )
        })
    }

    /// The names Slack shows for users `ids` of `ws`, those it was asked
    /// for lately as it gave them then.
    async fn names(&self, ws: &Workspace, ids: HashSet<String>) -> HashMap<String, String> {
        let now = Instant::now();
        let (mut known, missing): (HashMap<String, String>, Vec<String>) = {
            let kept = self.names.lock();
            let mut known = HashMap::new();
            let mut missing = Vec::new();
            for id in ids {
                match kept.get(&(ws.team.clone(), id.clone())) {
                    Some((name, at)) if now.duration_since(*at) < NAMES_LAST => {
                        known.insert(id, name.clone());
                    }
                    _ => missing.push(id),
                }
            }
            (known, missing)
        };
        let mut asked = HashMap::new();
        for id in missing.into_iter().take(NAMES_A_READ) {
            match self.call(ws, "users.info", &[("user", id.clone())]).await {
                Ok(v) => {
                    if let Some(name) = name_of(&v["user"]) {
                        asked.insert(id, name);
                    }
                }
                Err(Failed::Limited(_)) => break,
                Err(_) => {}
            }
        }
        let mut kept = self.names.lock();
        if kept.len() > NAMES_KEPT {
            kept.retain(|_, (_, at)| now.duration_since(*at) < NAMES_LAST);
        }
        for (id, name) in &asked {
            kept.insert((ws.team.clone(), id.clone()), (name.clone(), now));
        }
        known.extend(asked);
        known
    }

    /// `raws`, each kept or withheld, with their names put in and, when
    /// `cards`, kept for the person's cards.
    async fn shaped(
        &self,
        person: &str,
        ws: &Workspace,
        rules: &Reading,
        raws: Vec<(Raw, bool)>,
        cards: bool,
        source: &str,
    ) -> Vec<Said> {
        let mut ids: HashSet<String> = HashSet::new();
        for (raw, _) in &raws {
            ids.extend(raw.user_id.iter().cloned());
            ids.extend(raw.mentions.iter().cloned());
        }
        let names = self.names(ws, ids).await;
        let channels: HashMap<String, String> = rules
            .channels
            .iter()
            .map(|c| (c.id.clone(), c.name.clone()))
            .chain(
                raws.iter()
                    .filter_map(|(r, _)| Some((r.channel.clone(), r.channel_name.clone()?))),
            )
            .collect();
        let channel_refs: HashMap<String, String> = channels
            .iter()
            .map(|(id, name)| (id.clone(), format!("#{name}")))
            .collect();
        let said: Vec<(Said, Option<Quote>)> = raws
            .into_iter()
            .map(|(raw, withheld)| {
                let author = raw
                    .user_id
                    .as_ref()
                    .and_then(|u| names.get(u).cloned())
                    .or(raw.username.clone())
                    .or(raw.user_id.clone())
                    .unwrap_or_else(|| "Someone".to_string());
                let channel_name = raw
                    .channel_name
                    .clone()
                    .or_else(|| channels.get(&raw.channel).cloned())
                    .filter(|_| !raw.direct && !withheld);
                let text = finalize_inbound_text(&raw.text, &names, &channel_refs);
                let link = permalink(ws, &raw.channel, &raw.ts, raw.thread_ts.as_deref());
                let quote = (cards && !withheld).then(|| Quote {
                    id: Quote::id_of(person, &ws.team, &raw.channel, &raw.ts),
                    team: ws.team.clone(),
                    channel: raw.channel.clone(),
                    ts: raw.ts.clone(),
                    channel_name: channel_name.clone(),
                    author: author.clone(),
                    body: text.chars().take(QUOTED_CHARS).collect(),
                    permalink: link.clone(),
                    direct: raw.direct,
                    mentions_me: raw.mentions(&ws.user_id),
                    replies: raw.replies,
                });
                let said = Said {
                    card: quote.as_ref().map(|q| {
                        card(
                            q.id,
                            &author,
                            &where_of(raw.direct, channel_name.as_deref()),
                        )
                    }),
                    channel_id: raw.channel,
                    channel_name,
                    user_id: raw.user_id,
                    user_name: author,
                    text: match withheld {
                        true => String::new(),
                        false => wrap_external_content(&text, source).wrapped_content,
                    },
                    ts: raw.ts,
                    dm: raw.direct,
                    mentions: match withheld {
                        true => Vec::new(),
                        false => raw.mentions,
                    },
                    thread_ts: raw.thread_ts,
                    replies: raw.replies,
                    permalink: (!withheld).then_some(link),
                    withheld,
                };
                (said, quote)
            })
            .collect();
        let quotes: Vec<Quote> = said.iter().filter_map(|(_, q)| q.clone()).collect();
        let kept = match self.store.keep_quotes(person, &quotes).await {
            Ok(()) => true,
            Err(e) => {
                warn!(error = %format!("{e:#}"), "Slack messages weren't kept for their cards");
                false
            }
        };
        said.into_iter()
            .map(|(said, _)| Said {
                card: said.card.filter(|_| kept),
                ..said
            })
            .collect()
    }

    /// The messages `search` finds in `ws` that agents may read, and the
    /// person's own elsewhere, withheld.
    pub async fn search(
        &self,
        person: &str,
        ws: &Workspace,
        search: &Search,
    ) -> Result<Page, String> {
        let rules = self.reading(person, ws).await?;
        let mut query = vec![
            ("query", search.query.clone()),
            ("count", search.count.clamp(1, MOST).to_string()),
            (
                "cursor",
                search.cursor.clone().unwrap_or_else(|| "*".into()),
            ),
        ];
        if search.newest_first {
            query.extend([("sort", "timestamp".into()), ("sort_dir", "desc".into())]);
        }
        let v = self
            .call(ws, "search.messages", &query)
            .await
            .map_err(|f| f.words(&ws.name))?;
        let mut left_out = 0;
        let raws: Vec<(Raw, bool)> = v["messages"]["matches"]
            .as_array()
            .into_iter()
            .flatten()
            .map(Raw::matched)
            .filter_map(|raw| {
                let read = Read::Message {
                    mentions_me: raw.mentions(&ws.user_id),
                };
                let readable = readable(&rules, &ws.name, raw.place(), read).is_ok();
                let mine = raw.user_id.as_deref() == Some(ws.user_id.as_str());
                match (readable, mine) {
                    (true, _) => Some((raw, false)),
                    (false, true) => Some((raw, true)),
                    (false, false) => {
                        left_out += 1;
                        None
                    }
                }
            })
            .collect();
        Ok(Page {
            messages: self
                .shaped(person, ws, &rules, raws, search.cards, "slack.search")
                .await,
            left_out,
            next_cursor: next_cursor(&v),
        })
    }

    /// The messages of a conversation in `ws`, or of one thread in it, when
    /// agents may read it there.
    pub async fn conversation(
        &self,
        person: &str,
        ws: &Workspace,
        read: &Conversation,
    ) -> Result<Page, String> {
        let rules = self.reading(person, ws).await?;
        let channel = self.channel_of(ws, &rules, &read.channel)?;
        let direct = self.direct(ws, &rules, &channel).await?;
        let place = match direct {
            true => Place::Direct,
            false => Place::Channel(&channel),
        };
        readable(&rules, &ws.name, place, Read::Conversation)?;
        let mut query = vec![
            ("channel", channel.clone()),
            ("limit", read.limit.clamp(1, MOST).to_string()),
        ];
        query.extend(read.thread.clone().map(|ts| ("ts", ts)));
        query.extend(read.oldest.clone().map(|ts| ("oldest", ts)));
        query.extend(read.latest.clone().map(|ts| ("latest", ts)));
        query.extend(read.cursor.clone().map(|c| ("cursor", c)));
        let (method, source) = match read.thread {
            Some(_) => ("conversations.replies", "slack.thread"),
            None => ("conversations.history", "slack.history"),
        };
        let v = self
            .call(ws, method, &query)
            .await
            .map_err(|f| f.words(&ws.name))?;
        let named = rules
            .channels
            .iter()
            .find(|c| c.id == channel)
            .map(|c| c.name.as_str());
        let raws: Vec<(Raw, bool)> = v["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| Raw::of(m, &channel, named, direct))
            .filter(|r| !r.ts.is_empty())
            .map(|r| (r, false))
            .collect();
        Ok(Page {
            messages: self
                .shaped(person, ws, &rules, raws, read.cards, source)
                .await,
            left_out: 0,
            next_cursor: next_cursor(&v),
        })
    }

    /// The conversation `channel` names: its id, or a chosen channel's name.
    fn channel_of(&self, ws: &Workspace, rules: &Reading, channel: &str) -> Result<String, String> {
        let channel = channel.trim();
        match channel.strip_prefix('#') {
            Some(name) => rules
                .channels
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(name))
                .map(|c| c.id.clone())
                .ok_or_else(|| {
                    format!(
                        "#{name} isn't one of the channels you let agents read in {}. You can add it in Settings → Connections → Slack.",
                        ws.name
                    )
                }),
            None if is_channel_id(channel) || is_dm_id(channel) => Ok(channel.to_string()),
            None => Err(format!(
                "{channel} isn't a Slack conversation: give its id (from a search) or a channel's #name."
            )),
        }
    }

    /// Whether conversation `channel` is a direct message, or a group one.
    async fn direct(&self, ws: &Workspace, rules: &Reading, channel: &str) -> Result<bool, String> {
        if is_dm_id(channel) {
            return Ok(true);
        }
        if rules.chose(channel) || !rules.dms {
            return Ok(false);
        }
        let v = self
            .call(
                ws,
                "conversations.info",
                &[("channel", channel.to_string())],
            )
            .await
            .map_err(|f| f.words(&ws.name))?;
        Ok(v["channel"]["is_im"].as_bool().unwrap_or(false)
            || v["channel"]["is_mpim"].as_bool().unwrap_or(false))
    }

    /// The channels the person is in in `ws`, a page at a time, for them to
    /// choose from.
    pub async fn channels(
        &self,
        ws: &Workspace,
        cursor: Option<String>,
    ) -> Result<(Vec<Joined>, Option<String>), String> {
        let mut query = vec![
            ("types", "public_channel,private_channel".to_string()),
            ("exclude_archived", "true".to_string()),
            ("limit", "200".to_string()),
        ];
        query.extend(cursor.map(|c| ("cursor", c)));
        let v = self
            .call(ws, "users.conversations", &query)
            .await
            .map_err(|f| f.words(&ws.name))?;
        let joined = v["channels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                Some(Joined {
                    id: str_of(c, "id").filter(|id| is_channel_id(id))?,
                    name: str_of(c, "name")?,
                    private: c["is_private"].as_bool().unwrap_or(false),
                })
            })
            .collect();
        Ok((joined, next_cursor(&v)))
    }
}

/// A channel the person is in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Joined {
    pub id: String,
    pub name: String,
    pub private: bool,
}

/// Whether `id` is shaped like a direct message's (`D0123ABCD`).
fn is_dm_id(id: &str) -> bool {
    (3..=24).contains(&id.len())
        && id.starts_with('D')
        && id
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

fn next_cursor(v: &Value) -> Option<String> {
    v["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_string)
}

static INSTALLED: OnceLock<Arc<Reader>> = OnceLock::new();

/// The hub's Slack reader, once [`install`] opened it.
pub fn installed() -> Option<Arc<Reader>> {
    INSTALLED.get().cloned()
}

/// Opens Slack reading once when the hub has Postgres.
pub async fn install(config: &WorkforceConfig) {
    static OPENED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    OPENED
        .get_or_init(|| async {
            let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) else {
                return;
            };
            match PgSlackRules::new(pg).await {
                Ok(store) => {
                    let _ = INSTALLED.set(Arc::new(Reader::new(
                        Arc::new(HttpSlack::live()),
                        Arc::new(store),
                    )));
                }
                Err(e) => warn!(
                    error = %format!("{e:#}"),
                    "Slack reading unavailable; agents don't read Slack on this hub"
                ),
            }
        })
        .await;
}

/// `person` signed out of `team` everywhere: what they let agents read
/// there, and the messages kept for their cards, go.
pub async fn signed_out(person: &str, team: &str) {
    let Some(reader) = installed() else { return };
    if let Err(e) = reader.store.forget_team(person, team).await {
        warn!(error = %format!("{e:#}"), "a Slack workspace's reading wasn't removed after sign-out");
    }
}

/// A workspace for tests: `team`, its person `user`, at `url`.
#[cfg(test)]
pub(crate) fn workspace(team: &str, name: &str, user: &str) -> Workspace {
    Workspace {
        connection: format!("all~~{}", name.to_lowercase()),
        team: team.into(),
        name: name.into(),
        user: user.to_lowercase(),
        user_id: user.into(),
        url: Some(format!("https://{}.slack.com/", name.to_lowercase())),
        token: workforce_common::secret::Secret::new(format!("xoxp-{team}")),
        sends: true,
    }
}

#[cfg(test)]
mod tests;
