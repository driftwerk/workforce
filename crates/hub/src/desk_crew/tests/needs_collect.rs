//! Needs you reads the person's sources itself (DW-972, PR 3): a mail that
//! asks something of them is one item with one card however many hubs
//! read it, their reply settles it, a source that keeps failing backs off,
//! and one switched off makes nothing and lets its items go.

use super::*;
use chrono::{DateTime, Duration, Utc};
use workforce_desk::needs_you::{default_setting, NeedsFrom, NeedsKind, SourceSetting};
use workforce_desk::open_item::{OpenItem, OpenState, OUTSIDE_WHY};

use super::super::needs_collect::email::Email;
use super::super::needs_collect::fakes::{FakeReads, FakeTools};
use super::super::needs_collect::{Collector, Looked, Looking, Tools};

const WATCH: &str = "[oversight]\nenabled = true\nlevel = \"watch\"\n";

/// A time no minute's own look of the test hub reaches, so only the
/// test's reads take the sources.
fn later() -> DateTime<Utc> {
    Utc::now() + Duration::days(400)
}

fn mail(uid: u32, subject: &str, at: DateTime<Utc>, answered: bool) -> Value {
    json!({
        "uid": uid, "validity": 7, "account": "work", "sender": "Ann Lee <ann@client.example>",
        "subject": subject, "preview": "The landlord needs it back.", "date": at.to_rfc2822(),
        "answered": answered, "bulk": false
    })
}

fn inbox(t: &FakeTools, mails: Vec<Value>) {
    t.says(
        "email.accounts",
        json!({}),
        Ok(json!({"accounts": [{"account": "work", "username": "me@work.example"}]})),
    );
    t.says(
        "email.inbox",
        json!({"account": "work"}),
        Ok(json!({"messages": mails})),
    );
}

async fn read(
    crew: &CrewHub,
    boss: &str,
    t: &FakeTools,
    sources: &[SourceSetting],
    at: DateTime<Utc>,
) -> usize {
    read_with(crew, boss, &Email, t, sources, at).await
}

async fn read_with(
    crew: &CrewHub,
    boss: &str,
    collector: &dyn Collector,
    t: &FakeTools,
    sources: &[SourceSetting],
    at: DateTime<Utc>,
) -> usize {
    let items = crew.desk.store().items_not_closed(None).await.unwrap();
    crew.collect_with(
        boss,
        &[collector],
        Tools {
            invoke: t,
            owner: PERSON,
        },
        &FakeReads::yes_to(&["sign"]),
        &items,
        sources,
        at,
    )
    .await
}

async fn email_items(d: &Desk) -> Vec<OpenItem> {
    d.store()
        .items_not_closed(None)
        .await
        .unwrap()
        .into_iter()
        .filter(|i| i.dedupe_key.starts_with("email:"))
        .collect()
}

