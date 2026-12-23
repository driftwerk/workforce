//! Needs you reads the person's sources itself (DW-972 §5.1): their mail,
//! Slack, calendar and tickets, and the sessions they left. Each is a
//! [`Collector`], read by one replica at a time when its turn comes,
//! backing off when it fails. What it finds that asks something of the
//! person opens an item of their list; what of it is over settles.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use workforce_desk::needs_you::{
    default_setting, Found, NeedsFrom, NeedsKind, Settled, SourceSetting,
};
use workforce_desk::needs_you_store::Poll;
use workforce_desk::open_item::OpenItem;
use workforce_desk::open_item_store::Opened;
use workforce_desk::scope::Scope;

use super::items::needs_you;
use super::reading::Reading;
use super::{backoff, CrewHub};
use crate::monitor::{GovernedInvoker, ToolCall, ToolInvoke};
use workforce_desk::Desk;

mod calendar;
pub(super) mod email;
mod slack;
mod stalled;
mod tickets;

/// How long the replica that took a source's read holds it.
const COLLECT_LEASE: Duration = Duration::minutes(10);
/// The longest one read of a source may take, well inside its lease.
const LOOK_MOST: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// The longest a source that keeps failing waits between reads.
const COLLECT_MOST_WAIT: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
/// The most things one read of a source gives the reading.
pub(super) const READS_A_LOOK: usize = 15;
/// How many reads a thing the reading gave no answer for is tried in.
pub(super) const READS_TRIED: u32 = 3;
/// Who a source's tool calls are recorded as.
const ACTOR: &str = "desk:needs_you";

/// Whether something asks the person something, read by the cheap model.
#[async_trait]
pub(super) trait Reads: Send + Sync {
    async fn reads(&self, reading: Reading, text: &str) -> Option<bool>;
}

#[async_trait]
impl Reads for CrewHub {
    async fn reads(&self, reading: Reading, text: &str) -> Option<bool> {
        self.read(reading, text, None).await
    }
}

/// The person's tools, as a source reads them: through the gauntlet every
/// call of theirs goes through, as them.
#[derive(Clone, Copy)]
pub(super) struct Tools<'a> {
    pub invoke: &'a dyn ToolInvoke,
    pub owner: &'a str,
}

impl Tools<'_> {
    /// What `tool` gives for `input`, or why not, in words.
    pub(super) async fn call(&self, tool: &str, input: Value) -> Result<Value, String> {
        self.invoke
            .invoke(ToolCall {
                owner: Some(self.owner),
                actor: ACTOR,
                tool,
                input,
            })
            .await
            .map_err(|e| format!("{tool}: {}", e.message()))
    }
}

/// What a source is given to read.
pub(super) struct Looking<'a> {
    pub setting: &'a SourceSetting,
    pub cursor: &'a Value,
    /// Its own open items.
    pub open: &'a [&'a OpenItem],
    pub tools: Tools<'a>,
    pub reads: &'a dyn Reads,
    pub now: DateTime<Utc>,
}

/// What a source's read came to.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Looked {
    pub found: Vec<Found>,
    pub settled: Vec<Settled>,
    /// Where it reads on from next time.
    pub cursor: Value,
}

/// One source of the person's list that the hub reads.
#[async_trait]
pub(super) trait Collector: Send + Sync {
    fn source(&self) -> NeedsFrom;
    /// What its items' keys start with.
    fn key(&self) -> &'static str;
    /// How often it is read.
    fn every(&self) -> Duration;
    async fn look(&self, looking: Looking<'_>) -> Result<Looked, String>;
}

/// The name of `collector`'s poll row: its key family (`email`).
fn polled(collector: &dyn Collector) -> &'static str {
    collector.key().trim_end_matches(':')
}

/// Every source the hub reads, those of Desk's own state reading `desk`.
fn collectors(desk: &Desk) -> [Box<dyn Collector + '_>; 5] {
    [
        Box::new(email::Email),
        Box::new(slack::Slack),
        Box::new(calendar::Calendar(
            &calendar::Google,
            crate::calendars::when::Zone(desk.timezone()),
        )),
        Box::new(tickets::Tickets(desk)),
        Box::new(stalled::Stalled(desk)),
    ]
}

/// What a source keeps of the things it finds again on every read (an
/// invitation, a ticket, a session): those it found already, so one the
/// person set aside isn't found again while it still waits.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Seen {
    #[serde(default)]
    keys: std::collections::BTreeSet<String>,
}

