//! A boss that runs as one conversation, overseeing Acme, whose VEL-9 runs
//! on devbox (DW-868 H10): what devbox's sessions do and ask reaches it as
//! notices from its takes, never as a classic turn of its own; what it does
//! to them goes through the relay under devbox's grant, said in each
//! result; at Suggest it is a card here, never one on devbox.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use uuid::Uuid;
use workforce_desk::decision::DecisionKind;

use super::conversing::{conversing, heard, with_stores, Boss};
use super::*;
use crate::boss::store::NoticeKind;
use crate::desk_crew::relay::{RelayAnswer, RelayCall};
use crate::desk_crew::relayed_decide::{FRESH, HOLD, TAKE};
use crate::desk_crew::relayed_work::{NOTICES, WORK_TAKE};
use crate::desk_crew::served::ServedStatus;

/// Acme's boss, its level and switches as `level` and `act` say.
fn acme(level: &str, act: &str) -> String {
    format!(
        "[oversight]\nenabled = true\ngroup = \"acme\"\nlevel = \"{level}\"\n\
         runtime = \"conversation\"\nact = {{ {act} }}\n\n\
         [oversight.full]\nrepos = []\nworkflows = []\nbudget_usd_per_day = 25\n"
    )
}

/// What devbox's grant says of an interrupt.
const REFUSED: &str = "Acme's grant doesn't let you interrupt its sessions.";

/// devbox, as Desk's native side carries its calls: VEL-9 runs there for
/// the boss, asks it whether to ship and reports CI green; at Act fully it
/// leaves its request to the boss once, and, when it `holds`, holds a take
/// asked to as long as it was asked. Every call it was sent is kept.
struct Devbox {
    /// Its takes, each with when it came, by a clock that is never set back.
    takes: Arc<parking_lot::Mutex<Vec<(Instant, RelayCall)>>>,
    vel9: Uuid,
    ask: Uuid,
    report: Uuid,
    approval: Uuid,
    carried: Arc<parking_lot::Mutex<Vec<RelayCall>>>,
    /// What it leaves for the boss, handed until a take says it was taken.
    notes: Arc<parking_lot::Mutex<Vec<Value>>>,
    poller: tokio::task::JoinHandle<()>,
}

impl Devbox {
    fn start(crew: &Arc<CrewHub>, vel9: Uuid, holds: bool) -> Self {
        let takes: Arc<parking_lot::Mutex<Vec<(Instant, RelayCall)>>> = Arc::default();
        let came = Arc::clone(&takes);
        let (ask, report, approval) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let carried: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
        let notes: Arc<parking_lot::Mutex<Vec<Value>>> = Arc::default();
        let handed = Arc::new(AtomicBool::new(false));
        let taken = json!({
            "now": 0,
            "sessions": [{"id": vel9, "name": "VEL-9", "engine": "Claude Code",
                          "state": "asking", "wheel": "boss", "goal": "Ship VEL-9",
                          "folder": "/work/vel", "lastReply": "Built it."}],
            "events": [], "requests": [],
            "asks": [{"session": vel9, "hop": 0, "id": ask, "kind": "ask",
                      "inReplyTo": null, "text": "Ship VEL-9 now?"}],
        });
        let poller = {
            let (crew, carried, notes) =
                (Arc::clone(crew), Arc::clone(&carried), Arc::clone(&notes));
            tokio::spawn(async move {
                loop {
                    for c in crew.relay_take(Duration::from_millis(200)).await {
                        carried.lock().push(c.clone());
                        if c.tool == TAKE {
                            came.lock().push((Instant::now(), c.clone()));
                        }
                        let body = match c.tool.as_str() {
                            WORK_TAKE => {
                                let acked = c.input["taken"]
                                    .as_array()
                                    .is_some_and(|t| t.contains(&json!(report)));
                                let mut t = taken.clone();
                                t["reports"] = match acked {
                                    true => json!([]),
                                    false => json!([{"session": vel9, "hop": 0, "id": report,
                                                     "kind": "tell", "inReplyTo": null,
                                                     "text": "CI is green."}]),
                                };
                                t
                            }
                            TAKE => {
                                let in_force = c.input["inForce"] == true;
                                let decisions = match in_force
                                    && !handed.swap(true, Ordering::SeqCst)
                                {
                                    true => json!([{"decideId": Uuid::new_v4(),
                                        "prompt": format!("{} decide `psql $PROD_URL`", super::super::decide::MARK),
                                        "asking": {"session": vel9, "name": "VEL-9", "approval": approval,
                                                   "tool": "Bash", "detail": "psql $PROD_URL",
                                                   "class": "prod_read", "since": chrono::Utc::now()}}]),
                                    false => json!([]),
                                };
                                let mut t = json!({"full": in_force, "decisions": decisions,
                                       "countFrom": c.input["countFrom"], "spentUsd": 0.0});
                                notes.lock().retain(|n| {
                                    !c.input["notesTaken"]
                                        .as_array()
                                        .is_some_and(|t| t.contains(&n["id"]))
                                });
                                t["notes"] = json!(*notes.lock());
                                if let (true, Some(_)) = (holds, c.input.get("holdMs")) {
                                    t["held"] = json!(true);
                                }
                                t
                            }
                            "crew.interrupt" => json!({"error": REFUSED}),
                            _ => json!({"done": "done"}),
                        };
                        let status = match body.get("error") {
                            Some(_) => ServedStatus::Refused,
                            None => ServedStatus::Ok,
                        };
                        let held = body["held"] == true;
                        let hold = match proof_907::answers_after(&c, holds, held) {
                            Some(after) => Some(after),
                            None if held => c.input["holdMs"].as_u64().map(Duration::from_millis),
                            None => None,
                        };
                        let crew = Arc::clone(&crew);
                        tokio::spawn(async move {
                            if let Some(hold) = hold {
                                tokio::time::sleep(hold).await;
                            }
                            crew.relay_answer(c.id, RelayAnswer { status, body });
                        });
                    }
                }
            })
        };
        Self {
            takes,
            vel9,
            ask,
            report,
            approval,
            carried,
            notes,
            poller,
        }
    }

