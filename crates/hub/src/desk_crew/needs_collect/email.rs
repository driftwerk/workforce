//! Mail that asks something of the person (DW-972 §5.5): read from each of
//! their accounts in scope with the hub's email adapter, never marked read.
//! Rules pass over what is plainly not for them; the reading reads the
//! rest by its sender, subject and a short gist. Their reply, or the mail
//! leaving their inbox, settles its item.

use std::collections::{BTreeMap, HashSet};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_desk::needs_you::{Found, How, NeedsFrom, NeedsKind, Offer, Settled};
use workforce_desk::open_item::OpenItem;

use super::{read_in_order, Collector, Looked, Looking, Stuck, Thing, Tools};
use crate::desk_crew::reading::Reading;

/// How many of an inbox's newest messages a read looks at.
const WINDOW: u64 = 50;
/// How many uids past its mark a read looks up when more came since than
/// its window holds.
const GAP_UIDS: u32 = 100;
/// How far back the first read of an account looks.
const FIRST_LOOK: Duration = Duration::hours(24);

const OFFERS: &[Offer] = &[
    Offer {
        label: "Draft a reply",
        then: "Desk drafts a reply for you to read; nothing is sent without your yes.",
    },
    Offer {
        label: "Research it first",
        then: "Desk looks into what it asks and tells you what it found.",
    },
    Offer {
        label: "I'll handle it myself",
        then: "Desk leaves it with you until you reply or archive it.",
    },
];

/// The senders no person writes from.
const MACHINES: [&str; 9] = [
    "noreply",
    "no-reply",
    "donotreply",
    "do-not-reply",
    "notification",
    "notifications",
    "mailer-daemon",
    "postmaster",
    "bounce",
];

/// What a calendar's own mail's subject starts with: the calendar source
/// has its invitations.
const CALENDAR_SUBJECTS: [&str; 8] = [
    "invitation:",
    "updated invitation",
    "accepted:",
    "declined:",
    "tentatively accepted:",
    "canceled event",
    "cancelled event",
    "new event:",
];

/// What an email item's key starts with.
const KEY: &str = "email:";

pub(in crate::desk_crew) struct Email;

/// Where each account was read up to, by its inbox's validity and uid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Mark {
    validity: u32,
    uid: u32,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct Cursor {
    #[serde(default)]
    accounts: BTreeMap<String, Mark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stuck: Option<Stuck>,
}

/// One account of the person's.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    name: String,
    address: String,
}

/// One message of an inbox, as `email.inbox` gives it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Mail {
    uid: u32,
    validity: u32,
    #[serde(default)]
    sender: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    preview: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    answered: bool,
    #[serde(default)]
    bulk: bool,
}

impl Mail {
    fn at(&self) -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc2822(self.date.trim())
            .ok()
            .map(|d| d.with_timezone(&Utc))
    }

    /// The address it was sent from.
    fn address(&self) -> &str {
        let sender = self.sender.trim();
        sender
            .rsplit_once('<')
            .map_or(sender, |(_, a)| a.trim_end_matches('>'))
            .trim()
    }

    /// The person's own words of who sent it: their name, else address.
    fn who(&self) -> &str {
        let sender = self.sender.trim();
        match sender.split_once('<') {
            Some((name, _)) if !name.trim().trim_matches('"').is_empty() => {
                name.trim().trim_matches('"')
            }
            _ => sender.trim_matches(|c| c == '<' || c == '>'),
        }
    }
}

/// An email item's message: its account, its inbox's validity and uid.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Keyed {
    account: String,
    validity: u32,
    uid: u32,
}

fn key_of(account: &str, m: &Mail) -> String {
    format!("{KEY}{account}:{}:{}", m.validity, m.uid)
}

/// The message an item keyed `key` is about, when the email source made it.
fn keyed(key: &str) -> Option<Keyed> {
    let rest = key.strip_prefix(KEY)?;
    let (rest, uid) = rest.rsplit_once(':')?;
    let (account, validity) = rest.rsplit_once(':')?;
    Some(Keyed {
        account: account.to_string(),
        validity: validity.parse().ok()?,
        uid: uid.parse().ok()?,
    })
}