/// Two hubs reading at once read the mail once and make one item, its
/// card in the DM; read again later, nothing new is made; the person's
/// reply settles it as theirs, done away from Desk.
#[tokio::test(flavor = "multi_thread")]
async fn a_mail_that_asks_is_one_item_however_many_hubs_read_and_the_reply_settles_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", WATCH, &[]).await;
        let boss = overseer.agent_id.as_str().to_string();
        let at = later();
        let t = FakeTools::default();
        inbox(
            &t,
            vec![mail(40, "Can you sign the lease by Friday?", at, false)],
        );
        let sources = vec![default_setting(NeedsFrom::Email)];
        let (a, b) = tokio::join!(
            read(&crew, &boss, &t, &sources, at),
            read(&crew, &boss, &t, &sources, at)
        );
        assert_eq!(a + b, 1);
        assert_eq!(
            t.called("email.accounts").len(),
            1,
            "one hub read the source"
        );
        let items = email_items(&d).await;
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.dedupe_key, "email:work:7:40");
        assert_eq!(item.needs, Some(NeedsKind::Email));
        assert_eq!(item.source.as_deref(), Some("Email from Ann Lee"));
        assert_eq!(item.headline(), "Can you sign the lease by Friday?");
        eventually("its card in the DM", async || {
            d.store()
                .open_item(item.id)
                .await
                .unwrap()
                .filter(|i| i.anchor.is_some())
        })
        .await;

        assert_eq!(
            read(&crew, &boss, &t, &sources, at + Duration::minutes(1)).await,
            0,
            "not read again before its turn"
        );
        assert_eq!(t.called("email.accounts").len(), 1);
        assert_eq!(
            read(&crew, &boss, &t, &sources, at + Duration::minutes(6)).await,
            0
        );
        assert_eq!(email_items(&d).await.len(), 1, "nothing is made twice");

        inbox(
            &t,
            vec![mail(40, "Can you sign the lease by Friday?", at, true)],
        );
        read(&crew, &boss, &t, &sources, at + Duration::minutes(12)).await;
        let closed = d.store().open_item(item.id).await.unwrap().unwrap();
        assert_eq!(closed.state, OpenState::Closed);
        assert_eq!(
            closed.closed_why.as_deref(),
            Some(format!("{OUTSIDE_WHY}you replied.").as_str())
        );
    })
    .await;
}

/// A source that only fails, under a key of its own so the hub's own
/// minute looks leave its poll alone.
struct Failing;

#[async_trait::async_trait]
impl Collector for Failing {
    fn source(&self) -> NeedsFrom {
        NeedsFrom::Email
    }

    fn key(&self) -> &'static str {
        "failing:"
    }

    fn every(&self) -> Duration {
        Duration::minutes(5)
    }

    async fn look(&self, looking: Looking<'_>) -> Result<Looked, String> {
        looking.tools.call("failing.read", json!({})).await?;
        Ok(Looked::default())
    }
}

/// A source whose read fails waits longer each time, and is read again
/// once its wait is over.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_fails_backs_off() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, _llm) = overseeing(dir.path(), pool, "ok", WATCH, &[]).await;
        let boss = overseer.agent_id.as_str().to_string();
        let at = later();
        let t = FakeTools::default();
        t.says(
            "failing.read",
            json!({}),
            Err("the server didn't answer".into()),
        );
        let sources = vec![default_setting(NeedsFrom::Email)];
        let reads = |after: i64| {
            read_with(
                &crew,
                &boss,
                &Failing,
                &t,
                &sources,
                at + Duration::minutes(after),
            )
        };
        reads(0).await;
        reads(6).await;
        assert_eq!(
            t.called("failing.read").len(),
            2,
            "the first wait is its turn"
        );
        reads(12).await;
        assert_eq!(
            t.called("failing.read").len(),
            2,
            "after a second failure it waits twice as long"
        );
        reads(17).await;
        assert_eq!(t.called("failing.read").len(), 3);
    })
    .await;
}

/// Switched off, email isn't read, and its items close: nothing would
/// ever settle them.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_switched_off_reads_nothing_and_lets_its_items_go() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", WATCH, &[]).await;
        let boss = overseer.agent_id.as_str().to_string();
        let at = later();
        let t = FakeTools::default();
        inbox(
            &t,
            vec![mail(40, "Can you sign the lease by Friday?", at, false)],
        );
        let on = vec![default_setting(NeedsFrom::Email)];
        read(&crew, &boss, &t, &on, at).await;
        let item = email_items(&d).await.remove(0);
        let off = vec![SourceSetting {
            enabled: false,
            ..default_setting(NeedsFrom::Email)
        }];
        read(&crew, &boss, &t, &off, at + Duration::minutes(6)).await;
        assert_eq!(t.called("email.accounts").len(), 1, "not read while off");
        let closed = d.store().open_item(item.id).await.unwrap().unwrap();
        assert_eq!(closed.state, OpenState::Closed);
        assert_eq!(
            closed.closed_why.as_deref(),
            Some("Needs you stopped looking at email.")
        );
    })
    .await;
}