    fn sent(&self, tool: &str) -> Vec<RelayCall> {
        self.carried
            .lock()
            .iter()
            .filter(|c| c.tool == tool)
            .cloned()
            .collect()
    }

    fn named(&self) -> String {
        format!("devbox/{}", self.vel9)
    }
}

impl Drop for Devbox {
    fn drop(&mut self) {
        self.poller.abort();
    }
}

/// Acme's conversing boss at `level` with `act`, VEL-9 on devbox in Acme:
/// the boss, its oversight here, and VEL-9.
async fn acme_boss(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
    store: Arc<dyn crate::boss::BossStore>,
    level: &str,
    act: &str,
) -> (Boss, workforce_common::oversight::Oversight, Uuid) {
    let vel9 = Uuid::new_v4();
    let (b, o) = acme_boss_running(dir, pool, store, (level, act), vel9).await;
    (b, o, vel9)
}

/// [`acme_boss`], the session it runs on devbox being `vel9`.
pub(super) async fn acme_boss_running(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
    store: Arc<dyn crate::boss::BossStore>,
    (level, act): (&str, &str),
    vel9: Uuid,
) -> (Boss, workforce_common::oversight::Oversight) {
    let b = Boss::in_scope(dir, pool, store, &acme(level, act), "acme").await;
    b.overseer
        .sessions
        .get_or_create(DESK_CHANNEL, PERSON, "desk")
        .unwrap();
    b.d.change_layout(|l| l.create("acme", "Acme", &[format!("session:devbox/{vel9}")], None))
        .await
        .unwrap();
    let (_, o) = eventually("Acme's boss", async || {
        b.crew
            .overseer_for(&workforce_common::oversight::Scope::Group("acme".into()))
    })
    .await;
    b.crew.tooled(&b.overseer).await;
    (b, o)
}

/// [`acme_boss`], devbox carried.
async fn acme_on_devbox(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
    store: Arc<dyn crate::boss::BossStore>,
    level: &str,
    act: &str,
) -> (Boss, Devbox) {
    acme_on(dir, pool, store, level, act, false).await
}

/// [`acme_on_devbox`], devbox holding a take when asked to if it `holds`.
async fn acme_on(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
    store: Arc<dyn crate::boss::BossStore>,
    level: &str,
    act: &str,
    holds: bool,
) -> (Boss, Devbox) {
    let (b, _, vel9) = acme_boss(dir, pool, store, level, act).await;
    let devbox = Devbox::start(&b.crew, vel9, holds);
    eventually("Desk relaying", async || b.crew.relaying().then_some(())).await;
    (b, devbox)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_devbox_sessions_question_reaches_the_boss_as_a_notice_and_its_answer_goes_back_by_the_relay(
) {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on_devbox(
            dir.path(),
            pool,
            store,
            "act",
            "nudge = true, answer_sessions = true",
        )
        .await;
        let asked = eventually("the question's notice", async || {
            b.notices()
                .await
                .into_iter()
                .find(|n| n.kind == NoticeKind::Asked)
        })
        .await;
        assert_eq!(asked.dedupe, format!("asked:{}", devbox.ask));
        assert_eq!(asked.about, Some(format!("session:{}", devbox.named())));
        assert_eq!(asked.source, "machine:devbox");
        assert!(asked.text.contains("Ship VEL-9 now?"), "{}", asked.text);
        assert!(
            devbox
                .sent(WORK_TAKE)
                .iter()
                .all(|c| c.input[NOTICES] == true && c.group == "acme"),
            "it takes for notices"
        );
        // Its report is acknowledged once it was kept, and told once.
        eventually("the report acknowledged", async || {
            devbox
                .sent(WORK_TAKE)
                .iter()
                .any(|c| c.input["taken"] == json!([devbox.report]))
                .then_some(())
        })
        .await;
        let takes = devbox.sent(WORK_TAKE).len();
        eventually("more takes", async || {
            (devbox.sent(WORK_TAKE).len() > takes + 2).then_some(())
        })
        .await;
        let notices = b.notices().await;
        let told: Vec<_> = notices
            .iter()
            .filter(|n| n.dedupe == format!("told:{}", devbox.report))
            .collect();
        assert_eq!(told.len(), 1, "{notices:?}");
        assert_eq!(
            notices
                .iter()
                .filter(|n| n.kind == NoticeKind::Asked)
                .count(),
            1,
            "a question handed on every take is one notice"
        );
        assert!(
            b.overseer
                .sessions
                .list(Some(&format!("desk:line:{}", devbox.named())), 1)
                .unwrap()
                .is_empty(),
            "no classic turn of its own on the machine session's line"
        );

        let answered = b
            .call(
                "crew.send",
                json!({"session_id": devbox.named(), "reply_to": devbox.ask.to_string(),
                       "message": "Yes, ship it.", "reason": "CI is green."}),
            )
            .await;
        assert!(answered.is_ok(), "{answered:?}");
        let [nudge] = devbox.sent("crew.nudge").try_into().unwrap();
        assert_eq!(nudge.machine, "devbox");
        assert_eq!(nudge.group, "acme");
        assert_eq!(nudge.input["session_id"], json!(devbox.vel9.to_string()));
        assert_eq!(nudge.input["reply_to"], json!(devbox.ask.to_string()));
        assert_eq!(nudge.input["message"], "Yes, ship it.");

        // Read through the relay too.
        let read = b
            .call("crew.read", json!({"session_id": devbox.named()}))
            .await;
        assert!(read.is_ok(), "{read:?}");
        assert_eq!(
            devbox.sent("crew.history")[0].input["session_id"],
            json!(devbox.vel9.to_string())
        );
    })
    .await;
}