/// Whether `mail` is from one of `people`, named by their address or
/// their name, case aside.
fn from_one_of(mail: &Mail, people: &[String]) -> bool {
    people
        .iter()
        .map(|p| p.trim())
        .any(|p| p.eq_ignore_ascii_case(mail.address()) || p.eq_ignore_ascii_case(mail.who()))
}

/// Whether `mail` is plainly not for the person: from them, a list's or a
/// machine's, answered already, a calendar's, or from nobody they named.
fn passed_over(mail: &Mail, mine: &HashSet<String>, people: &[String]) -> bool {
    let address = mail.address().to_lowercase();
    let local = address.split('@').next().unwrap_or_default();
    let subject = mail.subject.trim().to_lowercase();
    mail.bulk
        || mail.answered
        || mine.contains(&address)
        || MACHINES.iter().any(|m| local.contains(m))
        || CALENDAR_SUBJECTS.iter().any(|c| subject.starts_with(c))
        || (!people.is_empty() && !from_one_of(mail, people))
}

/// What the reading is given of `mail`.
fn read_of(mail: &Mail) -> String {
    format!(
        "From: {}\nSubject: {}\n\n{}",
        mail.sender.trim(),
        mail.subject.trim(),
        mail.preview.trim()
    )
}

fn found(account: &str, mail: &Mail) -> Found {
    Found {
        key: key_of(account, mail),
        kind: NeedsKind::Email,
        title: match mail.subject.trim() {
            "" => format!("An email from {}", mail.who()),
            subject => subject.to_string(),
        },
        what: format!(
            "{} wrote to {account} (message {}:{}): {}",
            mail.sender.trim(),
            mail.validity,
            mail.uid,
            mail.preview.trim()
        ),
        source: format!("Email from {}", mail.who()),
        offers: OFFERS,
        session: None,
    }
}

/// The messages `email.inbox` gave.
fn mails(output: &Value) -> Result<Vec<Mail>, String> {
    serde_json::from_value(output["messages"].clone())
        .map_err(|e| format!("email.inbox gave messages that don't read: {e}"))
}

/// The person's accounts, every one, as `email.accounts` gives them.
fn accounts(output: &Value) -> Vec<Account> {
    output["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            Some(Account {
                name: a["account"].as_str()?.to_string(),
                address: a["username"].as_str().unwrap_or_default().to_string(),
            })
        })
        .collect()
}

/// Whether `account` is one the person's scope names: every one when it
/// names none.
fn in_scope(account: &Account, scope: &[String]) -> bool {
    scope.is_empty()
        || scope.iter().any(|s| {
            s.trim().eq_ignore_ascii_case(&account.name)
                || s.trim().eq_ignore_ascii_case(&account.address)
        })
}

/// The mail of an inbox read now that is new since `mark`: above its uid
/// in the same inbox, else from the last [`FIRST_LOOK`]; oldest first.
fn new_since(window: &[Mail], mark: Option<Mark>, now: DateTime<Utc>) -> Vec<Mail> {
    let mut new: Vec<Mail> = window
        .iter()
        .filter(|m| match mark {
            Some(mark) if mark.validity == m.validity => m.uid > mark.uid,
            _ => m.at().is_some_and(|at| now - at <= FIRST_LOOK),
        })
        .cloned()
        .collect();
    new.sort_by_key(|m| m.uid);
    new
}

/// How each of `open` (one account's items) ended, by its inbox read now
/// (`window`) and by its messages looked up by uid (`looked_up`, none when
/// they weren't): replied to, or gone from the inbox.
fn settled_of(open: &[(Uuid, Keyed)], window: &[Mail], looked_up: Option<&[Mail]>) -> Vec<Settled> {
    let validity = window.first().map(|m| m.validity);
    open.iter()
        .filter_map(|(item, k)| {
            let find = |mails: &[Mail]| {
                mails
                    .iter()
                    .find(|m| m.validity == k.validity && m.uid == k.uid)
                    .cloned()
            };
            let how = match find(window).or_else(|| looked_up.and_then(find)) {
                Some(m) if m.answered => Some(How::Outside("you replied.".into())),
                Some(_) => None,
                None if window.is_empty() => Some(How::Outside("it left your inbox.".into())),
                None if validity == Some(k.validity) && looked_up.is_some() => {
                    Some(How::Outside("it left your inbox.".into()))
                }
                None => None,
            };
            how.map(|how| Settled { item: *item, how })
        })
        .collect()
}

