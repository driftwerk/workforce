//! Slack messages that ask something of the person (DW-972 §5.6): their
//! DMs, the messages that mention them, and the channels they chose, in
//! each workspace they signed in to, read as them with `slack.search`, so
//! only what they let agents read ([`crate::slack_reading`]): what came
//! since the last read, newest first a few pages back, and the person's
//! own messages since their oldest open item. The reading reads each by
//! who wrote it, where, and its text; their reply in the DM or thread
//! settles its item.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::security::external_content::unfenced;
use workforce_desk::needs_you::{Found, How, NeedsFrom, NeedsKind, Offer, Scope, Settled};
use workforce_desk::open_item::OpenItem;

use super::{read_in_order, Collector, Looked, Looking, Stuck, Thing, Tools};
use crate::desk_crew::reading::Reading;

/// The most messages one page of a search gives.
const SEARCHED: u32 = 100;
/// The most pages a read searches back for what came since the last.
const PAGES: usize = 5;
/// How far back the first read looks.
const FIRST_LOOK: Duration = Duration::hours(24);
/// How far back a read searches at most, for the replies to old items.
const LONGEST_LOOK: Duration = Duration::days(14);
/// How much of a message the reading is given.
const READ_CHARS: usize = 300;

const OFFERS: &[Offer] = &[
    Offer {
        label: "Draft a reply",
        then: "Desk drafts a reply for you to read; nothing is posted without your yes.",
    },
    Offer {
        label: "I'll handle it myself",
        then: "Desk leaves it with you until you reply in Slack.",
    },
];

/// What a Slack item's key starts with.
const KEY: &str = "slack:";

pub(super) struct Slack;

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct Cursor {
    /// The newest message read up to in each workspace, by its team.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    workspaces: BTreeMap<String, String>,
    /// Where a read got to before Slack was read by workspace: one with no
    /// mark of its own reads on from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stuck: Option<Stuck>,
}

/// A workspace the person signed in to: its team, and who they are there.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Workspace {
    team: String,
    me: String,
}

/// The person's workspaces, as `slack.workspaces` gives them.
fn workspaces(output: &Value) -> Vec<Workspace> {
    output["workspaces"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some(Workspace {
                team: w["team"].as_str().filter(|t| !t.is_empty())?.to_string(),
                me: w["me_id"].as_str().filter(|m| !m.is_empty())?.to_string(),
            })
        })
        .collect()
}

/// One message the search found, as `slack.search` gives it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Message {
    channel_id: String,
    #[serde(default)]
    channel_name: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_name: Option<String>,
    #[serde(default)]
    text: String,
    ts: String,
    #[serde(default)]
    dm: bool,
    #[serde(default)]
    mentions: Vec<String>,
    #[serde(default)]
    thread_ts: Option<String>,
}

impl Message {
    /// The thread it belongs to: its own when it starts one.
    fn thread(&self) -> &str {
        self.thread_ts.as_deref().unwrap_or(&self.ts)
    }

    fn who(&self) -> &str {
        self.user_name
            .as_deref()
            .or(self.user_id.as_deref())
            .unwrap_or("Someone")
    }

    fn place(&self) -> String {
        match (self.dm, &self.channel_name) {
            (true, _) => "a DM".to_string(),
            (false, Some(name)) => format!("#{}", name.trim_start_matches('#')),
            (false, None) => "a channel".to_string(),
        }
    }

    fn by(&self, me: &str) -> bool {
        self.user_id.as_deref() == Some(me)
    }

    /// Whether it, the person's, answers the message at `ts` in `thread`
    /// of `channel`: after it, in its DM, or in its thread.
    fn answers(&self, channel: &str, thread: &str, ts: &str) -> bool {
        self.channel_id == channel
            && ts_key(&self.ts) > ts_key(ts)
            && (self.dm || self.thread() == thread)
    }
}

/// A Slack timestamp as it sorts: its seconds, then its fraction.
fn ts_key(ts: &str) -> (u64, u64) {
    let (secs, frac) = ts.split_once('.').unwrap_or((ts, "0"));
    (
        secs.parse().unwrap_or(0),
        format!("{frac:0<6}").parse().unwrap_or(0),
    )
}

/// The time a Slack timestamp names.
fn ts_at(ts: &str) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(i64::try_from(ts_key(ts).0).ok()?, 0)
}