/// The takes devbox is sent at Act fully, holding them or not as `holds`
/// says, from the first it is asked to hold, once the times between them
/// are `enough`, within 30 s; and those times, by when each came.
async fn takes_at_act_fully(
    holds: bool,
    enough: fn(&[Duration]) -> bool,
) -> (Vec<Duration>, Vec<RelayCall>) {
    let taken = Arc::new(parking_lot::Mutex::new(None));
    let kept = Arc::clone(&taken);
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on(dir.path(), pool, store, "full", "", holds).await;
        b.crew.read_spent_today(&b.crew.overseers()).await;
        let since = Instant::now();
        let took = loop {
            let (came, takes): (Vec<Instant>, Vec<RelayCall>) = devbox
                .takes
                .lock()
                .iter()
                .skip_while(|(_, c)| c.input.get("holdMs").is_none())
                .cloned()
                .unzip();
            let apart: Vec<Duration> = came.windows(2).map(|w| w[1] - w[0]).collect();
            if enough(&apart) {
                break (apart, takes);
            }
            assert!(
                since.elapsed() < Duration::from_secs(30),
                "holding its takes: {holds}, taken from at {apart:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        *kept.lock() = Some(took);
    })
    .await;
    let taken = taken.lock().take();
    taken.expect("taken")
}

/// Between how often a machine that doesn't hold its takes is taken from,
/// about every second, and one that does, about every [`HOLD`].
const BETWEEN: Duration = Duration::from_secs(2);
const _: () = assert!(BETWEEN.as_millis() < HOLD.as_millis());

/// Judged by the time between takes, four in a row together, not by how
/// many come in a while. A take delivered late lengthens the time before
/// it and can shorten the one after, where one sent late moves the next
/// with it: so one time alone says little, and four together leave room
/// for about 2 s of delay either way.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_holds_its_take_is_taken_from_about_every_hold_not_every_second() {
    let (apart, takes) = takes_at_act_fully(true, |apart| apart.len() >= 4).await;
    let held: Duration = apart.iter().sum();
    assert!(
        held >= BETWEEN * apart.len() as u32,
        "taken from at {apart:?}"
    );
    assert!(
        held < FRESH * apart.len() as u32,
        "so rarely that the home's word lapses between takes: {apart:?}"
    );
    assert!(
        takes
            .iter()
            .all(|c| c.input["inForce"] == true && c.input.get("holdMs").is_some()),
        "each still says Act fully is in force, and asks to be held"
    );
    // Taken from as rarely as one that holds, no four would be so close.
    takes_at_act_fully(false, |apart| {
        apart
            .windows(4)
            .any(|four| four.iter().sum::<Duration>() < BETWEEN * 4)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relayed_request_left_to_the_boss_is_a_notice_it_decides_through_the_relay() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on_devbox(dir.path(), pool, store, "full", "").await;
        b.crew.read_spent_today(&b.crew.overseers()).await;
        let request = eventually("the request's notice", async || {
            b.notices()
                .await
                .into_iter()
                .find(|n| n.kind == NoticeKind::Request)
        })
        .await;
        assert_eq!(request.dedupe, format!("request:{}", devbox.approval));
        assert_eq!(request.about, Some(format!("session:{}", devbox.named())));
        assert!(request.text.contains("psql $PROD_URL"), "{}", request.text);

        let decided = b
            .call(
                "crew.decide",
                json!({"session_id": devbox.named(), "approval_id": devbox.approval.to_string(),
                       "decision": "allow", "reason": "It only reads."}),
            )
            .await;
        assert!(decided.is_ok(), "{decided:?}");
        let [approve] = devbox.sent("crew.approve").try_into().unwrap();
        assert_eq!(approve.group, "acme");
        assert_eq!(approve.input["session_id"], json!(devbox.vel9.to_string()));
        assert_eq!(
            approve.input["approval_id"],
            json!(devbox.approval.to_string())
        );
        assert_eq!(
            approve.input["held_jobs"],
            json!([]),
            "the jobs kept here, for devbox to compare it with"
        );
    })
    .await;
}