impl Seen {
    pub(super) fn of(cursor: &Value) -> Self {
        serde_json::from_value(cursor.clone()).unwrap_or_default()
    }

    /// Of everything that waits now, what wasn't found before, and the
    /// cursor that remembers it all: what was found before and couldn't be
    /// read now (`unread`) is remembered still.
    pub(super) fn fresh(
        &self,
        waiting: Vec<Found>,
        unread: impl Fn(&str) -> bool,
    ) -> (Vec<Found>, Value) {
        let keys = waiting
            .iter()
            .map(|f| f.key.clone())
            .chain(self.keys.iter().filter(|k| unread(k)).cloned())
            .collect();
        let fresh = waiting
            .into_iter()
            .filter(|f| !self.keys.contains(&f.key))
            .collect();
        (
            fresh,
            serde_json::to_value(Seen { keys }).unwrap_or(Value::Null),
        )
    }
}

/// A ticket key (`ACM-12`) that a mail or message names and that is one
/// of `keys`: the real thing it is about, keyed as the tickets source keys
/// it, so it is one item however many ask about it.
fn about_key(found: &Found, keys: &std::collections::BTreeSet<String>) -> Option<String> {
    if !matches!(found.kind, NeedsKind::Email | NeedsKind::Message) {
        return None;
    }
    format!("{} {}", found.title, found.what)
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .map(|w| w.trim_matches('-'))
        .find(|w| keys.contains(&w.to_ascii_uppercase()))
        .map(|w| format!("{}{}", tickets::KEY, w.to_ascii_uppercase()))
}

/// A thing a source may give the reading: its key, and what is read of it,
/// none when its rules already passed it over.
pub(super) struct Thing<T> {
    pub key: String,
    pub text: Option<String>,
    pub value: T,
}

/// A thing the reading gave no answer for, and in how many reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stuck {
    pub key: String,
    pub tries: u32,
}

/// What reading things in order came to.
#[derive(Debug, PartialEq)]
pub(super) struct Read<T> {
    /// What asks something of the person.
    pub asks: Vec<T>,
    /// How many of the things, from the first, are done with: the cursor
    /// moves past them.
    pub passed: usize,
    pub stuck: Option<Stuck>,
}

/// Reads `things` in order, at most [`READS_A_LOOK`] of them, stopping at
/// one the reading gives no answer for, until it was tried in
/// [`READS_TRIED`] reads (`stuck` says how often), when it is passed over.
pub(super) async fn read_in_order<T>(
    reads: &dyn Reads,
    reading: Reading,
    things: Vec<Thing<T>>,
    stuck: Option<&Stuck>,
) -> Read<T> {
    let mut read = Read {
        asks: Vec::new(),
        passed: 0,
        stuck: None,
    };
    let mut spent = 0;
    for thing in things {
        let Some(text) = thing.text else {
            read.passed += 1;
            continue;
        };
        if spent == READS_A_LOOK {
            break;
        }
        spent += 1;
        match reads.reads(reading, &text).await {
            Some(asks) => {
                if asks {
                    read.asks.push(thing.value);
                }
                read.passed += 1;
            }
            None => {
                let tries = stuck
                    .filter(|s| s.key == thing.key)
                    .map_or(1, |s| s.tries + 1);
                if tries < READS_TRIED {
                    read.stuck = Some(Stuck {
                        key: thing.key,
                        tries,
                    });
                    break;
                }
                read.passed += 1;
            }
        }
    }
    read
}

impl CrewHub {
    /// Reads each source of the person's list whose turn has come, as its
    /// main boss: how many items it opened.
    pub(crate) async fn collect_needs(
        &self,
        items: &[OpenItem],
        sources: &[SourceSetting],
    ) -> usize {
        let Some((service, _)) = self.overseer_for(&Scope::Ungrouped) else {
            return 0;
        };
        let Some(owner) = self.person(Some(&service)) else {
            return 0;
        };
        let invoke = GovernedInvoker::for_service(Arc::clone(&service)).from_origin("needs_you");
        let tools = Tools {
            invoke: &invoke,
            owner: &owner,
        };
        let collectors = collectors(&self.desk);
        let collectors: Vec<&dyn Collector> = collectors.iter().map(AsRef::as_ref).collect();
        self.collect_with(
            service.agent_id.as_str(),
            &collectors,
            tools,
            self,
            items,
            sources,
            Utc::now(),
        )
        .await
    }