/// One account's inbox, read now: what came since its mark, and how its
/// open items ended.
struct Inbox {
    account: Account,
    fresh: Vec<Mail>,
    /// The newest message the read reached, read or not.
    reached: Option<Mark>,
    settled: Vec<Settled>,
}

/// The uids past `mark` to look up when more came since it than `window`,
/// the inbox's newest, holds, up to the last of them: none when the window
/// reaches back to it.
fn gap(window: &[Mail], mark: Option<Mark>) -> Option<(Vec<u32>, Mark)> {
    let mark = mark.filter(|m| window.first().is_some_and(|w| w.validity == m.validity))?;
    let oldest = window.iter().map(|m| m.uid).min()?;
    let last = mark.uid.saturating_add(GAP_UIDS);
    (window.len() as u64 >= WINDOW && oldest > mark.uid + 1).then(|| {
        (
            (mark.uid + 1..=last).collect(),
            Mark {
                validity: mark.validity,
                uid: last,
            },
        )
    })
}

impl Email {
    /// `account`'s inbox read now, from `mark`.
    async fn inbox(
        tools: Tools<'_>,
        account: Account,
        mark: Option<Mark>,
        open: &[&OpenItem],
    ) -> Result<Inbox, String> {
        let window = mails(
            &tools
                .call(
                    "email.inbox",
                    json!({"account": account.name, "limit": WINDOW}),
                )
                .await?,
        )?;
        let (fresh, reached) = match gap(&window, mark) {
            Some((uids, last)) => (
                mails(
                    &tools
                        .call(
                            "email.inbox",
                            json!({"account": account.name, "uids": uids}),
                        )
                        .await?,
                )?,
                Some(last),
            ),
            None => (
                window.clone(),
                window
                    .iter()
                    .map(|m| Mark {
                        validity: m.validity,
                        uid: m.uid,
                    })
                    .max_by_key(|m| m.uid),
            ),
        };
        let open: Vec<(Uuid, Keyed)> = open
            .iter()
            .filter_map(|i| keyed(&i.dedupe_key).map(|k| (i.id, k)))
            .filter(|(_, k)| k.account == account.name)
            .collect();
        let outside: Vec<u32> = open
            .iter()
            .filter(|(_, k)| {
                window.first().is_some_and(|m| m.validity == k.validity)
                    && !window.iter().any(|m| m.uid == k.uid)
            })
            .map(|(_, k)| k.uid)
            .collect();
        let looked_up = match outside.is_empty() {
            true => None,
            false => Some(mails(
                &tools
                    .call(
                        "email.inbox",
                        json!({"account": account.name, "uids": outside}),
                    )
                    .await?,
            )?),
        };
        let settled = settled_of(&open, &window, looked_up.as_deref());
        Ok(Inbox {
            account,
            fresh,
            reached,
            settled,
        })
    }
}

#[async_trait]
impl Collector for Email {
    fn source(&self) -> NeedsFrom {
        NeedsFrom::Email
    }