/// A request left with no decision call deciding it is a notice of the
/// boss's own, once, with why; the person's DM says it once a reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_no_decision_call_settled_is_a_notice_that_says_why_and_how_to_decide_it() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on_devbox(dir.path(), pool, store, "full", "").await;
        b.crew.read_spent_today(&b.crew.overseers()).await;
        let why = "I couldn't decide it, as its home's link went down. It's yours to answer";
        let note = |approval: Uuid, told: bool| {
            json!({"id": Uuid::new_v4(), "kind": "waits", "session": "VEL-9",
                   "ask": "`gh pr merge 7`", "why": why,
                   "of": {"session": devbox.vel9, "approval": approval, "told": told}})
        };
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        devbox
            .notes
            .lock()
            .extend([note(first, false), note(second, true)]);
        eventually("both taken", async || {
            devbox.notes.lock().is_empty().then_some(())
        })
        .await;
        let left: Vec<_> = b
            .notices()
            .await
            .into_iter()
            .filter(|n| n.dedupe.starts_with("left:"))
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        for approval in [first, second] {
            let n = left
                .iter()
                .find(|n| n.text.contains(&approval.to_string()))
                .expect("its notice");
            assert_eq!(n.kind, NoticeKind::Request);
            assert_eq!(n.about, Some(format!("session:{}", devbox.named())));
            assert!(n.text.contains("its home's link went down"), "{}", n.text);
            assert!(n.text.contains("crew.decide"), "{}", n.text);
        }
    })
    .await;
}

/// Heard before the boss has a conversation, such a request is said to be
/// taken by none of the takes until it has one, which then holds it.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_left_of_a_request_waits_for_the_bosss_first_conversation() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        // Its conversation is the main one: Acme's isn't begun.
        let main = crate::boss::BossKey::MAIN;
        let b = Boss::in_scope(
            dir.path(),
            pool,
            Arc::clone(&store),
            &acme("full", ""),
            main,
        )
        .await;
        b.overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        let vel9 = Uuid::new_v4();
        b.d.change_layout(|l| l.create("acme", "Acme", &[format!("session:devbox/{vel9}")], None))
            .await
            .unwrap();
        let devbox = Devbox::start(&b.crew, vel9, false);
        b.crew.read_spent_today(&b.crew.overseers()).await;
        devbox.notes.lock().push(
            json!({"id": Uuid::new_v4(), "kind": "waits", "session": "VEL-9",
                   "ask": "`gh pr merge 7`", "why": "its home's link went down",
                   "of": {"session": vel9, "approval": Uuid::new_v4(), "told": true}}),
        );
        let takes = |n: usize| {
            eventually("takes", {
                let devbox = &devbox;
                async move || (devbox.sent(TAKE).len() >= n).then_some(())
            })
        };
        takes(3).await;
        assert_eq!(devbox.notes.lock().len(), 1, "not said to be taken");
        let key = crate::boss::BossKey {
            scope: "acme".into(),
            ..crate::boss::BossKey::main("desk", PERSON)
        };
        let c = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        eventually("taken", async || {
            devbox.notes.lock().is_empty().then_some(())
        })
        .await;
        let kept = store.pending(c.id, 100).await.unwrap();
        assert!(
            kept.iter().any(|n| n.notice.dedupe.starts_with("left:")),
            "{kept:?}"
        );
    })
    .await;
}