    /// [`Self::collect_needs`] of `collectors`, for `boss`, at `now`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn collect_with(
        &self,
        boss: &str,
        collectors: &[&dyn Collector],
        tools: Tools<'_>,
        reads: &dyn Reads,
        items: &[OpenItem],
        sources: &[SourceSetting],
        now: DateTime<Utc>,
    ) -> usize {
        let mut opened = 0;
        let setting_of = |from: NeedsFrom| {
            sources
                .iter()
                .find(|s| s.from == from)
                .cloned()
                .unwrap_or_else(|| default_setting(from))
        };
        let tickets = setting_of(NeedsFrom::Tickets);
        for collector in collectors {
            let from = collector.source();
            let setting = setting_of(from);
            let open: Vec<&OpenItem> = items
                .iter()
                .filter(|i| i.boss == boss && i.dedupe_key.starts_with(collector.key()))
                .collect();
            match setting.enabled {
                true => {
                    let looking = Looking {
                        setting: &setting,
                        cursor: &Value::Null,
                        open: &open,
                        tools,
                        reads,
                        now,
                    };
                    opened += self.collect_one(boss, *collector, looking, &tickets).await;
                }
                false => self.close_unlooked(from, &open).await,
            }
        }
        opened
    }

    /// Reads `collector`'s source when its turn has come and this replica
    /// takes it, keeping what it found and settled: how many items it
    /// opened.
    async fn collect_one(
        &self,
        boss: &str,
        collector: &dyn Collector,
        looking: Looking<'_>,
        tickets: &SourceSetting,
    ) -> usize {
        let from = polled(collector);
        let store = self.desk.store();
        let now = looking.now;
        let poll = match store.poll_take(from, now, now + COLLECT_LEASE).await {
            Ok(Some(poll)) => poll,
            Ok(None) => return 0,
            Err(e) => {
                tracing::warn!(source = from, error = %format!("{e:#}"), "a Needs you source couldn't be taken to read: the next look tries");
                return 0;
            }
        };
        let looked = tokio::time::timeout(
            LOOK_MOST,
            collector.look(Looking {
                cursor: &poll.cursor,
                ..looking
            }),
        )
        .await
        .unwrap_or_else(|_| Err(format!("it took longer than {LOOK_MOST:?}")));
        let kept = match looked {
            Ok(looked) => {
                let keys = match looked.found.is_empty() || !tickets.enabled {
                    true => Default::default(),
                    false => tickets::keys_in_scope(&self.desk, &tickets.scope).await,
                };
                let mut opened = 0;
                let mut unkept = None;
                for found in &looked.found {
                    let found = match about_key(found, &keys) {
                        Some(key) => Found {
                            key,
                            ..found.clone()
                        },
                        None => found.clone(),
                    };
                    match self.open_found(boss, &found).await {
                        Ok(new) => opened += usize::from(new),
                        Err(why) => unkept = Some(why),
                    }
                }
                for settled in &looked.settled {
                    self.settle_found(settled).await;
                }
                match unkept {
                    None => {
                        let next = now + collector.every();
                        store
                            .poll_done(from, &poll, &looked.cursor, next, now)
                            .await
                            .map(|_| opened)
                    }
                    Some(why) => self
                        .collect_failed(collector, &poll, &why, now)
                        .await
                        .map(|()| opened),
                }
            }
            Err(why) => self
                .collect_failed(collector, &poll, &why, now)
                .await
                .map(|()| 0),
        };
        kept.unwrap_or_else(|e| {
            tracing::warn!(source = from, error = %format!("{e:#}"), "a Needs you source's read wasn't kept: its lease lets the next look take it");
            0
        })
    }

    /// Marks `collector`'s read taken as `poll` failed, for `why`: it is
    /// tried again later from the cursor it had, twice as long after each
    /// failure in a row.
    async fn collect_failed(
        &self,
        collector: &dyn Collector,
        poll: &Poll,
        why: &str,
        now: DateTime<Utc>,
    ) -> eyre::Result<()> {
        let from = polled(collector);
        let failures = u32::try_from(poll.failures).unwrap_or(0) + 1;
        let wait = collector
            .every()
            .to_std()
            .map(|every| backoff::after(failures, every, COLLECT_MOST_WAIT))
            .ok()
            .and_then(|w| Duration::from_std(w).ok())
            .unwrap_or_else(|| collector.every());
        tracing::info!(
            source = from,
            failures,
            why,
            "a Needs you source couldn't be read: it is tried again later"
        );
        self.desk
            .store()
            .poll_failed(from, poll, now + wait)
            .await
            .map(drop)
    }

    /// Opens `found` as `boss`'s item, its card posted when it is new:
    /// whether it was, or why it wasn't kept.
    async fn open_found(&self, boss: &str, found: &Found) -> Result<bool, String> {
        match self.desk.store().item_open(&found.item(boss)).await {
            Ok(Opened::New(i)) => {
                self.post_item(boss, &i, needs_you(&i), Vec::new()).await;
                Ok(true)
            }
            Ok(Opened::Again(_)) => Ok(false),
            Err(e) => Err(format!("an item wasn't kept: {e:#}")),
        }
    }

    /// Closes the item of `settled` as its thing ended.
    async fn settle_found(&self, settled: &Settled) {
        let (by, why) = settled.how.closing();
        if let Err(e) = self.desk.store().item_close(settled.item, by, &why).await {
            tracing::warn!(item = %settled.item, error = %format!("{e:#}"), "an item whose thing ended wasn't closed: the next read settles it");
        }
    }

    /// Closes `open`, the items of `from` while it is switched off: nothing
    /// would settle them.
    pub(super) async fn close_unlooked(&self, from: NeedsFrom, open: &[&OpenItem]) {
        let why = format!("Needs you stopped looking at {}.", from.title());
        for item in open {
            if let Err(e) = self
                .desk
                .store()
                .item_close(item.id, workforce_desk::open_item::ClosedBy::Lapsed, &why)
                .await
            {
                tracing::warn!(item = %item.id, error = %format!("{e:#}"), "an item of a source switched off wasn't closed: the next look closes it");
            }
        }
    }
}