fn key_of(m: &Message) -> String {
    format!("{KEY}{}:{}:{}", m.channel_id, m.thread(), m.ts)
}

/// A Slack item's message: its channel, its thread and its own time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Keyed {
    channel: String,
    thread: String,
    ts: String,
}

fn keyed(key: &str) -> Option<Keyed> {
    let mut parts = key.strip_prefix(KEY)?.split(':');
    let keyed = Keyed {
        channel: parts.next()?.to_string(),
        thread: parts.next()?.to_string(),
        ts: parts.next()?.to_string(),
    };
    parts.next().is_none().then_some(keyed)
}

/// Whether `m`, not the person's, is one the scope looks at: a DM, one
/// that mentions them, or one in a channel they chose; from whom they
/// named, when they named anyone.
fn wanted(m: &Message, me: &str, scope: &Scope) -> bool {
    let channel = m.channel_name.as_deref().map(|c| c.trim_start_matches('#'));
    let looked_at = (m.dm && scope.dms)
        || (scope.mentions && m.mentions.iter().any(|u| u == me))
        || channel.is_some_and(|c| {
            scope
                .channels
                .iter()
                .any(|s| s.trim().trim_start_matches('#').eq_ignore_ascii_case(c))
        });
    let from = |p: &String| {
        [m.user_name.as_deref(), m.user_id.as_deref()]
            .into_iter()
            .flatten()
            .any(|n| n.eq_ignore_ascii_case(p.trim().trim_start_matches('@')))
    };
    !m.by(me) && looked_at && (scope.people.is_empty() || scope.people.iter().any(from))
}

fn read_of(m: &Message) -> String {
    let text: String = m.text.chars().take(READ_CHARS).collect();
    format!("From: {}\nIn: {}\n\n{text}", m.who(), m.place())
}

fn found(m: &Message) -> Found {
    Found {
        key: key_of(m),
        kind: NeedsKind::Message,
        title: format!("{} in {}", m.who(), m.place()),
        what: format!(
            "{} wrote in {} (channel {}, message {}{}): {}",
            m.who(),
            m.place(),
            m.channel_id,
            m.ts,
            m.thread_ts
                .as_deref()
                .map_or(String::new(), |t| format!(", thread {t}")),
            m.text.trim()
        ),
        source: format!("Slack message from {}", m.who()),
        offers: OFFERS,
        session: None,
    }
}

/// The day a search starts after: the day before `earliest` (the first
/// read's, [`FIRST_LOOK`] ago, when none), no further back than
/// [`LONGEST_LOOK`].
fn after<'a>(earliest: impl Iterator<Item = &'a str>, now: DateTime<Utc>) -> NaiveDate {
    let earliest = earliest.filter_map(ts_at).min().unwrap_or(now - FIRST_LOOK);
    (earliest.max(now - LONGEST_LOOK) - Duration::days(1)).date_naive()
}

/// The messages of one page of a search, as the person reads them.
fn page_of(output: &Value) -> Result<Vec<Message>, String> {
    let mut messages: Vec<Message> = serde_json::from_value(output["matches"].clone())
        .map_err(|e| format!("slack.search gave matches that don't read: {e}"))?;
    for m in &mut messages {
        m.text = unfenced(&m.text);
    }
    Ok(messages)
}

/// The messages `query` finds in workspace `team`, newest first, at most
/// `pages` pages back, stopping at one no newer than `back_to`.
async fn search(
    tools: Tools<'_>,
    team: &str,
    query: &str,
    pages: usize,
    back_to: Option<(u64, u64)>,
) -> Result<Vec<Message>, String> {
    let mut found = Vec::new();
    let mut page: Option<String> = None;
    for _ in 0..pages {
        let output = tools
            .call(
                "slack.search",
                json!({
                    "query": query, "workspace": team, "count": SEARCHED, "newest_first": true,
                    "cursor": page, "cards": false
                }),
            )
            .await?;
        let messages = page_of(&output)?;
        let reached = back_to.is_some_and(|b| messages.iter().any(|m| ts_key(&m.ts) <= b));
        found.extend(messages);
        page = output["next_cursor"]
            .as_str()
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        if reached || page.is_none() {
            break;
        }
    }
    Ok(found)
}

/// What one workspace's read found since its mark (`from`; none read
/// before when it has none), with the person's own messages.
struct Inbox {
    workspace: Workspace,
    messages: Vec<Message>,
    from: (u64, u64),
    mark: Option<String>,
}