/// The person's accept of a card allowing a devbox session's request sends
/// the jobs kept here too, as the boss's own allow does.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_allowing_a_devbox_sessions_request_carries_the_jobs_kept_here() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on_devbox(dir.path(), pool, store, "suggest", "").await;
        let carded = b
            .call(
                "crew.decide",
                json!({"session_id": devbox.named(), "approval_id": devbox.approval.to_string(),
                       "decision": "allow", "reason": "Its checks passed."}),
            )
            .await
            .unwrap();
        let card =
            b.d.store()
                .suggestions(10)
                .await
                .unwrap()
                .into_iter()
                .find(|c| c.id == carded["card"].as_str().unwrap())
                .unwrap();
        b.crew.accept(&card).await.unwrap();
        let [approve] = devbox.sent("crew.approve").try_into().unwrap();
        assert_eq!(approve.input["held_jobs"], json!([]));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_devboxs_grant_doesnt_hold_is_refused_in_words_and_never_sent() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on_devbox(dir.path(), pool, store, "act", "nudge = true").await;
        let outside = format!("devbox/{}", Uuid::new_v4());
        let refused = b
            .call(
                "crew.send",
                json!({"session_id": outside, "message": "Rebase.", "reason": "Behind main."}),
            )
            .await
            .unwrap_err();
        assert!(refused.contains("Acme"), "{refused}");
        assert!(devbox.sent("crew.nudge").is_empty(), "never sent");
        assert!(
            b.decisions()
                .await
                .iter()
                .any(|d| d.kind == DecisionKind::Refused && d.why == refused),
            "recorded as refused"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn at_suggest_a_machine_call_is_a_card_here_and_accepting_it_relays_it_as_the_persons() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on_devbox(dir.path(), pool, store, "suggest", "nudge = true").await;
        let carded = b
            .call(
                "crew.send",
                json!({"session_id": devbox.named(), "message": "Rebase on main.",
                       "reason": "Behind main."}),
            )
            .await
            .unwrap();
        assert!(
            carded["said"]
                .as_str()
                .unwrap()
                .starts_with("Suggested to the person (card "),
            "{carded}"
        );
        assert!(devbox.sent("crew.nudge").is_empty(), "nothing done yet");
        let card =
            b.d.store()
                .suggestions(10)
                .await
                .unwrap()
                .into_iter()
                .find(|c| c.id == carded["card"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            card.text,
            format!("Tell {}: Rebase on main.", devbox.named())
        );
        let [row] = b.rows_carrying(&card.id).await.try_into().unwrap();
        assert_eq!(
            row.desk.and_then(|d| d.delivery),
            Some(workforce_common::channels::desk::DeliveryKind::Question),
            "its own row in the DM, never a notice"
        );
        b.crew.accept(&card).await.unwrap();
        let [nudge] = devbox.sent("crew.nudge").try_into().unwrap();
        assert_eq!(nudge.input["session_id"], json!(devbox.vel9.to_string()));
        assert_eq!(
            nudge.input["reason"], "Behind main. (the person accepted it in Desk)",
            "devbox serves no call without its reason"
        );
        assert_eq!(nudge.level, workforce_common::oversight::Level::Act);
        assert_eq!(nudge.act["nudge"], true);
        let mut done = card;
        done.state = SuggestionState::Done;
        b.crew.card_answered(&done).await;
        let told = eventually("the card's answer", async || {
            b.notices()
                .await
                .into_iter()
                .find(|n| n.kind == NoticeKind::PersonElsewhere)
        })
        .await;
        assert_eq!(told.about, Some(format!("session:{}", devbox.named())));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_take_heard_on_two_replicas_is_each_notice_once() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, o, vel9) = acme_boss(dir.path(), pool, store, "act", "nudge = true").await;
        let (ask, report) = (Uuid::new_v4(), Uuid::new_v4());
        let line = |id: Uuid, kind: &str, text: &str| {
            json!([{"session": vel9, "hop": 0, "id": id, "kind": kind, "inReplyTo": null, "text": text}])
        };
        let t: crate::desk_crew::relayed_work::Taken = serde_json::from_value(json!({
            "now": 0, "requests": [],
            "sessions": [{"id": vel9, "name": "VEL-9", "engine": "Claude Code", "state": "working",
                          "wheel": "boss", "goal": "Ship VEL-9", "folder": "/work/vel"}],
            "events": [{"id": "e-1", "subject": vel9, "line": "VEL-9 failed", "kind": "failed"}],
            "asks": line(ask, "ask", "Ship VEL-9 now?"),
            "reports": line(report, "tell", "CI is green."),
        }))
        .unwrap();
        let k = ("devbox".to_string(), "acme".to_string());
        let replicas: [crate::desk_crew::relayed_work::Pumps; 2] = Default::default();
        for pumps in replicas.iter().chain(replicas.iter()) {
            b.crew.machine_noticed(&b.overseer, &o, &k, &t, pumps).await;
        }
        let mut kinds: Vec<_> = b.notices().await.into_iter().map(|n| n.dedupe).collect();
        kinds.sort();
        let mut want = vec![
            format!("asked:{ask}"),
            format!("failed:devbox/{vel9}:e-1"),
            format!("told:{report}"),
        ];
        want.sort();
        assert_eq!(kinds, want, "one row each, whichever replica heard it");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_devbox_refuses_is_said_in_words_and_recorded_as_refused() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on_devbox(dir.path(), pool, store, "act", "interrupt = true").await;
        let refused = b
            .call(
                "crew.control",
                json!({"action": "interrupt", "session_id": devbox.named(),
                       "reason": "It went the wrong way."}),
            )
            .await
            .unwrap_err();
        assert!(refused.starts_with("Not sent: "), "{refused}");
        assert!(refused.contains(REFUSED), "{refused}");
        assert_eq!(devbox.sent("crew.interrupt").len(), 1);
        assert!(
            b.decisions()
                .await
                .iter()
                .any(|d| d.kind == DecisionKind::Refused && d.why == refused),
            "recorded as refused"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_whose_notices_werent_kept_is_read_again_and_its_reports_left_unacknowledged() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let sql = pool.clone();
        let (b, o, vel9) = acme_boss(dir.path(), pool, store, "act", "nudge = true").await;
        let report = Uuid::new_v4();
        let t: crate::desk_crew::relayed_work::Taken = serde_json::from_value(json!({
            "now": 0, "requests": [], "asks": [],
            "after": {"at": chrono::Utc::now(), "id": "e-1"},
            "sessions": [{"id": vel9, "name": "VEL-9", "engine": "Claude Code", "state": "working",
                          "wheel": "boss", "goal": "Ship VEL-9", "folder": "/work/vel"}],
            "events": [{"id": "e-1", "subject": vel9, "line": "VEL-9 finished", "kind": "finished"}],
            "reports": [{"session": vel9, "hop": 0, "id": report, "kind": "tell",
                         "inReplyTo": null, "text": "CI is green."}],
        }))
        .unwrap();
        let k = ("devbox".to_string(), "acme".to_string());
        let pumps = crate::desk_crew::relayed_work::Pumps::default();
        let run = |statement: &'static str| {
            let sql = sql.clone();
            async move {
                sql.get()
                    .await
                    .unwrap()
                    .batch_execute(statement)
                    .await
                    .unwrap()
            }
        };
        let read = |pumps: &crate::desk_crew::relayed_work::Pumps| {
            pumps
                .lock()
                .get(&k)
                .map(|p| (p.cursor.clone(), p.acked.clone()))
        };

        run("ALTER TABLE boss.inbox ADD CONSTRAINT held CHECK (false) NOT VALID").await;
        b.crew.machine_noticed(&b.overseer, &o, &k, &t, &pumps).await;
        assert_eq!(read(&pumps), Some((None, Vec::new())), "read again, nothing acknowledged");
        assert!(b.notices().await.is_empty());

        run("ALTER TABLE boss.inbox DROP CONSTRAINT held").await;
        b.crew.machine_noticed(&b.overseer, &o, &k, &t, &pumps).await;
        assert_eq!(read(&pumps), Some((t.after.clone(), vec![report])));
        assert_eq!(b.notices().await.len(), 2);
    })
    .await;
}