#[cfg(test)]
pub(super) mod fakes {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::Value;

    use super::{Reading, Reads};
    use crate::monitor::invoke::Resolved;
    use crate::monitor::{InvokeError, ToolCall, ToolInvoke};

    /// Tools that answer each call by its tool and input, from what was
    /// said, recording every call.
    #[derive(Default)]
    pub(crate) struct FakeTools {
        answers: Mutex<Vec<(String, Value, Result<Value, String>)>>,
        pub calls: Mutex<Vec<(String, Value)>>,
    }

    impl FakeTools {
        /// `tool`, called with an input holding every field of `with`,
        /// answers `answer`; a later saying wins.
        pub(crate) fn says(&self, tool: &str, with: Value, answer: Result<Value, String>) {
            self.answers
                .lock()
                .unwrap()
                .insert(0, (tool.to_string(), with, answer));
        }

        pub(crate) fn called(&self, tool: &str) -> Vec<Value> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(t, _)| t == tool)
                .map(|(_, input)| input.clone())
                .collect()
        }
    }

    fn holds(input: &Value, with: &Value) -> bool {
        with.as_object()
            .is_none_or(|w| w.iter().all(|(k, v)| input.get(k) == Some(v)))
    }

    #[async_trait]
    impl ToolInvoke for FakeTools {
        async fn resolve(&self, _: &str, _: Option<&str>, _: &str) -> Result<Resolved, String> {
            Ok(Resolved::Loaded)
        }

        fn has(&self, _: &str) -> bool {
            true
        }

        async fn invoke(&self, call: ToolCall<'_>) -> Result<Value, InvokeError> {
            self.calls
                .lock()
                .unwrap()
                .push((call.tool.to_string(), call.input.clone()));
            self.answers
                .lock()
                .unwrap()
                .iter()
                .find(|(tool, with, _)| tool == call.tool && holds(&call.input, with))
                .map(|(_, _, answer)| answer.clone().map_err(InvokeError::Failed))
                .unwrap_or_else(|| Err(InvokeError::Unavailable(format!("no {}", call.tool))))
        }
    }

    /// A reading that answers by the first word it holds that was said,
    /// none when it holds none, recording what it read.
    #[derive(Default)]
    pub(crate) struct FakeReads {
        pub answers: HashMap<&'static str, Option<bool>>,
        pub read: Mutex<Vec<String>>,
    }

    impl FakeReads {
        pub(crate) fn yes_to(words: &[&'static str]) -> Self {
            Self {
                answers: words.iter().map(|w| (*w, Some(true))).collect(),
                read: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl Reads for FakeReads {
        async fn reads(&self, _: Reading, text: &str) -> Option<bool> {
            self.read.lock().unwrap().push(text.to_string());
            self.answers
                .iter()
                .find(|(word, _)| text.contains(*word))
                .map_or(Some(false), |(_, answer)| *answer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::FakeReads;
    use super::*;

    fn things(keys: &[&str]) -> Vec<Thing<String>> {
        keys.iter()
            .map(|k| Thing {
                key: k.to_string(),
                text: (!k.starts_with("rule")).then(|| k.to_string()),
                value: k.to_string(),
            })
            .collect()
    }

    #[tokio::test]
    async fn things_are_read_in_order_and_the_cursor_passes_only_what_was_read() {
        let mut reads = FakeReads::yes_to(&["ask"]);
        let read = read_in_order(
            &reads,
            Reading::Mail,
            things(&["rule-1", "ask-1", "chat-1", "ask-2"]),
            None,
        )
        .await;
        assert_eq!(read.asks, ["ask-1", "ask-2"]);
        assert_eq!((read.passed, read.stuck), (4, None));
        assert_eq!(
            reads.read.lock().unwrap().len(),
            3,
            "the rules' passes aren't read"
        );

        reads.answers.insert("odd", None);
        let stuck = read_in_order(
            &reads,
            Reading::Mail,
            things(&["ask-3", "odd-1", "ask-4"]),
            None,
        )
        .await;
        assert_eq!(stuck.asks, ["ask-3"]);
        assert_eq!(stuck.passed, 1, "it stops at what had no answer");
        assert_eq!(
            stuck.stuck,
            Some(Stuck {
                key: "odd-1".into(),
                tries: 1
            })
        );
        let last = Stuck {
            key: "odd-1".into(),
            tries: READS_TRIED - 1,
        };
        let over = read_in_order(
            &reads,
            Reading::Mail,
            things(&["odd-1", "ask-4"]),
            Some(&last),
        )
        .await;
        assert_eq!(
            (over.asks, over.passed, over.stuck),
            (vec!["ask-4".to_string()], 2, None)
        );
    }

    #[test]
    fn a_mail_about_a_ticket_in_scope_is_that_ticket_s_item() {
        let keys = ["WEB-12".to_string()].into_iter().collect();
        let mail = |what: &str, kind| Found {
            key: "email:work:7:1".into(),
            kind,
            title: "Quick question".into(),
            what: what.into(),
            source: "Email from Ann".into(),
            offers: &[],
            session: None,
        };
        assert_eq!(
            about_key(
                &mail("Is web-12 still on for Friday?", NeedsKind::Email),
                &keys
            ),
            Some("ticket:WEB-12".into())
        );
        assert_eq!(
            about_key(&mail("Is WEB-13 on?", NeedsKind::Email), &keys),
            None
        );
        assert_eq!(
            about_key(&mail("Is WEB-12 on?", NeedsKind::Stalled), &keys),
            None,
            "only what people send is about a ticket"
        );
    }

    #[test]
    fn what_was_seen_is_not_found_again_while_it_waits() {
        let thing = |key: &str| Found {
            key: key.into(),
            kind: NeedsKind::Invite,
            title: key.into(),
            what: key.into(),
            source: "Invitation from Ann".into(),
            offers: &[],
            session: None,
        };
        let none = |_: &str| false;
        let (fresh, cursor) = Seen::default().fresh(vec![thing("a"), thing("b")], none);
        assert_eq!(fresh.len(), 2);
        let (fresh, cursor) = Seen::of(&cursor).fresh(vec![thing("b"), thing("c")], none);
        assert_eq!(fresh, [thing("c")]);
        let (fresh, cursor) = Seen::of(&cursor).fresh(vec![thing("a")], none);
        assert_eq!(
            fresh,
            [thing("a")],
            "one that stopped waiting and waits again is new"
        );
        let (_, cursor) = Seen::of(&cursor).fresh(Vec::new(), |k| k == "a");
        let (fresh, _) = Seen::of(&cursor).fresh(vec![thing("a")], none);
        assert!(fresh.is_empty(), "one that couldn't be read is remembered");
    }

    #[tokio::test]
    async fn a_read_gives_the_reading_no_more_than_its_share() {
        let reads = FakeReads::yes_to(&[]);
        let many: Vec<String> = (0..READS_A_LOOK + 5).map(|n| format!("chat-{n}")).collect();
        let keys: Vec<&str> = many.iter().map(String::as_str).collect();
        let read = read_in_order(&reads, Reading::Message, things(&keys), None).await;
        assert_eq!(read.passed, READS_A_LOOK);
        assert_eq!(reads.read.lock().unwrap().len(), READS_A_LOOK);
    }
}