impl Inbox {
    async fn read(
        tools: Tools<'_>,
        workspace: Workspace,
        mark: Option<String>,
        open: &[(Uuid, Keyed)],
        now: DateTime<Utc>,
    ) -> Result<Self, String> {
        let first = (now - FIRST_LOOK).timestamp().max(0).unsigned_abs();
        let from = mark.as_deref().map_or((first, 0), ts_key);
        let since = after(mark.as_deref().into_iter(), now);
        let team = workspace.team.as_str();
        let mut messages =
            search(tools, team, &format!("after:{since}"), PAGES, Some(from)).await?;
        if !open.is_empty() {
            let since = after(open.iter().map(|(_, k)| k.ts.as_str()), now);
            let me = &workspace.me;
            let replies =
                search(tools, team, &format!("from:<@{me}> after:{since}"), 1, None).await?;
            messages.extend(replies.into_iter().filter(|r| r.by(me)));
        }
        messages.sort_by_key(|m| (ts_key(&m.ts), m.channel_id.clone()));
        messages.dedup_by(|a, b| a.channel_id == b.channel_id && a.ts == b.ts);
        Ok(Self {
            workspace,
            messages,
            from,
            mark,
        })
    }

    fn mine(&self) -> impl Iterator<Item = &Message> {
        self.messages.iter().filter(|m| m.by(&self.workspace.me))
    }

    /// What came since its mark that the scope looks at and the person
    /// hasn't answered.
    fn fresh(&self, scope: &Scope) -> Vec<&Message> {
        let me = &self.workspace.me;
        self.messages
            .iter()
            .filter(|m| {
                let at = ts_key(&m.ts);
                (at > self.from || (self.mark.is_none() && at >= self.from))
                    && wanted(m, me, scope)
                    && !self
                        .mine()
                        .any(|r| r.answers(&m.channel_id, m.thread(), &m.ts))
            })
            .collect()
    }

    /// The newest message not the person's, or its mark.
    fn reached(&self) -> Option<String> {
        self.messages
            .iter()
            .filter(|m| !m.by(&self.workspace.me))
            .map(|m| m.ts.clone())
            .chain(self.mark.clone())
            .max_by_key(|t| ts_key(t))
    }
}

#[async_trait]
impl Collector for Slack {
    fn source(&self) -> NeedsFrom {
        NeedsFrom::Slack
    }