/// A ticket in Doing whose session this Desk no longer runs but a machine's
/// take says runs there is no orphan, whatever its other grants' takes say;
/// once that grant's takes stop carrying it, it is told.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_whose_session_runs_on_a_machine_is_no_orphan() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(
            dir.path(),
            pool,
            store,
            "[oversight]\nenabled = true\nlevel = \"act\"\nruntime = \"conversation\"\n\
             act = { nudge = true }\nwake = { quiet_minutes = 10 }\n",
        )
        .await;
        b.overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::notices::install(&b.crew, b.crew.bosses().unwrap());
        let (_, o) = b
            .crew
            .conversing()
            .into_iter()
            .find(|(s, _)| s.agent_id.as_str() == "desk")
            .unwrap();
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        crate::desk_crew::tests::ticket_doing(&b.d, "Retry budget", s.id).await;
        b.d.end(s.id, Some(By::you())).await.unwrap();
        let take = |sessions: serde_json::Value| -> crate::desk_crew::relayed_work::Taken {
            serde_json::from_value(json!({
                "now": 0, "requests": [], "events": [], "asks": [], "reports": [],
                "sessions": sessions,
            }))
            .unwrap()
        };
        let k = ("devbox".to_string(), "acme".to_string());
        let pumps = crate::desk_crew::relayed_work::Pumps::default();
        let swept = b.crew.conversation_notices().unwrap();
        let orphans = async || {
            b.notices()
                .await
                .into_iter()
                .filter(|n| n.kind == NoticeKind::Quiet)
                .count()
        };
        tokio::time::sleep(Duration::from_millis(1_500)).await;

        let running = take(
            json!([{"id": s.id, "name": "acme-web", "engine": "Claude Code",
                                   "state": "working", "wheel": "boss", "goal": "Retry budget",
                                   "folder": "/work/acme"}]),
        );
        b.crew
            .machine_noticed(&b.overseer, &o, &k, &running, &pumps)
            .await;
        swept.sweep().await;
        assert_eq!(orphans().await, 0, "its session runs on devbox");
        let other = ("devbox".to_string(), "docs".to_string());
        b.crew
            .machine_noticed(&b.overseer, &o, &other, &take(json!([])), &pumps)
            .await;
        swept.sweep().await;
        assert_eq!(
            orphans().await,
            0,
            "a take under another grant on devbox says nothing of this one's"
        );

        b.crew
            .machine_noticed(&b.overseer, &o, &k, &take(json!([])), &pumps)
            .await;
        swept.sweep().await;
        swept.sweep().await;
        assert_eq!(orphans().await, 1, "devbox no longer runs it");
    })
    .await;
}

/// The person asks to close VEL-9 on devbox, then to clean up: each goes to
/// devbox by the relay, carrying their ask, and devbox's answer is said;
/// the cleanup asks devbox to close every session the boss has there.
#[tokio::test(flavor = "multi_thread")]
async fn a_close_the_person_asked_for_of_a_devbox_session_goes_there_and_so_does_a_cleanup() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on_devbox(dir.path(), pool, store, "act", "").await;
        let reason = "The person asked to clean up devbox.";

        let closed = b
            .call(
                "crew.control",
                json!({"action": "close", "session_id": devbox.named(), "person_asked": true,
                       "reason": reason}),
            )
            .await;
        assert!(closed.is_ok(), "{closed:?}");
        let [one] = devbox
            .sent(crate::desk_crew::closing::TOOL)
            .try_into()
            .unwrap();
        assert_eq!(
            (one.machine.as_str(), one.group.as_str()),
            ("devbox", "acme")
        );
        assert_eq!(one.input["session_id"], json!(devbox.vel9.to_string()));
        assert_eq!(one.input["person_asked"], true);

        let cleaned = b
            .call(
                "crew.control",
                json!({"action": "close", "person_asked": true, "reason": reason}),
            )
            .await
            .unwrap();
        assert_eq!(cleaned["machines"][0]["machine"], "devbox", "{cleaned}");
        assert!(cleaned["machines"][0].get("done").is_some(), "{cleaned}");
        let sent = devbox.sent(crate::desk_crew::closing::TOOL);
        let cleanup = sent.last().unwrap();
        assert_eq!(cleanup.group, "acme");
        assert_eq!(cleanup.input.get("session_id"), None);
        assert_eq!(cleanup.input["person_asked"], true);
    })
    .await;
}

