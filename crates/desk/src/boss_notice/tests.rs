use std::sync::{Arc, Mutex};

use eyre::bail;
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;

use super::*;
use crate::crew::Party;
use crate::line::{Delivery, LineKind};
use crate::store::tests::record_fixture;
use crate::store::DeskStore;

/// Addresses every change to one boss, as a key naming it, written to
/// `probe_notices`; `failing` writes it and then fails.
struct Probe {
    listening: bool,
    failing: bool,
    addressed: Arc<Mutex<Vec<String>>>,
}

impl Probe {
    fn new(listening: bool, failing: bool) -> Arc<Self> {
        Arc::new(Self {
            listening,
            failing,
            addressed: Arc::default(),
        })
    }

    fn addressed(&self) -> Vec<String> {
        self.addressed.lock().unwrap().clone()
    }
}

/// The probe's boss, listening.
struct Listened {
    failing: bool,
    addressed: Arc<Mutex<Vec<String>>>,
}

struct Note {
    key: String,
    failing: bool,
}

#[async_trait]
impl Addressed for Note {
    async fn record(&self, tx: &Transaction<'_>) -> Result<()> {
        tx.execute("INSERT INTO probe_notices (key) VALUES ($1)", &[&self.key])
            .await?;
        if self.failing {
            bail!("the inbox is gone");
        }
        Ok(())
    }
}

#[async_trait]
impl BossNotices for Probe {
    async fn listening(&self) -> Option<Box<dyn Listening>> {
        self.listening.then(|| {
            Box::new(Listened {
                failing: self.failing,
                addressed: Arc::clone(&self.addressed),
            }) as Box<dyn Listening>
        })
    }
}

#[async_trait]
impl Listening for Listened {
    async fn address(&self, noticed: Noticed<'_>) -> Option<Box<dyn Addressed>> {
        let key = match noticed {
            Noticed::Session(c) => format!("session:{}", c.session.id),
            Noticed::Line(m) => format!("line:{}:{}", m.id, m.delivery.as_str()),
            Noticed::Charge(c) => format!("charge:{}", c.session),
        };
        self.addressed.lock().unwrap().push(key.clone());
        Some(Box::new(Note {
            key,
            failing: self.failing,
        }))
    }
}

async fn probed(s: &DeskStore, probe: &Arc<Probe>) {
    s.pool()
        .get()
        .await
        .unwrap()
        .batch_execute("CREATE TABLE IF NOT EXISTS probe_notices (key TEXT PRIMARY KEY)")
        .await
        .unwrap();
    s.notice_bosses_with(Arc::clone(probe) as Arc<dyn BossNotices>);
}

async fn recorded(s: &DeskStore) -> Vec<String> {
    s.pool()
        .get()
        .await
        .unwrap()
        .query("SELECT key FROM probe_notices ORDER BY key", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

fn finished(r: &crate::model::SessionRecord) -> SessionChange {
    SessionChange {
        session: SessionView::new(r, true, None, None),
        happened: vec![Happened::Finished],
        reply: Some("Done.".into()),
    }
}

fn tell(to: Uuid) -> LineMessage {
    LineMessage::new(
        Party::manager("desk", "Desk"),
        Party {
            kind: crate::crew::PartyKind::Session,
            id: to.to_string(),
            name: "acme-web".into(),
            engine: None,
            origin: None,
            turn: None,
        },
        LineKind::Tell,
        "Rebase first.".into(),
        0,
    )
}

#[tokio::test]
async fn a_sessions_change_and_its_notices_are_written_together() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let s = DeskStore::with_pool(pool).await.unwrap();
        let probe = Probe::new(true, false);
        probed(&s, &probe).await;
        let r = record_fixture("acme-web");
        s.put_noticed(&r, Some(&finished(&r))).await.unwrap();
        assert_eq!(s.get(r.id).await.unwrap(), Some(r.clone()));
        assert_eq!(recorded(&s).await, [format!("session:{}", r.id)]);

        let quiet = record_fixture("quiet");
        s.put(&quiet).await.unwrap();
        assert!(s.get(quiet.id).await.unwrap().is_some());
        assert_eq!(probe.addressed(), [format!("session:{}", r.id)]);
    })
    .await;
}

#[tokio::test]
async fn notices_that_cant_be_recorded_never_keep_the_change_from_being_written() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let s = DeskStore::with_pool(pool).await.unwrap();
        probed(&s, &Probe::new(true, true)).await;
        let r = record_fixture("acme-web");
        s.put_noticed(&r, Some(&finished(&r))).await.unwrap();
        assert_eq!(s.get(r.id).await.unwrap(), Some(r.clone()));
        let m = tell(r.id);
        s.put_line(&m).await.unwrap();
        let withdrawn = s.line_withdraw_queued(m.id).await.unwrap().unwrap();
        assert_eq!(withdrawn.delivery, Delivery::Withdrawn);
        assert_eq!(recorded(&s).await, Vec::<String>::new());
    })
    .await;
}

#[tokio::test]
async fn while_no_boss_listens_nothing_is_addressed() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let s = DeskStore::with_pool(pool).await.unwrap();
        let probe = Probe::new(false, false);
        probed(&s, &probe).await;
        let r = record_fixture("acme-web");
        s.put_noticed(&r, Some(&finished(&r))).await.unwrap();
        let m = tell(r.id);
        s.put_line(&m).await.unwrap();
        assert!(s.line_withdraw_queued(m.id).await.unwrap().is_some());
        assert_eq!(probe.addressed(), Vec::<String>::new());
        assert_eq!(recorded(&s).await, Vec::<String>::new());
    })
    .await;
}

#[tokio::test]
async fn a_line_row_changed_in_bulk_is_addressed_as_it_now_is_once_per_change() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let s = DeskStore::with_pool(pool).await.unwrap();
        let probe = Probe::new(true, false);
        probed(&s, &probe).await;
        let session = Uuid::new_v4();
        let (a, b) = (tell(session), tell(session));
        s.put_line(&a).await.unwrap();
        s.put_line(&b).await.unwrap();
        let withdrawn = s
            .line_withdraw_overseers(&session.to_string())
            .await
            .unwrap();
        assert_eq!(withdrawn.len(), 2);
        assert!(s
            .line_withdraw_overseers(&session.to_string())
            .await
            .unwrap()
            .is_empty());
        let mut keys = vec![
            format!("line:{}:queued", a.id),
            format!("line:{}:queued", b.id),
            format!("line:{}:withdrawn", a.id),
            format!("line:{}:withdrawn", b.id),
        ];
        keys.sort();
        assert_eq!(recorded(&s).await, keys);
    })
    .await;
}

#[tokio::test]
async fn an_answer_on_the_line_is_addressed_with_it() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let s = DeskStore::with_pool(pool).await.unwrap();
        let probe = Probe::new(true, false);
        probed(&s, &probe).await;
        let asker = tell(Uuid::new_v4()).to;
        let ask = LineMessage::new(
            asker.clone(),
            Party::you(),
            LineKind::Ask,
            "Which branch?".into(),
            0,
        );
        s.put_line(&ask).await.unwrap();
        let mut answer = LineMessage::new(Party::you(), asker, LineKind::Answer, "main".into(), 1);
        answer.in_reply_to = Some(ask.id);
        s.line_answer(ask.id, &answer, false)
            .await
            .unwrap()
            .unwrap();
        let mut keys = vec![
            format!("line:{}:{}", ask.id, ask.delivery.as_str()),
            format!("line:{}:{}", answer.id, answer.delivery.as_str()),
        ];
        keys.sort();
        assert_eq!(recorded(&s).await, keys);
    })
    .await;
}