    fn key(&self) -> &'static str {
        KEY
    }

    fn every(&self) -> Duration {
        Duration::minutes(5)
    }

    async fn look(&self, looking: Looking<'_>) -> Result<Looked, String> {
        let cursor: Cursor = serde_json::from_value(looking.cursor.clone()).unwrap_or_default();
        let open: Vec<(Uuid, Keyed)> = looking
            .open
            .iter()
            .filter_map(|i: &&OpenItem| keyed(&i.dedupe_key).map(|k| (i.id, k)))
            .collect();
        let signed_in = workspaces(&looking.tools.call("slack.workspaces", json!({})).await?);
        let mut inboxes = Vec::new();
        let mut failed = Vec::new();
        for workspace in signed_in.iter().cloned() {
            let mark = cursor
                .workspaces
                .get(&workspace.team)
                .cloned()
                .or_else(|| cursor.ts.clone());
            match Inbox::read(looking.tools, workspace, mark, &open, looking.now).await {
                Ok(inbox) => inboxes.push(inbox),
                Err(why) => failed.push(why),
            }
        }
        if inboxes.is_empty() && !failed.is_empty() {
            return Err(failed.join("; "));
        }
        let settled: Vec<Settled> = open
            .iter()
            .filter(|(_, k)| {
                inboxes
                    .iter()
                    .flat_map(Inbox::mine)
                    .any(|r| r.answers(&k.channel, &k.thread, &k.ts))
            })
            .map(|(item, _)| Settled {
                item: *item,
                how: How::Outside("you replied.".into()),
            })
            .collect();
        let scope = &looking.setting.scope;
        let fresh: Vec<(&str, &Message)> = inboxes
            .iter()
            .flat_map(|inbox| {
                inbox
                    .fresh(scope)
                    .into_iter()
                    .map(|m| (inbox.workspace.team.as_str(), m))
            })
            .collect();
        let things: Vec<Thing<&Message>> = fresh
            .iter()
            .map(|(_, m)| Thing {
                key: key_of(m),
                text: Some(read_of(m)),
                value: *m,
            })
            .collect();
        let read = read_in_order(
            looking.reads,
            Reading::Message,
            things,
            cursor.stuck.as_ref(),
        )
        .await;
        let mut marks = cursor.workspaces.clone();
        for inbox in &inboxes {
            let team = inbox.workspace.team.as_str();
            let unread = fresh.iter().skip(read.passed).any(|(t, _)| *t == team);
            let passed = fresh
                .iter()
                .take(read.passed)
                .filter(|(t, _)| *t == team)
                .map(|(_, m)| m.ts.clone())
                .next_back();
            let next = match unread {
                true => passed.or_else(|| inbox.mark.clone()),
                false => inbox.reached(),
            };
            if let Some(next) = next {
                marks.insert(team.to_string(), next);
            }
        }
        let legacy = cursor
            .ts
            .filter(|_| signed_in.iter().any(|w| !marks.contains_key(&w.team)));
        Ok(Looked {
            found: read.asks.into_iter().map(found).collect(),
            settled,
            cursor: serde_json::to_value(Cursor {
                workspaces: marks,
                ts: legacy,
                stuck: read.stuck,
            })
            .unwrap_or(Value::Null),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::fakes::{FakeReads, FakeTools};
    use super::super::Tools;
    use super::*;
    use workforce_desk::needs_you::{default_setting, SourceSetting};

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    /// A message `secs` before now.
    fn ts(secs: i64) -> String {
        format!("{}.000100", now().timestamp() - secs)
    }

    fn msg(user: &str, channel: &str, dm: bool, secs: i64, text: &str) -> Value {
        json!({
            "channel_id": channel, "channel_name": channel.to_lowercase(), "user_id": user,
            "user_name": user.to_lowercase(), "text": text, "ts": ts(secs), "dm": dm,
            "mentions": if text.contains("@me") { vec!["U_ME"] } else { vec![] }
        })
    }

    /// The person signed in to workspace `T1` as `U_ME`.
    fn signed_in() -> FakeTools {
        let t = FakeTools::default();
        t.says(
            "slack.workspaces",
            json!({}),
            Ok(json!({"workspaces": [{"workspace": "Acme", "team": "T1", "me_id": "U_ME"}]})),
        );
        t
    }

    fn tools(matches: Vec<Value>) -> FakeTools {
        let t = signed_in();
        t.says(
            "slack.search",
            json!({}),
            Ok(json!({"matches": matches, "me": "U_ME"})),
        );
        t
    }

    async fn look(
        tools: &FakeTools,
        reads: &FakeReads,
        setting: &SourceSetting,
        cursor: &Value,
        open: &[&OpenItem],
    ) -> Result<Looked, String> {
        Slack
            .look(Looking {
                setting,
                cursor,
                open,
                tools: Tools {
                    invoke: tools,
                    owner: "you",
                },
                reads,
                now: now(),
            })
            .await
    }

    #[tokio::test]
    async fn dms_and_mentions_that_ask_are_found_and_the_rest_left() {
        let t = tools(vec![
            msg("U_ANN", "D1", true, 600, "can you review my PR?"),
            msg("U_BO", "C1", false, 500, "@me which fix do you want?"),
            msg("U_CY", "C2", false, 400, "which fix do you want?"),
            msg("U_ME", "C3", false, 300, "can anyone help?"),
            msg("U_DI", "D2", true, 200, "thanks!"),
        ]);
        let reads = FakeReads::yes_to(&["review", "which fix"]);
        let setting = default_setting(NeedsFrom::Slack);
        let looked = look(&t, &reads, &setting, &Value::Null, &[]).await.unwrap();
        let titles: Vec<&str> = looked.found.iter().map(|f| f.title.as_str()).collect();
        assert_eq!(titles, ["u_ann in a DM", "u_bo in #c1"]);
        assert_eq!(looked.found[0].key, format!("{KEY}D1:{0}:{0}", ts(600)));
        assert_eq!(looked.found[0].kind, NeedsKind::Message);
        assert_eq!(
            reads.read.lock().unwrap().len(),
            3,
            "the channel nobody chose and the person's own aren't read"
        );
        assert_eq!(looked.cursor["workspaces"]["T1"], json!(ts(200)));
        let query = &t.called("slack.search")[0];
        assert_eq!(query["query"], json!("after:2026-12-21"));
        assert_eq!(
            (&query["workspace"], &query["newest_first"], &query["cards"]),
            (&json!("T1"), &json!(true), &json!(false))
        );

        let again = look(&t, &reads, &setting, &looked.cursor, &[])
            .await
            .unwrap();
        assert!(again.found.is_empty(), "nothing is found twice");
    }

    #[tokio::test]
    async fn the_scope_says_which_dms_mentions_channels_and_people() {
        let t = tools(vec![
            msg("U_ANN", "D1", true, 600, "can you review?"),
            msg("U_BO", "C1", false, 500, "@me can you review?"),
            msg("U_CY", "OPS", false, 400, "can you review?"),
        ]);
        let reads = FakeReads::yes_to(&["review"]);
        let found = |setting: SourceSetting| {
            let (t, reads) = (&t, &reads);
            async move {
                look(t, reads, &setting, &Value::Null, &[])
                    .await
                    .unwrap()
                    .found
                    .into_iter()
                    .map(|f| f.source)
                    .collect::<Vec<_>>()
            }
        };
        let mut s = default_setting(NeedsFrom::Slack);
        s.scope.dms = false;
        s.scope.channels = vec!["#ops".into()];
        assert_eq!(
            found(s.clone()).await,
            ["Slack message from u_bo", "Slack message from u_cy"]
        );
        s.scope.mentions = false;
        assert_eq!(found(s.clone()).await, ["Slack message from u_cy"]);
        s.scope.dms = true;
        s.scope.people = vec!["@U_ANN".into()];
        assert_eq!(found(s).await, ["Slack message from u_ann"]);
    }

    #[tokio::test]
    async fn the_person_s_reply_in_the_dm_or_thread_settles_its_item() {
        let mut in_thread = msg("U_ME", "C1", false, 100, "the second one");
        in_thread["thread_ts"] = json!(ts(500));
        let t = tools(vec![
            msg("U_ME", "D1", true, 120, "on it"),
            in_thread,
            msg("U_ME", "C2", false, 90, "unrelated"),
        ]);
        let mut items = [
            crate::desk_crew::plan_limit::tests::ask("x", &[]),
            crate::desk_crew::plan_limit::tests::ask("y", &[]),
            crate::desk_crew::plan_limit::tests::ask("z", &[]),
        ];
        items[0].dedupe_key = format!("{KEY}D1:{0}:{0}", ts(600));
        items[1].dedupe_key = format!("{KEY}C1:{0}:{0}", ts(500));
        items[2].dedupe_key = format!("{KEY}C2:{0}:{0}", ts(400));
        let open: Vec<&OpenItem> = items.iter().collect();
        let looked = look(
            &t,
            &FakeReads::default(),
            &default_setting(NeedsFrom::Slack),
            &json!({"workspaces": {"T1": ts(50)}}),
            &open,
        )
        .await
        .unwrap();
        let settled: Vec<Uuid> = looked.settled.iter().map(|s| s.item).collect();
        assert_eq!(
            settled,
            [items[0].id, items[1].id],
            "a top-level message elsewhere in a channel isn't a reply"
        );
        assert!(looked
            .settled
            .iter()
            .all(|s| s.how == How::Outside("you replied.".into())));
        let searched: Vec<Value> = t
            .called("slack.search")
            .iter()
            .map(|c| c["query"].clone())
            .collect();
        assert_eq!(
            searched,
            [
                json!("after:2026-12-22"),
                json!("from:<@U_ME> after:2026-12-22")
            ],
            "the person's replies are searched back to the oldest open item"
        );
    }

    #[tokio::test]
    async fn a_read_pages_back_to_where_the_last_one_stopped() {
        let t = signed_in();
        t.says(
            "slack.search",
            json!({}),
            Ok(json!({"matches": [msg("U_ANN", "D1", true, 100, "thanks")], "me": "U_ME", "next_cursor": "p2"})),
        );
        t.says(
            "slack.search",
            json!({"cursor": "p2"}),
            Ok(json!({"matches": [
                msg("U_BO", "D2", true, 900, "can you review?"),
                msg("U_CY", "D3", true, 1100, "can you review too?"),
            ], "next_cursor": "p3"})),
        );
        let looked = look(
            &t,
            &FakeReads::yes_to(&["review"]),
            &default_setting(NeedsFrom::Slack),
            &json!({"ts": ts(1000)}),
            &[],
        )
        .await
        .unwrap();
        let sources: Vec<&str> = looked.found.iter().map(|f| f.source.as_str()).collect();
        assert_eq!(
            sources,
            ["Slack message from u_bo"],
            "a read before workspaces reads on from where it got to"
        );
        let pages = t.called("slack.search");
        assert_eq!(
            pages.len(),
            2,
            "it stops at the page that reaches the last read"
        );
        assert_eq!(looked.cursor["workspaces"]["T1"], json!(ts(100)));
        assert_eq!(
            looked.cursor.get("ts"),
            None,
            "every workspace has its own mark"
        );
    }

    #[tokio::test]
    async fn a_message_already_answered_is_not_found() {
        let mut reply = msg("U_ME", "C1", false, 100, "done");
        reply["thread_ts"] = json!(ts(500));
        let t = tools(vec![
            msg("U_BO", "C1", false, 500, "@me can you review?"),
            reply,
        ]);
        let looked = look(
            &t,
            &FakeReads::yes_to(&["review"]),
            &default_setting(NeedsFrom::Slack),
            &Value::Null,
            &[],
        )
        .await
        .unwrap();
        assert!(looked.found.is_empty());
    }

    #[tokio::test]
    async fn without_a_sign_in_slack_fails_in_its_words() {
        let t = FakeTools::default();
        t.says(
            "slack.workspaces",
            json!({}),
            Err(
                "The person hasn't signed in to Slack. They can in Settings → Connections → Slack."
                    .into(),
            ),
        );
        let why = look(
            &t,
            &FakeReads::default(),
            &default_setting(NeedsFrom::Slack),
            &Value::Null,
            &[],
        )
        .await
        .unwrap_err();
        assert!(why.contains("Settings → Connections → Slack"), "{why}");
    }

    #[tokio::test]
    async fn each_workspace_is_read_on_from_its_own_mark_and_one_failing_leaves_the_rest() {
        let t = FakeTools::default();
        t.says(
            "slack.workspaces",
            json!({}),
            Ok(json!({"workspaces": [
                {"team": "T1", "me_id": "U_ME"},
                {"team": "T2", "me_id": "U_ME2"},
                {"team": "T3", "me_id": "U_ME3"},
            ]})),
        );
        t.says(
            "slack.search",
            json!({"workspace": "T1"}),
            Ok(json!({"matches": [msg("U_ANN", "D1", true, 300, "can you review?")]})),
        );
        let mut mention = msg("U_BO", "C9", false, 200, "which fix do you want?");
        mention["mentions"] = json!(["U_ME2"]);
        t.says(
            "slack.search",
            json!({"workspace": "T2"}),
            Ok(json!({"matches": [mention]})),
        );
        t.says(
            "slack.search",
            json!({"workspace": "T3"}),
            Err("Slack asked Desk to slow down in Harbor".into()),
        );
        let looked = look(
            &t,
            &FakeReads::yes_to(&["review", "which fix"]),
            &default_setting(NeedsFrom::Slack),
            &json!({"workspaces": {"T1": ts(1000), "T3": ts(900)}}),
            &[],
        )
        .await
        .unwrap();
        let sources: Vec<&str> = looked.found.iter().map(|f| f.source.as_str()).collect();
        assert_eq!(
            sources,
            ["Slack message from u_ann", "Slack message from u_bo"]
        );
        assert_eq!(
            looked.cursor["workspaces"],
            json!({"T1": ts(300), "T2": ts(200), "T3": ts(900)}),
            "the one that failed keeps its mark"
        );
        let searched: Vec<Value> = t
            .called("slack.search")
            .iter()
            .map(|c| c["workspace"].clone())
            .collect();
        assert_eq!(searched, [json!("T1"), json!("T2"), json!("T3")]);
    }

    #[test]
    fn a_slack_item_s_key_names_its_channel_thread_and_message() {
        assert_eq!(
            keyed("slack:C1:1700.01:1700.09"),
            Some(Keyed {
                channel: "C1".into(),
                thread: "1700.01".into(),
                ts: "1700.09".into()
            })
        );
        assert_eq!(keyed("slack:C1:1:2:3"), None);
        assert_eq!(ts_key("1700.000100"), ts_key("1700.0001"));
        assert!(ts_key("1700.1") > ts_key("1700.000100"));
    }
}