/// VEL-9 on devbox sits in Notes, a sidebar group with no boss of its own,
/// so no grant there holds it for the main boss. The person's own ask to
/// close it goes to devbox all the same, as theirs; the boss's word alone
/// that they asked, and anything else it would do to it, is refused here
/// and never sent, before and after.
#[tokio::test(flavor = "multi_thread")]
async fn the_persons_close_of_a_devbox_session_no_grant_holds_goes_there_and_nothing_else_does() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(
            dir.path(),
            pool,
            store,
            &conversing("act", "nudge = true, interrupt = true"),
        )
        .await;
        let vel9 = Uuid::new_v4();
        b.d.change_layout(|l| l.create("notes", "Notes", &[format!("session:devbox/{vel9}")], None))
            .await
            .unwrap();
        let devbox = Devbox::start(&b.crew, vel9, false);
        eventually("Desk relaying", async || b.crew.relaying().then_some(())).await;
        let close = json!({"action": "close", "session_id": devbox.named(), "person_asked": true,
                           "reason": "The person asked to close VEL-9."});
        let others = [
            (
                "crew.send",
                json!({"session_id": devbox.named(), "message": "Rebase.", "reason": "Behind main."}),
            ),
            (
                "crew.control",
                json!({"action": "interrupt", "session_id": devbox.named(), "reason": "Stuck."}),
            ),
            (
                "crew.control",
                json!({"action": "stop", "session_id": devbox.named(), "reason": "Done."}),
            ),
        ];
        let unsent = |devbox: &Devbox| {
            ["crew.nudge", "crew.interrupt", "crew.stop"]
                .iter()
                .all(|t| devbox.sent(t).is_empty())
        };

        let claimed = b.call("crew.control", close.clone()).await;
        assert!(claimed.is_err(), "{claimed:?}");
        assert!(devbox.sent(crate::desk_crew::closing::TOOL).is_empty());
        for (tool, input) in &others {
            let refused = b.call(tool, input.clone()).await;
            assert!(refused.is_err(), "{tool}: {refused:?}");
        }
        assert!(unsent(&devbox));

        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        heard(&b.store, &c, "dm:m1", "Close VEL-9 on devbox.").await;
        let closed = b.call("crew.control", close).await;
        assert!(closed.is_ok(), "{closed:?}");
        let [one] = devbox
            .sent(crate::desk_crew::closing::TOOL)
            .try_into()
            .unwrap();
        assert_eq!(
            (one.machine.as_str(), one.group.as_str()),
            ("devbox", crate::desk_crew::relay::PERSONS_CLOSE)
        );
        assert_eq!(one.input["session_id"], json!(vel9.to_string()));
        assert_eq!(one.input["person_asked"], true);

        for (tool, input) in &others {
            let refused = b.call(tool, input.clone()).await;
            assert!(refused.is_err(), "{tool}: {refused:?}");
        }
        assert!(unsent(&devbox));
    })
    .await;
}

/// Acme's boss keeps to Acme: the person's ask to close a session outside
/// it, on devbox or here, is refused and never sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_bosss_close_the_person_asked_for_stays_inside_its_group() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (b, devbox) = acme_on_devbox(dir.path(), pool, store, "act", "").await;
        let here = new_session(&b.d, dir.path(), "loose").await;
        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        heard(&b.store, &c, "dm:m1", "Close those sessions.").await;
        for outside in [format!("devbox/{}", Uuid::new_v4()), here.id.to_string()] {
            let refused = b
                .call(
                    "crew.control",
                    json!({"action": "close", "session_id": outside, "person_asked": true,
                           "reason": "The person asked to close it."}),
                )
                .await;
            assert!(refused.is_err(), "{outside}: {refused:?}");
        }
        assert!(devbox.sent(crate::desk_crew::closing::TOOL).is_empty());
        assert!(b
            .d
            .view(here.id)
            .is_ok_and(|v| v.state != workforce_desk::model::SessionState::Closed));
    })
    .await;
}

/// Proof only, never to be merged: #907's test, the one it replaces and
/// itself before its review, with how soon devbox answers takes set per
/// test. Each test is a process of its own, as nextest runs them.
mod proof_907 {
    use std::sync::OnceLock;

    use super::*;

    static TIMING: OnceLock<Timing> = OnceLock::new();

    #[derive(Debug, Clone, Copy)]
    enum Timing {
        /// A machine that doesn't hold is slow to answer: polled about each
        /// 1.5 s.
        Slow,
        /// As slow to answer as one that holds: polled as rarely.
        TooRarely,
        /// It answers its first take asked to be held at once, and those
        /// after as [`Self::TooRarely`].
        SoonOnce,
        /// A machine that holds lets each take go after a second: polled
        /// about as often as one that doesn't.
        TooOften,
    }

    fn set(timing: Timing) {
        TIMING.set(timing).expect("a process for each test");
    }

    /// How long devbox, which `holds` or not, takes to answer the take `c`,
    /// `held` or not, when the test sets it.
    pub(super) fn answers_after(c: &RelayCall, holds: bool, held: bool) -> Option<Duration> {
        static SOON: AtomicBool = AtomicBool::new(false);
        let timing = TIMING.get().filter(|_| c.tool == TAKE)?;
        match timing {
            Timing::Slow => (!holds).then_some(Duration::from_millis(1_300)),
            Timing::TooRarely => (!holds).then_some(HOLD),
            Timing::SoonOnce => {
                let asked = !holds && c.input.get("holdMs").is_some();
                (asked && SOON.swap(true, Ordering::SeqCst)).then_some(HOLD)
            }
            Timing::TooOften => held.then_some(Duration::from_secs(1)),
        }
    }

    /// #907's test, run as it is.
    mod new_test {
        use super::*;

        fn the_test() {
            a_machine_that_holds_its_take_is_taken_from_about_every_hold_not_every_second();
        }

        #[test]
        fn meant_to_pass_with_slow_polls() {
            set(Timing::Slow);
            the_test();
        }

        #[test]
        fn meant_to_fail_polled_too_rarely() {
            set(Timing::TooRarely);
            the_test();
        }