    fn key(&self) -> &'static str {
        KEY
    }

    fn every(&self) -> Duration {
        Duration::minutes(5)
    }

    async fn look(&self, looking: Looking<'_>) -> Result<Looked, String> {
        let cursor: Cursor = serde_json::from_value(looking.cursor.clone()).unwrap_or_default();
        let scope = &looking.setting.scope;
        let all = accounts(&looking.tools.call("email.accounts", json!({})).await?);
        let mine: HashSet<String> = all
            .iter()
            .map(|a| a.address.trim().to_lowercase())
            .filter(|a| !a.is_empty())
            .collect();
        let wanted: Vec<Account> = all
            .into_iter()
            .filter(|a| in_scope(a, &scope.accounts))
            .collect();
        let mut inboxes = Vec::new();
        let mut failed = Vec::new();
        for account in wanted {
            let name = account.name.clone();
            let mark = cursor.accounts.get(&name).copied();
            match Self::inbox(looking.tools, account, mark, looking.open).await {
                Ok(inbox) => inboxes.push(inbox),
                Err(why) => failed.push(format!("{name}: {why}")),
            }
        }
        if inboxes.is_empty() && !failed.is_empty() {
            return Err(failed.join("; "));
        }
        let things: Vec<Thing<(String, Mail)>> = inboxes
            .iter()
            .flat_map(|inbox| {
                let mark = cursor.accounts.get(&inbox.account.name).copied();
                new_since(&inbox.fresh, mark, looking.now)
                    .into_iter()
                    .map(|mail| Thing {
                        key: key_of(&inbox.account.name, &mail),
                        text: (!passed_over(&mail, &mine, &scope.people)).then(|| read_of(&mail)),
                        value: (inbox.account.name.clone(), mail),
                    })
            })
            .collect();
        let order: Vec<(String, Mark)> = things
            .iter()
            .map(|t| {
                (
                    t.value.0.clone(),
                    Mark {
                        validity: t.value.1.validity,
                        uid: t.value.1.uid,
                    },
                )
            })
            .collect();
        let read = read_in_order(looking.reads, Reading::Mail, things, cursor.stuck.as_ref()).await;
        let mut marks = cursor.accounts.clone();
        for inbox in &inboxes {
            let unread = order
                .iter()
                .skip(read.passed)
                .any(|(name, _)| *name == inbox.account.name);
            let passed = order
                .iter()
                .take(read.passed)
                .filter(|(name, _)| *name == inbox.account.name)
                .map(|(_, mark)| *mark)
                .max_by_key(|m| m.uid);
            let next = match unread {
                true => passed,
                false => inbox.reached.or(passed),
            };
            if let Some(next) = next {
                marks.insert(inbox.account.name.clone(), next);
            }
        }
        Ok(Looked {
            found: read
                .asks
                .iter()
                .map(|(account, mail)| found(account, mail))
                .collect(),
            settled: inboxes.into_iter().flat_map(|i| i.settled).collect(),
            cursor: serde_json::to_value(Cursor {
                accounts: marks,
                stuck: read.stuck,
            })
            .unwrap_or(Value::Null),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::fakes::{FakeReads, FakeTools};
    use super::*;
    use workforce_desk::needs_you::{default_setting, SourceSetting};

    const NOW: &str = "Wed, 23 Dec 2026 10:00:00 +0000";

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc2822(NOW)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn mail(uid: u32, sender: &str, subject: &str) -> Value {
        json!({
            "uid": uid, "validity": 7, "key": format!("7:{uid}"), "account": "work",
            "sender": sender, "subject": subject, "preview": format!("{subject} body"),
            "date": NOW, "unread": true, "answered": false, "bulk": false, "folder": "INBOX"
        })
    }

    fn tools(window: Vec<Value>) -> FakeTools {
        let t = FakeTools::default();
        t.says(
            "email.accounts",
            json!({}),
            Ok(json!({"accounts": [
                {"account": "work", "username": "me@work.example"},
                {"account": "home", "username": "me@home.example"}
            ]})),
        );
        t.says(
            "email.inbox",
            json!({"account": "work"}),
            Ok(json!({"messages": window})),
        );
        t.says(
            "email.inbox",
            json!({"account": "home"}),
            Ok(json!({"messages": []})),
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
        Email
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

    fn item(key: &str) -> OpenItem {
        crate::desk_crew::plan_limit::tests::ask(key, &[])
    }

    #[tokio::test]
    async fn only_mail_that_asks_something_of_the_person_is_found_and_read_once() {
        let t = tools(vec![
            mail(
                40,
                "Ann Lee <ann@client.example>",
                "Can you sign by Friday?",
            ),
            mail(41, "News <news@list.example>", "This week"),
            mail(42, "Me <me@work.example>", "Note to self"),
            mail(43, "Shop <no-reply@shop.example>", "Your receipt"),
            mail(44, "Cal <cal@client.example>", "Invitation: Review @ Fri"),
            mail(45, "Bo <bo@client.example>", "Lunch was nice"),
        ]);
        let reads = FakeReads::yes_to(&["sign"]);
        let setting = default_setting(NeedsFrom::Email);
        let looked = look(&t, &reads, &setting, &Value::Null, &[]).await.unwrap();
        assert_eq!(looked.found.len(), 1);
        let f = &looked.found[0];
        assert_eq!(f.key, "email:work:7:40");
        assert_eq!(f.title, "Can you sign by Friday?");
        assert_eq!(f.source, "Email from Ann Lee");
        assert_eq!(f.kind, NeedsKind::Email);
        assert_eq!(
            reads.read.lock().unwrap().len(),
            3,
            "only Ann's, the list's and Bo's are read: {:?}",
            reads.read.lock().unwrap()
        );
        assert!(reads.read.lock().unwrap()[0]
            .starts_with("From: Ann Lee <ann@client.example>\nSubject: Can you sign by Friday?"));
        assert_eq!(
            looked.cursor["accounts"]["work"],
            json!({"validity": 7, "uid": 45})
        );

        let again = look(&t, &reads, &setting, &looked.cursor, &[])
            .await
            .unwrap();
        assert!(again.found.is_empty(), "nothing is found twice");
        assert_eq!(reads.read.lock().unwrap().len(), 3, "nothing is read twice");
    }

    #[tokio::test]
    async fn list_and_answered_mail_is_never_read() {
        let mut list = mail(50, "Team <team@client.example>", "Can you join?");
        list["bulk"] = json!(true);
        let mut replied = mail(51, "Ann <ann@client.example>", "Can you call?");
        replied["answered"] = json!(true);
        let reads = FakeReads::yes_to(&["Can you"]);
        let looked = look(
            &tools(vec![list, replied]),
            &reads,
            &default_setting(NeedsFrom::Email),
            &Value::Null,
            &[],
        )
        .await
        .unwrap();
        assert!(looked.found.is_empty());
        assert!(reads.read.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_first_read_looks_back_a_day_and_a_renumbered_inbox_starts_again() {
        let mut old = mail(10, "Ann <ann@client.example>", "Can you sign the old one?");
        old["date"] = json!("Sun, 20 Dec 2026 10:00:00 +0000");
        let fresh = mail(11, "Ann <ann@client.example>", "Can you sign the new one?");
        let reads = FakeReads::yes_to(&["sign"]);
        let setting = default_setting(NeedsFrom::Email);
        let first = look(
            &tools(vec![old, fresh.clone()]),
            &reads,
            &setting,
            &Value::Null,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            first
                .found
                .iter()
                .map(|f| f.key.as_str())
                .collect::<Vec<_>>(),
            ["email:work:7:11"]
        );
        let renumbered = json!({"accounts": {"work": {"validity": 3, "uid": 900}}});
        let after = look(&tools(vec![fresh]), &reads, &setting, &renumbered, &[])
            .await
            .unwrap();
        assert_eq!(after.found.len(), 1);
    }

    #[tokio::test]
    async fn accounts_and_people_keep_to_the_scope() {
        let t = tools(vec![
            mail(60, "Ann <ann@client.example>", "Can you sign?"),
            mail(61, "Bo <bo@client.example>", "Can you sign too?"),
            mail(62, "Joanne <joanne@client.example>", "Can you sign three?"),
        ]);
        let reads = FakeReads::yes_to(&["sign"]);
        let mut setting = default_setting(NeedsFrom::Email);
        setting.scope.people = vec!["ann@client.example".into()];
        let ann = look(&t, &reads, &setting, &Value::Null, &[]).await.unwrap();
        assert_eq!(ann.found.len(), 1);
        assert_eq!(ann.found[0].source, "Email from Ann");
        setting.scope.people = vec![" ann ".into()];
        let named = look(&t, &reads, &setting, &Value::Null, &[]).await.unwrap();
        let keys: Vec<&str> = named.found.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(
            keys,
            ["email:work:7:60"],
            "a name is the whole name, not a part"
        );

        setting.scope.accounts = vec!["me@home.example".into()];
        let before = t.called("email.inbox").len();
        let home = look(&t, &reads, &setting, &Value::Null, &[]).await.unwrap();
        assert!(home.found.is_empty());
        let read: Vec<Value> = t.called("email.inbox").into_iter().skip(before).collect();
        assert_eq!(read, [json!({"account": "home", "limit": WINDOW})]);
    }

    #[tokio::test]
    async fn more_mail_than_the_window_holds_is_read_on_from_the_mark() {
        let window: Vec<Value> = (200..200 + WINDOW as u32)
            .map(|uid| mail(uid, "Ann <ann@client.example>", "Lunch?"))
            .collect();
        let t = tools(window);
        let gap: Vec<u32> = (11..=110).collect();
        t.says(
            "email.inbox",
            json!({"account": "work", "uids": gap}),
            Ok(json!({"messages": [mail(12, "Bo <bo@client.example>", "Can you sign it?")]})),
        );
        let cursor = json!({"accounts": {"work": {"validity": 7, "uid": 10}}});
        let looked = look(
            &t,
            &FakeReads::yes_to(&["sign"]),
            &default_setting(NeedsFrom::Email),
            &cursor,
            &[],
        )
        .await
        .unwrap();
        let keys: Vec<&str> = looked.found.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(keys, ["email:work:7:12"]);
        assert_eq!(
            looked.cursor["accounts"]["work"],
            json!({"validity": 7, "uid": 110}),
            "it reads on from the end of what it looked up, never past the rest"
        );
    }

    #[tokio::test]
    async fn the_person_s_reply_or_archiving_settles_its_item() {
        let mut replied = mail(70, "Ann <ann@client.example>", "Can you sign?");
        replied["answered"] = json!(true);
        let waiting = mail(71, "Bo <bo@client.example>", "Can you call?");
        let t = tools(vec![replied, waiting]);
        t.says(
            "email.inbox",
            json!({"account": "work", "uids": [20, 21]}),
            Ok(json!({"messages": [mail(21, "Cy <cy@client.example>", "Still here?")]})),
        );
        let items = [
            item("email:work:7:70"),
            item("email:work:7:71"),
            item("email:work:7:20"),
            item("email:work:7:21"),
            item("email:work:3:5"),
            item("email:<abc@client.example>"),
        ];
        let open: Vec<&OpenItem> = items.iter().collect();
        let cursor = json!({"accounts": {"work": {"validity": 7, "uid": 71}}});
        let looked = look(
            &t,
            &FakeReads::default(),
            &default_setting(NeedsFrom::Email),
            &cursor,
            &open,
        )
        .await
        .unwrap();
        let hows: Vec<(Uuid, How)> = looked
            .settled
            .into_iter()
            .map(|s| (s.item, s.how))
            .collect();
        assert_eq!(
            hows,
            [
                (items[0].id, How::Outside("you replied.".into())),
                (items[2].id, How::Outside("it left your inbox.".into())),
            ],
            "the waiting one, the one still in the inbox, one of a renumbered inbox and one the email source didn't make stay"
        );
    }

    #[tokio::test]
    async fn an_inbox_that_fails_keeps_its_place_and_every_one_failing_is_a_failure() {
        let t = tools(vec![mail(80, "Ann <ann@client.example>", "Can you sign?")]);
        t.says(
            "email.inbox",
            json!({"account": "home"}),
            Err("the server didn't answer".into()),
        );
        let reads = FakeReads::yes_to(&["sign"]);
        let setting = default_setting(NeedsFrom::Email);
        let cursor = json!({"accounts": {"home": {"validity": 2, "uid": 9}}});
        let looked = look(&t, &reads, &setting, &cursor, &[]).await.unwrap();
        assert_eq!(looked.found.len(), 1);
        assert_eq!(
            looked.cursor["accounts"]["home"],
            json!({"validity": 2, "uid": 9})
        );

        t.says(
            "email.inbox",
            json!({"account": "work"}),
            Err("the server didn't answer".into()),
        );
        assert!(look(&t, &reads, &setting, &cursor, &[])
            .await
            .unwrap_err()
            .contains("work"));
    }

    #[test]
    fn an_email_item_s_key_names_its_account_and_message() {
        assert_eq!(
            keyed("email:old:work:7:42"),
            Some(Keyed {
                account: "old:work".into(),
                validity: 7,
                uid: 42
            })
        );
        assert_eq!(keyed("email:<abc@client.example>"), None);
        assert_eq!(keyed("slack:C1:1:1"), None);
    }
}