        #[test]
        fn meant_to_fail_polled_soon_once_then_too_rarely() {
            set(Timing::SoonOnce);
            the_test();
        }

        #[test]
        fn meant_to_fail_polled_too_often() {
            set(Timing::TooOften);
            the_test();
        }

        #[test]
        fn meant_to_pass_unchanged_1() {
            the_test();
        }

        #[test]
        fn meant_to_pass_unchanged_2() {
            the_test();
        }

        #[test]
        fn meant_to_pass_unchanged_3() {
            the_test();
        }

        #[test]
        fn meant_to_pass_unchanged_4() {
            the_test();
        }

        #[test]
        fn meant_to_pass_unchanged_5() {
            the_test();
        }
    }

    /// The test as it was at bf75747ad, before its review.
    mod before_review {
        use super::*;

        /// The takes the Mac sends devbox at Act fully, holding them or not as
        /// `holds` says, from the first it asks it to hold, once the times between
        /// them are `enough`; and those times, by when the Mac sent each.
        async fn takes_at_act_fully(
            holds: bool,
            enough: fn(&[Duration]) -> bool,
        ) -> (Vec<Duration>, Vec<RelayCall>) {
            let taken = Arc::new(parking_lot::Mutex::new(None));
            let kept = Arc::clone(&taken);
            with_stores(|pool, store| async move {
                let dir = tempfile::tempdir().unwrap();
                let (b, devbox) = acme_on(dir.path(), pool, store, "full", "", holds).await;
                b.crew.read_spent_today(&b.crew.overseers()).await;
                let took = eventually("the takes", async || {
                    let takes: Vec<RelayCall> = devbox
                        .sent(TAKE)
                        .into_iter()
                        .skip_while(|c| c.input.get("holdMs").is_none())
                        .collect();
                    let sent: Vec<u64> = takes
                        .iter()
                        .map(|c| c.input["sentAt"].as_u64().unwrap())
                        .collect();
                    let apart: Vec<Duration> = sent
                        .windows(2)
                        .map(|w| Duration::from_millis(w[1].saturating_sub(w[0])))
                        .collect();
                    enough(&apart).then_some((apart, takes))
                })
                .await;
                *kept.lock() = Some(took);
            })
            .await;
            let taken = taken.lock().take();
            taken.expect("taken")
        }

        /// Judged by the time between takes, never by how many come in a while: a
        /// busy machine makes a take late, never early. One that isn't held is due
        /// a second after the last, and a held one a `HOLD` after: `BETWEEN` is
        /// between the two.
        #[tokio::test(flavor = "multi_thread")]
        async fn meant_to_pass_polled_soon_once_then_too_rarely() {
            set(Timing::SoonOnce);
            const BETWEEN: Duration = Duration::from_secs(2);
            const _: () = assert!(BETWEEN.as_millis() < HOLD.as_millis());
            // Four together: a first take late to be sent shortens only the first.
            let (apart, takes) = takes_at_act_fully(true, |apart| apart.len() >= 4).await;
            let held: Duration = apart.iter().sum();
            assert!(
                held >= BETWEEN * apart.len() as u32,
                "taken from at {apart:?}"
            );
            assert!(
                takes
                    .iter()
                    .all(|c| c.input["inForce"] == true && c.input.get("holdMs").is_some()),
                "each still says Act fully is in force, and asks to be held"
            );
            // Taken from as rarely as one that holds, it would have no two so close.
            takes_at_act_fully(false, |apart| apart.iter().any(|a| *a < BETWEEN)).await;
        }
    }

    /// The test #907 replaces, as on main.
    mod old_test {
        use super::*;

        /// How many takes the Mac sends devbox, holding them or not as `holds`
        /// says, over 5 s at Act fully once it asks devbox to hold one.
        async fn takes_at_act_fully(holds: bool) -> (usize, Vec<RelayCall>) {
            let window = Duration::from_secs(5);
            let counted = Arc::new(parking_lot::Mutex::new(None));
            let kept = Arc::clone(&counted);
            with_stores(|pool, store| async move {
                let dir = tempfile::tempdir().unwrap();
                let (b, devbox) = acme_on(dir.path(), pool, store, "full", "", holds).await;
                b.crew.read_spent_today(&b.crew.overseers()).await;
                eventually("a take asked to be held", async || {
                    devbox
                        .sent(TAKE)
                        .iter()
                        .any(|c| c.input.get("holdMs").is_some())
                        .then_some(())
                })
                .await;
                let before = devbox.sent(TAKE).len();
                tokio::time::sleep(window).await;
                let takes = devbox.sent(TAKE);
                *kept.lock() = Some((takes.len() - before, takes[before..].to_vec()));
            })
            .await;
            let counted = counted.lock().take();
            counted.expect("counted")
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn meant_to_fail_with_slow_polls() {
            set(Timing::Slow);
            let (held, takes) = takes_at_act_fully(true).await;
            assert!((1..=3).contains(&held), "{held} takes in 5 s");
            assert!(
                takes
                    .iter()
                    .all(|c| c.input["inForce"] == true && c.input.get("holdMs").is_some()),
                "each still says Act fully is in force, and asks to be held"
            );
            let (polled, _) = takes_at_act_fully(false).await;
            assert!(
                polled >= 4,
                "{polled} takes in 5 s from a machine that doesn't hold"
            );
        }
    }
}
