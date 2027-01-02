//! DW-871: a boss that runs as one conversation under each of the
//! person's update settings: each reads back through the hub as written,
//! the boss keeps overseeing under it, and what it says reaches the person
//! as it says.

use workforce_common::oversight::{Cadence, Route, WorkingNotes, PRESETS};
use workforce_common::session::{Session, SessionMessage};
use workforce_core::desk::DeskMark;
use workforce_desk::crew::{Crew, RoundupNow};
use workforce_desk::update_cadence::Saying;
use workforce_desk::update_write::EventKind;

use super::*;
use crate::boss::deliver::Word;
use crate::boss::store::{Held, HeldKind, Keeping, PauseWhy, RoundupState};

/// The boss's DM rows that say `text`, as the person reads them: never a
/// round's input the hub wrote for the boss, which quotes what it gives.
fn rows(hub: &Hub, text: &str) -> Vec<SessionMessage> {
    rows_of(
        hub.overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap(),
        text,
    )
}

/// The rows of `session` that say `text`, as [`rows`] reads them.
fn rows_of(session: Option<Session>, text: &str) -> Vec<SessionMessage> {
    session.map_or_else(Vec::new, |s| {
        s.messages
            .into_iter()
            .filter(|m| {
                m.content.contains(text) && !crate::desk_surface::hub_note(m.content.trim())
            })
            .collect()
    })
}

/// The marks of the boss's DM rows that say `text`.
fn marks(hub: &Hub, text: &str) -> Vec<DeskMark> {
    rows(hub, text).into_iter().filter_map(|m| m.desk).collect()
}

/// The marks of the rows that say `text` in `c`'s own session.
fn marks_in(hub: &Hub, c: &Conversation, text: &str) -> Vec<DeskMark> {
    rows_of(hub.overseer.sessions.get(&c.id.to_string()).unwrap(), text)
        .into_iter()
        .filter_map(|m| m.desk)
        .collect()
}

/// What the boss says to the person on a notice: its `text`, of `kind`,
/// about what `about` names.
struct Telling<'a> {
    notice: NoticeKind,
    marker: &'a str,
    text: &'a str,
    kind: Option<&'a str>,
    about: Option<&'a str>,
}

/// The boss answers the notice `t.marker`, told to `c`, by telling the
/// person `t.text`, and the turn it does so in is done; or how things
/// stood, with the hub's log, when it never is.
async fn tells(hub: &Hub, kept: &Kept, c: &Conversation, t: Telling<'_>) {
    use super::chained::{eventually_or, logged};
    logged();
    let mut args = json!({ "text": t.text });
    if let Some(kind) = t.kind {
        args["kind"] = json!(kind);
    }
    if let Some(about) = t.about {
        args["about"] = json!(about);
    }
    hub.calls(t.marker, "crew.tell_person", args).await;
    hub.tell(c, t.notice, t.marker).await;
    eventually_or(
        &format!("the turn told {:?} is done", t.marker),
        async || {
            let rows = kept.inbox(c.id).await;
            rows.iter().all(|r| r.state == "done").then_some(())
        },
        async || hub.standing(c.id, kept, t.marker).await,
    )
    .await;
}

/// A report of `kind` about `about` saying `text` on a session's turn
/// ending `marker`, which its Watch hears.
fn report<'a>(
    marker: &'a str,
    (text, kind): (&'a str, Option<&'a str>),
    about: &'a str,
) -> Telling<'a> {
    Telling {
        notice: NoticeKind::TurnEnd,
        marker,
        text,
        kind,
        about: Some(about),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_report_reaches_the_person_as_their_settings_say_and_an_answer_always_does() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let balanced = all_day(Cadence::default());
        let hub = Hub::start(dir.path(), pool, &kept, &written(&balanced)).await;
        let c = hub.conversation().await;
        let watch = hub.watch().await;
        let docs = hub.work_on(&c, "The docs").await;
        let under = |said: &str| format!("The docs: {said}");

        let red = "CI is red on the docs lint.";
        tells(
            &hub,
            &kept,
            &watch,
            report("Docs sweep failed", (red, Some("problem")), &docs),
        )
        .await;
        let told = marks(&hub, red);
        assert_eq!(told.len(), 1, "a problem comes right away under Balanced");
        assert_eq!(
            (told[0].notify, told[0].said.as_deref()),
            (Some(true), Some("problem"))
        );

        let merged = "Merged the retry budget (#620).";
        tells(
            &hub,
            &kept,
            &watch,
            report("Ticket 3 finished", (merged, Some("finished")), &docs),
        )
        .await;
        assert!(
            marks(&hub, merged).is_empty(),
            "finished work waits for the roundup"
        );
        let index = "The search index is rebuilding.";
        tells(
            &hub,
            &kept,
            &watch,
            report("Search index turn ended", (index, None), &docs),
        )
        .await;
        assert!(
            marks(&hub, index).is_empty(),
            "a report of no kind is progress"
        );
        let routine = "Nudged the docs session.";
        tells(
            &hub,
            &kept,
            &watch,
            report("Docs session quiet", (routine, Some("routine")), &docs),
        )
        .await;
        assert!(
            marks(&hub, routine).is_empty(),
            "routine is kept for when they ask"
        );
        assert!(
            rows(&hub, red)[0].content.contains(&under(red)),
            "said under what it is about"
        );
        let held: Vec<(HeldKind, Keeping, String)> = kept
            .store
            .held(c.id)
            .await
            .unwrap()
            .into_iter()
            .map(|h| (h.kind, h.keeping, h.text))
            .collect();
        assert_eq!(
            held,
            [
                (HeldKind::Finished, Keeping::Hold, under(merged)),
                (HeldKind::Progress, Keeping::Hold, under(index)),
                (HeldKind::Routine, Keeping::Keep, under(routine)),
            ]
        );
        assert!(
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Held for the") && b.contains("send it again")),
            "the boss is told it was held"
        );

        let quiet = Cadence {
            needs_you: Route::Ask,
            ..all_day(Cadence::preset("very_quiet").unwrap())
        };
        write_config(&hub.overseer, &written(&quiet));
        let problem = "The deploy is stuck on approval.";
        tells(
            &hub,
            &kept,
            &watch,
            report("Deploy waits", (problem, Some("problem")), &docs),
        )
        .await;
        assert!(
            marks(&hub, problem).is_empty(),
            "nothing interrupts under Very quiet"
        );
        let answer = "Yes: the retry budget is merged.";
        let asked = Telling {
            notice: NoticeKind::Person,
            marker: "Is the retry budget in?",
            text: answer,
            kind: Some("routine"),
            about: None,
        };
        tells(&hub, &kept, &c, asked).await;
        let answered = marks(&hub, answer);
        assert_eq!(
            answered.len(),
            1,
            "an answer to the person always gets through"
        );
        assert_eq!(
            (answered[0].notify, answered[0].said.as_deref()),
            (Some(true), None)
        );
        assert_eq!(kept.store.held(c.id).await.unwrap().len(), 4);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_turn_given_to_answer_the_person_gets_its_answer_through_under_very_quiet() {
    use super::chained::{eventually_or, logged};
    logged();
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let quiet = all_day(Cadence::preset("very_quiet").unwrap());
        let hub = Hub::start(dir.path(), pool, &kept, &written(&quiet)).await;
        let c = hub.conversation().await;
        let asked = "Did the nightly build pass?";
        let answer = "Yes: the nightly build passed.";
        // Mounted first: the turn given to answer carries `asked` too, and
        // the replies below must not take its request.
        hub.calls(
            "[Unanswered]",
            "crew.tell_person",
            json!({ "text": answer }),
        )
        .await;
        hub.calls(asked, "crew.sessions", json!({})).await;
        // Two empty replies: a slow turn sends the person a quick reply,
        // which adds a round, and "ok" there would count as the answer.
        crate::desk_crew::tests::says_once(&hub.llm, asked, "").await;
        crate::desk_crew::tests::says_once(&hub.llm, asked, "").await;
        hub.tell(&c, NoticeKind::Person, asked).await;
        eventually_or(
            "the answer is told",
            async || (!marks(&hub, answer).is_empty()).then_some(()),
            async || hub.standing(c.id, &kept, asked).await,
        )
        .await;
        // It was the turn given to answer that told it, not the first.
        let sent = hub.sent().await;
        assert!(!sent[0].contains("[Unanswered]"));
        assert!(sent.iter().any(|body| body.contains("[Unanswered]")));
        let told = marks(&hub, answer);
        assert_eq!(
            (told.len(), told[0].notify, told[0].said.as_deref()),
            (1, Some(true), None)
        );
        assert!(kept.store.held(c.id).await.unwrap().is_empty());
        eventually_or(
            "the person's words are settled",
            async || {
                let rows = kept.inbox(c.id).await;
                rows.iter().all(|r| r.state == "done").then_some(())
            },
            async || hub.standing(c.id, &kept, asked).await,
        )
        .await;
    })
    .await;
}

/// A card the boss makes answering the person's words goes now, as its
/// answer does, whatever their settings hold of what needs them: the boss
/// is told it is in their chat, and nothing waits for the roundup.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_answering_the_person_goes_now_whatever_their_settings_hold() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let quiet = Cadence {
            needs_you: Route::Roundup,
            ..all_day(Cadence::default())
        };
        let hub = Hub::start(dir.path(), pool, &kept, &written(&quiet)).await;
        let c = hub.conversation().await;
        let asked = "Close the export ticket and start the billing one.";
        let question = "Start the billing ticket past the plan limit?";
        hub.calls(asked, "crew.ask_person", json!({ "text": question }))
            .await;
        hub.tell(&c, NoticeKind::Person, asked).await;
        eventually("its card in the DM", async || {
            (!rows(&hub, question).is_empty()).then_some(())
        })
        .await;
        eventually("the boss told its card is in its chat", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("It is a card in your chat with the person now"))
                .then_some(())
        })
        .await;
        assert!(
            kept.store.held(c.id).await.unwrap().is_empty(),
            "nothing of it waits for the roundup"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_stopping_is_said_as_its_row_says_and_held_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let held = Cadence {
            stopped: Route::Roundup,
            ..all_day(Cadence::default())
        };
        let hub = Hub::start(dir.path(), pool, &kept, &written(&held)).await;
        let c = hub.conversation().await;
        let hands = HubHands::new(&hub.crew, hub.bosses.clone());
        let word = |text: &str| Word {
            text: text.into(),
            thread: None,
            saying: Saying::Stopped,
            event: format!("failing:{text}"),
        };
        let failing = "Failing: the model refused three times.";
        hands.say(&c, word(failing)).await;
        hands.say(&c, word(failing)).await;
        assert!(marks(&hub, failing).is_empty(), "held for the roundup");
        let rows = kept.store.held(c.id).await.unwrap();
        assert_eq!(
            rows.iter().map(|h| (h.kind, h.keeping)).collect::<Vec<_>>(),
            [(HeldKind::Stopped, Keeping::Hold)],
            "said twice, held once"
        );

        write_config(&hub.overseer, &written(&all_day(Cadence::default())));
        let back = "Back: I'm running again.";
        hands.say(&c, word(back)).await;
        let told = marks(&hub, back);
        assert_eq!(
            (told.len(), told[0].notify, told[0].said.as_deref()),
            (1, Some(true), Some("stopped"))
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hubs_own_notices_in_its_dm_are_weighed_as_the_boss_words_are() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let c = hub.conversation().await;
        let routine = "No longer waiting on you: the docs review (answered in its session)";
        assert!(
            hub.crew
                .said_in_conversation(BOSS, routine, Saying::Report(EventKind::Routine))
                .await
        );
        assert!(marks(&hub, routine).is_empty(), "routine is kept");
        let needs = "On the build box: a session's request may still wait for you.";
        assert!(
            hub.crew
                .said_in_conversation(BOSS, needs, Saying::NeedsYou)
                .await
        );
        let told = marks(&hub, needs);
        assert_eq!(
            (told.len(), told[0].notify, told[0].said.as_deref()),
            (1, Some(true), Some("needs_you"))
        );
        assert_eq!(
            kept.store
                .held(c.id)
                .await
                .unwrap()
                .into_iter()
                .map(|h| (h.kind, h.keeping, h.text))
                .collect::<Vec<_>>(),
            [(HeldKind::Routine, Keeping::Keep, routine.to_string())]
        );
        assert!(
            !hub.crew
                .said_in_conversation("not-a-boss", needs, Saying::NeedsYou)
                .await,
            "said plainly where no boss runs as one conversation"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_preset_needs_you_off_and_each_working_notes_setting_oversees() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let quiet_off = Cadence {
            needs_you: Route::Ask,
            needs_you_roundup: None,
            ..Cadence::preset("very_quiet").unwrap()
        };
        let hub = Hub::start(dir.path(), pool, &kept, &written(&quiet_off)).await;
        let c = hub.conversation().await;
        assert_eq!(
            hub.crew.oversight_of(&hub.overseer).updates.cadence,
            quiet_off
        );

        let watch = hub.watch().await;
        let told = "Ticket 4 finished: PR #640 is open.";
        hub.tell(&watch, NoticeKind::TurnEnd, told).await;
        eventually("the boss took its notice", async || {
            let rows = kept.inbox(watch.id).await;
            rows.iter().all(|r| r.state == "done").then_some(())
        })
        .await;
        assert!(hub.sent().await.iter().any(|b| b.contains(told)));

        let settings = PRESETS
            .into_iter()
            .map(|p| Cadence::preset(p).unwrap())
            .chain(
                [
                    WorkingNotes::Off,
                    WorkingNotes::Important,
                    WorkingNotes::All,
                ]
                .map(|working_notes| Cadence {
                    working_notes,
                    ..Cadence::default()
                }),
            );
        for cadence in settings {
            write_config(&hub.overseer, &written(&cadence));
            hub.ready().await;
            assert_eq!(
                hub.crew.oversight_of(&hub.overseer).updates.cadence,
                cadence
            );
            let now = kept.store.conversation(c.id).await.unwrap().unwrap();
            assert!(now.pause.is_none(), "{cadence:?} oversees");
        }
    })
    .await;
}

/// `c` and its Watch, which writes its roundups, stopped, so the sweeps a
/// test runs alone decide what either is given.
async fn stopped(hub: &Hub, kept: &Kept, c: &Conversation) {
    for id in [c.id, hub.watch().await.id] {
        kept.store.pause(id, PauseWhy::Stop, None).await.unwrap();
    }
}

/// `c` and its Watch let go on again, the Watch woken for what waited.
async fn going_on(hub: &Hub, kept: &Kept, c: &Conversation) {
    let watch = hub.watch().await;
    for id in [c.id, watch.id] {
        kept.store.resume(id, &[PauseWhy::Stop]).await.unwrap();
    }
    hub.bosses.bus.kick(watch.id).await;
}

/// [`stopped`], with a roundup long told behind it.
async fn quiet_since_a_roundup(hub: &Hub, kept: &Kept, c: &Conversation) {
    stopped(hub, kept, c).await;
    let store = kept.store.as_ref();
    let now = store.now().await.unwrap();
    store
        .open_roundup(c.id, "earlier", now - Duration::hours(2), None)
        .await
        .unwrap();
}

/// What `c` held, `keeping` it so, said `text`.
fn holding(c: &Conversation, kind: HeldKind, keeping: Keeping, text: &str) -> Held {
    Held {
        id: Uuid::new_v4(),
        conversation: c.id,
        kind,
        keeping,
        about: None,
        text: text.into(),
        card: None,
        at: Utc::now(),
        roundup: None,
        settled_at: None,
    }
}

/// Two replicas sweep at once.
async fn swept_twice(hub: &Hub) {
    let (a, b) = (hub.replica(), hub.replica());
    let (a, b) = tokio::join!(
        a.swept(std::time::Duration::ZERO),
        b.swept(std::time::Duration::ZERO)
    );
    a.unwrap();
    b.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_writes_each_roundup_once_across_replicas_and_it_folds_what_was_held() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let c = hub.conversation().await;
        let store = kept.store.as_ref();
        quiet_since_a_roundup(&hub, &kept, &c).await;
        let merged = "Merged the retry budget (#620).";
        store
            .hold(&holding(&c, HeldKind::Finished, Keeping::Hold, merged))
            .await
            .unwrap();

        swept_twice(&hub).await;
        let watch = hub.watch().await;
        assert_eq!(
            kept.texts(watch.id, "roundup").await.len(),
            1,
            "one roundup notice across replicas, for the Watch to write"
        );
        let slot = store.roundups(c.id, 1).await.unwrap().remove(0);
        assert_eq!(slot.state, RoundupState::Due);

        let headline = "The retry budget is in.";
        let line = "Merged the retry budget; nothing else moved.";
        hub.calls(
            "[Roundup due",
            "crew.tell_person",
            json!({
                "kind": "roundup",
                "roundup": slot.slot,
                "text": headline,
                "sessions": [{ "text": line, "covers": [] }],
            }),
        )
        .await;
        going_on(&hub, &kept, &c).await;
        let told = eventually("its roundup told", async || {
            let told = store.roundup_at(c.id, &slot.slot).await.unwrap()?;
            (told.state == RoundupState::Told).then_some(told)
        })
        .await;

        assert!(told.by_boss, "in the boss's words");
        let posted = marks(&hub, line);
        assert_eq!(posted.len(), 1, "posted once");
        assert_eq!(
            (posted[0].notify, posted[0].said.as_deref()),
            (Some(true), Some("roundup"))
        );
        assert!(
            rows(&hub, line)[0].content.contains(merged),
            "what it held is in it"
        );
        assert!(store.held(c.id).await.unwrap().is_empty(), "and folded");
    })
    .await;
}

/// What a roundup of `c` was told from, for a failure to show: the rows of
/// the boss's DM, and each notice of `c` and its children, with whose it is
/// and when it was recorded.
async fn told_from(hub: &Hub, kept: &Kept, c: &Conversation) -> String {
    let said: Vec<String> = rows(hub, "").into_iter().map(|m| m.content).collect();
    let client = kept.rows.get().await.unwrap();
    let notices: Vec<String> = client
        .query(
            "SELECT i.conversation, i.kind, i.dedupe, i.recorded_at FROM inbox i \
             JOIN conversations f ON f.id = i.conversation \
             WHERE f.id = $1 OR f.parent = $1 ORDER BY i.seq",
            &[&c.id],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| {
            let (of, kind, dedupe): (Uuid, String, String) = (r.get(0), r.get(1), r.get(2));
            let at: chrono::DateTime<Utc> = r.get(3);
            format!("{kind} {dedupe} of {of} at {at}")
        })
        .collect();
    format!("main {}, DM rows {said:#?}, notices {notices:#?}", c.id)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_roundup_left_late_is_posted_plainly_once_even_paused_with_every_session_that_did_something(
) {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let c = hub.conversation().await;
        let store = kept.store.as_ref();
        quiet_since_a_roundup(&hub, &kept, &c).await;
        let merged = "Merged the retry budget (#620).";
        store
            .hold(&holding(&c, HeldKind::Finished, Keeping::Hold, merged))
            .await
            .unwrap();
        store
            .hold(&holding(
                &c,
                HeldKind::Routine,
                Keeping::Keep,
                "Nudged the docs session.",
            ))
            .await
            .unwrap();
        store
            .record(&NewNotice {
                conversation: c.id,
                kind: NoticeKind::TurnEnd,
                source: "desk".into(),
                about: Some(format!("session:{}", Uuid::new_v4())),
                dedupe: "shards".into(),
                text: "Rebuilt the shard map.\nAll green.".into(),
                at: Utc::now(),
                digest: None,
            })
            .await
            .unwrap();
        // The hub hands main's Watch such a notice whenever it readies them,
        // and it is then no longer main's to move: main first, so one handed
        // over between the two is moved all the same.
        let watch = hub.watch().await;
        for id in [c.id, watch.id] {
            kept.earlier(id, std::time::Duration::from_secs(30 * 60))
                .await;
        }
        let late = left_late(&kept, &c).await;

        swept_twice(&hub).await;
        let told = eventually("posted, by whichever replica claimed it", async || {
            store
                .roundup_at(c.id, &late)
                .await
                .unwrap()
                .filter(|r| r.state == RoundupState::Told)
        })
        .await;
        assert!(!told.by_boss, "plainly, by the hub");
        let shards = "A session finished a turn: Rebuilt the shard map.";
        let posted = rows(&hub, shards);
        assert_eq!(
            posted.len(),
            1,
            "once, with the quiet session's line; due {}, {}",
            told.due_at,
            told_from(&hub, &kept, &c).await
        );
        assert!(posted[0].content.contains(merged), "and what was held");
        assert!(
            store
                .pending(c.id, 40)
                .await
                .unwrap()
                .iter()
                .all(|n| n.notice.dedupe != "roundup:late"),
            "its notice is done with it, so the boss isn't given it once back"
        );
        assert!(
            store.held(c.id).await.unwrap().is_empty(),
            "the kept routine thing is folded in too"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_roundup_with_nothing_to_tell_is_skipped_and_gives_the_boss_nothing() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let c = hub.conversation().await;
        let store = kept.store.as_ref();
        quiet_since_a_roundup(&hub, &kept, &c).await;
        store
            .hold(&holding(&c, HeldKind::Routine, Keeping::Keep, "Nudged it."))
            .await
            .unwrap();

        swept_twice(&hub).await;
        let last = store.roundups(c.id, 1).await.unwrap().remove(0);
        assert_ne!(last.slot, "earlier");
        assert_eq!(last.state, RoundupState::Skipped);
        let watch = hub.watch().await;
        assert!(
            kept.texts(watch.id, "roundup").await.is_empty(),
            "no notice"
        );
        assert_eq!(
            store.held(c.id).await.unwrap().len(),
            1,
            "what is kept for asking waits for a roundup that says something"
        );
    })
    .await;
}

/// How many of the boss's DM rows are the card held as `id`.
fn card_rows(hub: &Hub, id: Uuid) -> usize {
    let id = id.to_string();
    hub.overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .map_or(0, |dm| {
            dm.messages
                .iter()
                .filter(|m| {
                    m.desk.as_ref().and_then(|d| d.request_id.as_deref()) == Some(id.as_str())
                })
                .count()
        })
}

/// The boss asks the person `question` on a notice, under `needs_you`: the
/// hub, and the card it held.
async fn asks_held(
    dir: &Path,
    pool: PostgresPool,
    kept: &Kept,
    needs_you: Route,
    question: &str,
) -> (Hub, Conversation, Held) {
    let cadence = Cadence {
        needs_you,
        ..all_day(Cadence::default())
    };
    let hub = Hub::start(dir, pool, kept, &written(&cadence)).await;
    let c = hub.conversation().await;
    let asked = Telling {
        notice: NoticeKind::TurnEnd,
        marker: "Billing fix ready",
        text: question,
        kind: Some("ask"),
        about: None,
    };
    hub.calls(
        asked.marker,
        "crew.ask_person",
        json!({ "text": asked.text, "kind": asked.kind }),
    )
    .await;
    hub.tell(&hub.watch().await, asked.notice, asked.marker)
        .await;
    let held = eventually("its card held", async || {
        kept.store.held(c.id).await.unwrap().into_iter().next()
    })
    .await;
    (hub, c, held)
}

/// Waits until `c`'s roundup `slot` is done with, by whichever sweep claimed
/// it.
async fn settled(kept: &Kept, c: &Conversation, slot: &str) {
    eventually("its roundup settled", async || {
        let slot = kept.store.roundup_at(c.id, slot).await.unwrap()?;
        (slot.state == RoundupState::Told).then_some(())
    })
    .await;
}

/// `c`'s roundup still to go, left late so the next sweeps post it
/// plainly: made here, or the one its sweep made meanwhile, due 15 minutes
/// ago either way. Its slot. The hub's own sweep may post one made here as
/// soon as it is.
async fn left_late(kept: &Kept, c: &Conversation) -> String {
    let store = kept.store.as_ref();
    let due_at = store.now().await.unwrap() - Duration::minutes(15);
    let notice = NewNotice {
        conversation: c.id,
        kind: NoticeKind::Roundup,
        source: "hub".into(),
        about: None,
        dedupe: "roundup:late".into(),
        text: "[Roundup due]".into(),
        at: due_at,
        digest: None,
    };
    if store
        .open_roundup(c.id, "late", due_at, Some(&notice))
        .await
        .unwrap()
    {
        return "late".into();
    }
    let client = kept.rows.get().await.unwrap();
    client
        .query_one(
            "UPDATE roundups SET due_at = $2 WHERE conversation = $1 AND state = 'due' \
             RETURNING slot",
            &[&c.id, &due_at],
        )
        .await
        .unwrap()
        .get(0)
}

/// A roundup of `c` left late, quiet since the one before: its slot.
async fn late_roundup(hub: &Hub, kept: &Kept, c: &Conversation) -> String {
    quiet_since_a_roundup(hub, kept, c).await;
    left_late(kept, c).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_card_held_for_the_roundup_waits_unposted_and_comes_once_up_to_the_person_in_it() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let question = "Ship the billing fix today?";
        let (hub, c, held) = asks_held(dir.path(), pool, &kept, Route::Roundup, question).await;
        assert_eq!(
            (
                held.kind,
                held.keeping,
                held.about.as_deref().map(|a| a.starts_with("item:"))
            ),
            (HeldKind::NeedsYou, Keeping::Hold, Some(true))
        );
        assert!(held.card.is_some(), "kept as it is to be posted");
        assert!(rows(&hub, question).is_empty(), "nothing in the DM yet");
        eventually("the boss told its card waits for the roundup", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("No card is in your chat") && b.contains("roundup"))
                .then_some(())
        })
        .await;

        let late = late_roundup(&hub, &kept, &c).await;
        swept_twice(&hub).await;
        settled(&kept, &c, &late).await;
        assert_eq!(
            card_rows(&hub, held.id),
            0,
            "its own card isn't posted again"
        );
        let posted = rows(&hub, question);
        assert_eq!(posted.len(), 1, "it comes once, in the roundup");
        assert!(
            posted[0].content.contains("Up to you"),
            "{}",
            posted[0].content
        );
        assert!(kept.store.held(c.id).await.unwrap().is_empty(), "folded");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_card_with_needs_you_off_is_never_posted_and_one_answered_meanwhile_is_left_out() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let question = "Rename the staging bucket?";
        let (hub, c, held) = asks_held(dir.path(), pool, &kept, Route::Ask, question).await;
        assert_eq!(held.keeping, Keeping::Keep);
        let late = late_roundup(&hub, &kept, &c).await;
        swept_twice(&hub).await;
        settled(&kept, &c, &late).await;
        assert_eq!(card_rows(&hub, held.id), 0, "with needs-you off, never");
        assert_eq!(
            kept.store.held(c.id).await.unwrap(),
            [held],
            "it waits in Needs you, counted in each roundup"
        );
    })
    .await;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let question = "Plug in the YubiKey?";
        let (hub, c, held) = asks_held(dir.path(), pool, &kept, Route::Roundup, question).await;
        let item: Uuid = held.about.as_deref().unwrap()["item:".len()..]
            .parse()
            .unwrap();
        hub.crew.answer_item(item, "Done").await.unwrap();
        assert!(
            kept.store.held(c.id).await.unwrap().is_empty(),
            "settled once answered"
        );
        let late = late_roundup(&hub, &kept, &c).await;
        swept_twice(&hub).await;
        settled(&kept, &c, &late).await;
        assert_eq!(card_rows(&hub, held.id), 0, "an answered card isn't posted");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_card_the_desk_store_held_moves_to_the_roundup_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let c = hub.conversation().await;
        let desk = hub.d.store();
        let at_roundup = workforce_desk::update_store::HeldCard {
            id: Uuid::new_v4(),
            boss: BOSS.into(),
            item_id: None,
            text: "Allow more cheap calls a day?".into(),
            extras: Default::default(),
            post_by: Utc::now() + Duration::hours(1),
        };
        let while_typing = workforce_desk::update_store::HeldCard {
            id: Uuid::new_v4(),
            post_by: Utc::now(),
            ..at_roundup.clone()
        };
        desk.card_hold(&at_roundup).await.unwrap();
        desk.card_hold(&while_typing).await.unwrap();

        hub.crew.move_held_cards(&hub.bosses, &c).await;
        hub.crew.move_held_cards(&hub.bosses, &c).await;
        let held = kept.store.held(c.id).await.unwrap();
        assert_eq!(
            held.iter()
                .map(|h| (h.id, h.kind, h.keeping))
                .collect::<Vec<_>>(),
            [(at_roundup.id, HeldKind::NeedsYou, Keeping::Hold)]
        );
        assert!(
            desk.cards_held(BOSS)
                .await
                .unwrap()
                .iter()
                .all(|h| h.id != at_roundup.id),
            "and is gone from the Desk store; the one waiting on the person's typing isn't moved"
        );
    })
    .await;
}

/// No roundup ever comes but the one the person asks for, all day.
fn asked_only() -> Cadence {
    all_day(Cadence::preset("as_it_happens").unwrap())
}

/// The boss asks the person `question` on a notice its Watch hears, and it
/// is open.
async fn asks(hub: &Hub, question: &str) {
    hub.calls(
        "Billing fix ready",
        "crew.ask_person",
        json!({ "text": question, "kind": "ask" }),
    )
    .await;
    hub.tell(&hub.watch().await, NoticeKind::TurnEnd, "Billing fix ready")
        .await;
    eventually("its item open", async || {
        let open = hub.d.store().items_not_closed(Some(BOSS)).await.unwrap();
        (!open.is_empty()).then_some(())
    })
    .await;
}

/// The person asks for the roundup now.
async fn roundup_now(hub: &Hub) -> Option<RoundupNow> {
    Crew::roundup_now(hub.crew.as_ref(), BOSS).await
}

/// The boss writes `c`'s one roundup due, headed `headline`: its slot, and
/// the row posted.
async fn writes_roundup(
    hub: &Hub,
    kept: &Kept,
    c: &Conversation,
    headline: &str,
) -> workforce_common::session::SessionMessage {
    let store = kept.store.as_ref();
    let slot = store.roundups(c.id, 1).await.unwrap().remove(0);
    assert_eq!(slot.state, RoundupState::Due);
    hub.calls(
        "[Roundup due",
        "crew.tell_person",
        json!({ "kind": "roundup", "roundup": slot.slot, "text": headline, "sessions": [] }),
    )
    .await;
    going_on(hub, kept, c).await;
    eventually("its roundup told", async || {
        let told = store.roundup_at(c.id, &slot.slot).await.unwrap()?;
        (told.state == RoundupState::Told).then_some(())
    })
    .await;
    rows(hub, headline).remove(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn roundup_now_says_nothing_new_or_comes_once_with_what_waits_on_the_person() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &written(&asked_only())).await;
        let c = hub.conversation().await;
        quiet_since_a_roundup(&hub, &kept, &c).await;
        assert!(
            matches!(roundup_now(&hub).await, Some(RoundupNow::Nothing(n)) if n.starts_with("Nothing new since ")),
            "nothing happened since the last"
        );
        assert_eq!(
            rows(&hub, "Nothing new since ").len(),
            1,
            "said in the DM, where an older Desk shows it"
        );
        assert!(kept
            .store
            .roundups(c.id, 5)
            .await
            .unwrap()
            .iter()
            .all(|r| !r.slot.starts_with("now:")));

        going_on(&hub, &kept, &c).await;
        let question = "Ship the billing fix today?";
        asks(&hub, question).await;
        stopped(&hub, &kept, &c).await;
        let (one, two) = tokio::join!(roundup_now(&hub), roundup_now(&hub));
        assert_eq!((one, two), (Some(RoundupNow::Asked), Some(RoundupNow::Asked)));
        assert_eq!(
            roundup_now(&hub).await,
            Some(RoundupNow::Asked),
            "asked again while it is on its way"
        );
        let slots = kept.store.roundups(c.id, 5).await.unwrap();
        assert_eq!(
            slots.iter().filter(|r| r.slot.starts_with("now:")).count(),
            1,
            "one roundup, however often asked, at once or after"
        );
        assert!(kept
            .texts(hub.watch().await.id, "roundup")
            .await
            .iter()
            .any(|t| t.contains("Waiting on the person: 1")));

        let posted = writes_roundup(&hub, &kept, &c, "The billing fix waits on you.").await;
        assert!(posted.content.contains("Up to you"), "{}", posted.content);
        assert!(posted.content.contains(question), "{}", posted.content);
    })
    .await;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let off = Cadence {
            needs_you: Route::Ask,
            ..asked_only()
        };
        let hub = Hub::start(dir.path(), pool, &kept, &written(&off)).await;
        let c = hub.conversation().await;
        asks(&hub, "Rename the staging bucket?").await;
        quiet_since_a_roundup(&hub, &kept, &c).await;
        assert_eq!(roundup_now(&hub).await, Some(RoundupNow::Asked));
        let posted = writes_roundup(&hub, &kept, &c, "One thing waits on you.").await;
        assert!(
            posted
                .content
                .contains("1 thing waits on you · in Needs you"),
            "with needs-you off it is counted, not put: {}",
            posted.content
        );
        assert!(!posted.content.contains("Rename the staging bucket?"));
    })
    .await;
}

/// The boss's settings as its config.toml says them now.
async fn configured(hub: &Hub) -> Cadence {
    hub.ready().await;
    hub.crew.oversight_of(&hub.overseer).updates.cadence
}

/// Whether the boss was told it suggested something to the person as a
/// card.
async fn carded(hub: &Hub) -> bool {
    hub.sent()
        .await
        .iter()
        .any(|b| b.contains("Suggested to the person (card"))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_person_changes_their_updates_by_their_word_at_once_and_on_anything_else_it_is_a_card()
{
    use workforce_common::oversight::RoundupEvery;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let balanced = all_day(Cadence::default());
        let hub = Hub::start(dir.path(), pool, &kept, &written(&balanced)).await;
        let c = hub.conversation().await;
        let watch = hub.watch().await;
        let done = async |id: Uuid| {
            eventually("its turn is done", async || {
                let rows = kept.inbox(id).await;
                rows.iter().all(|r| r.state == "done").then_some(())
            })
            .await
        };

        let asked = "Make the roundup every two hours";
        hub.calls(
            asked,
            "crew.preferences",
            json!({ "of": "updates", "roundup": "2h", "reason": "they asked" }),
        )
        .await;
        hub.tell(&c, NoticeKind::Person, asked).await;
        done(c.id).await;
        assert!(
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Changed. Their updates now:")),
            "the boss is told what they are now"
        );
        assert_eq!(configured(&hub).await.roundup, RoundupEvery::Minutes(120));
        assert!(!carded(&hub).await, "theirs: no card");

        let idle = "Ticket 7 session went idle";
        hub.calls(
            idle,
            "crew.preferences",
            json!({ "of": "updates", "roundup": "30m", "reason": "lots happening" }),
        )
        .await;
        hub.tell(&watch, NoticeKind::TurnEnd, idle).await;
        done(watch.id).await;
        assert_eq!(
            configured(&hub).await.roundup,
            RoundupEvery::Minutes(120),
            "never changed on a session's word"
        );
        assert!(carded(&hub).await, "a card for the person to accept");
    })
    .await;
}

/// Their updates change at once in a turn given their words alone, and are
/// a card in one given anything else: a session's notice that comes as
/// main's turn runs is its Watch's, never given to main beside their words.
#[tokio::test(flavor = "multi_thread")]
async fn update_settings_follow_the_turn_that_asked_for_them() {
    use workforce_common::oversight::RoundupEvery;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let balanced = all_day(Cadence::default());
        let hub = Hub::start(dir.path(), pool, &kept, &written(&balanced)).await;
        let c = hub.conversation().await;
        let roundup = || {
            let cadence = hub.crew.oversight_of(&hub.overseer).updates.cadence;
            cadence.roundup
        };
        let asks_for = async |by: &Conversation, every: &str| {
            let tool = hub.overseer.tools.get("crew.preferences").unwrap();
            let input = json!({ "of": "updates", "roundup": every, "reason": "it suits them" });
            let answer = workforce_agent::runner::CURRENT_SESSION_ID
                .scope(by.id.to_string(), tool.execute(input))
                .await
                .unwrap();
            assert!(answer.success, "{:?}", answer.error);
            answer.output.to_string()
        };

        let asked = "Make the roundup every two hours";
        hub.stalls(asked).await;
        hub.tell(&c, NoticeKind::Person, asked).await;
        eventually("its turn is running", async || {
            let sent = hub.sent().await;
            sent.iter().any(|b| b.contains(asked)).then_some(())
        })
        .await;
        let turn = kept
            .store
            .conversation(c.id)
            .await
            .unwrap()
            .unwrap()
            .latest_turn();
        assert_eq!(kept.given(c.id).await, [Some(turn.clone())]);
        let said = asks_for(&c, "2h").await;
        assert!(said.contains("Changed. Their updates now:"), "{said}");
        assert_eq!(roundup(), RoundupEvery::Minutes(120), "theirs: at once");

        let watch = hub.watch().await;
        let idle = "Ticket 7 session went idle";
        hub.stalls(idle).await;
        hub.tell(&c, NoticeKind::TurnEnd, idle).await;
        eventually("the Watch's turn is running on it", async || {
            let sent = hub.sent().await;
            sent.iter().any(|b| b.contains(idle)).then_some(())
        })
        .await;
        assert_eq!(
            kept.given(c.id).await,
            [Some(turn.clone())],
            "main's turn is given nothing beside their words"
        );
        let said = asks_for(&watch, "30m").await;
        assert_eq!(roundup(), RoundupEvery::Minutes(120), "left as it was");
        assert!(said.contains("Suggested to the person (card"), "{said}");
        hub.cancel.cancel();
    })
    .await;
}

/// A boss conversation changes where an agent's asks open on the person's
/// own word, and only reads it on anything else.
#[tokio::test(flavor = "multi_thread")]
async fn the_person_moves_where_asks_open_by_their_word_and_only_theirs() {
    use workforce_common::sentinel_asks::AsksIn;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        *hub.overseer.owner_override.write() = Some((
            Some(PERSON.into()),
            workforce_common::settings::OwnerType::User,
        ));
        let c = hub.conversation().await;
        let watch = hub.watch().await;
        let done = async |id: Uuid| {
            eventually("its turn is done", async || {
                let rows = kept.inbox(id).await;
                rows.iter().all(|r| r.state == "done").then_some(())
            })
            .await
        };
        let asks_in = async || {
            crate::sentinel_asks::sentinel_in(&hub.overseer, None)
                .await
                .asks_in
        };
        let move_it = json!({ "of": "approvals", "agent": BOSS, "asks_in": "agent" });

        let idle = "A job of yours finished";
        hub.calls(idle, "crew.preferences", move_it.clone()).await;
        hub.tell(&watch, NoticeKind::TurnEnd, idle).await;
        done(watch.id).await;
        assert_eq!(asks_in().await, AsksIn::Boss, "never on a session's word");
        assert!(hub
            .sent()
            .await
            .iter()
            .any(|b| b.contains("Only the person changes where an agent's asks open")));

        let asked = "Ask me about your jobs in your own chat";
        hub.calls(asked, "crew.preferences", move_it).await;
        hub.tell(&c, NoticeKind::Person, asked).await;
        done(c.id).await;
        assert_eq!(asks_in().await, AsksIn::Agent, "theirs: changed at once");
        assert!(hub.sent().await.iter().any(|b| b.contains("Changed.")));
    })
    .await;
}

/// A boss conversation mutes a session, or turns it back on, on the
/// person's own word, and only then.
#[tokio::test(flavor = "multi_thread")]
async fn the_person_mutes_a_session_by_their_word_and_only_theirs() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let s = new_session(&hub.d, dir.path(), "acme-web").await;
        let c = hub.conversation().await;
        let watch = hub.watch().await;
        let done = async |id: Uuid| {
            eventually("its turn is done", async || {
                let rows = kept.inbox(id).await;
                rows.iter().all(|r| r.state == "done").then_some(())
            })
            .await
        };
        let mute_it = json!({ "of": "mutes", "session_id": s.id, "for": "hour" });

        let idle = "A job of yours finished";
        hub.calls(idle, "crew.preferences", mute_it.clone()).await;
        hub.tell(&watch, NoticeKind::TurnEnd, idle).await;
        done(watch.id).await;
        assert!(hub.d.muted(s.id).is_none(), "never on a session's word");
        assert!(hub
            .sent()
            .await
            .iter()
            .any(|b| b.contains("Only the person")));

        let asked = "Stop telling me about acme-web for an hour";
        hub.calls(asked, "crew.preferences", mute_it).await;
        hub.tell(&c, NoticeKind::Person, asked).await;
        done(c.id).await;
        assert!(
            hub.d.muted(s.id).unwrap().until.is_some(),
            "theirs: at once"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_in_desk_is_kept_in_the_bosss_config_any_row_left_goes_and_the_boss_is_told() {
    use crate::boss::store::SetBy;
    use crate::boss::updates::{self, Kept};
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let c = hub.conversation().await;
        let store = kept.store.as_ref();
        let mut left = serde_json::Map::new();
        left.insert("roundup".into(), json!("30m"));
        store
            .set_update_settings(c.id, None, &left, SetBy::Chat)
            .await
            .unwrap();

        let oversight = hub.crew.oversight_of(&hub.overseer);
        let config = Kept::Config {
            crew: &hub.crew,
            service: &hub.overseer,
            oversight: &oversight,
            editor: None,
        };
        let change = json!({ "preset": "very_quiet", "working_notes": "all" });
        let set = updates::set(&hub.bosses, &config, Some(&c), &change, SetBy::Desk)
            .await
            .unwrap();
        assert_eq!(
            set,
            all_day(Cadence {
                working_notes: WorkingNotes::All,
                ..Cadence::preset("very_quiet").unwrap()
            }),
            "the preset's keys and theirs, over the rest"
        );
        assert_eq!(configured(&hub).await, set, "in its config.toml");
        assert!(
            store.update_settings(c.id).await.unwrap().is_none(),
            "no row of theirs over it"
        );
        assert!(kept
            .texts(c.id, "preference")
            .await
            .iter()
            .any(|t| t.starts_with("Update settings changed in Desk: ")));

        let refused = updates::set(
            &hub.bosses,
            &config,
            Some(&c),
            &json!({ "roundup": "weekly" }),
            SetBy::Desk,
        )
        .await;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(configured(&hub).await, set, "unchanged");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_from_before_is_told_once_across_replicas_that_its_boss_follows_their_settings(
) {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let c = hub.conversation().await;
        assert!(
            kept.store
                .owed("updates:v1", None, 10)
                .await
                .unwrap()
                .is_empty(),
            "one made since owes nothing"
        );
        kept.rows
            .get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO owed (conversation, what) VALUES ($1, 'updates:v1')",
                &[&c.id],
            )
            .await
            .unwrap();
        let line = "I now follow your Updates settings: ";
        swept_twice(&hub).await;
        swept_twice(&hub).await;
        eventually("shown in its DM", async || {
            (!rows(&hub, line).is_empty()).then_some(())
        })
        .await;
        let told = kept.texts(c.id, "preference").await;
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].ends_with("Change them beside this chat, or just tell me."));
        assert_eq!(rows(&hub, line).len(), 1);
        let shown = marks(&hub, line).remove(0);
        assert!(shown.noticed && shown.notify != Some(true), "a quiet row");
        assert!(kept
            .store
            .owed("updates:v1", None, 10)
            .await
            .unwrap()
            .is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_notice_row_and_working_note_reaches_desk_weighed() {
    use workforce_common::channels::desk::Weight;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let watch = hub.watch().await;
        let done = async |id: Uuid| {
            eventually("its turn is done", async || {
                let rows = kept.inbox(id).await;
                rows.iter().all(|r| r.state == "done").then_some(())
            })
            .await
        };
        let last_note = || {
            hub.overseer
                .sessions
                .get(&watch.id.to_string())
                .unwrap()
                .unwrap()
                .messages
                .into_iter()
                .rev()
                .find_map(|m| m.desk.filter(|d| d.note))
                .expect("a working note")
        };

        let finished = "Ticket 9 finished its turn.";
        hub.tell(&watch, NoticeKind::TurnEnd, finished).await;
        done(watch.id).await;
        assert_eq!(
            marks_in(&hub, &watch, finished)[0].weight,
            Some(Weight::Routine)
        );
        assert_eq!(
            last_note().weight,
            Some(Weight::Routine),
            "it only read: sessions doing their work"
        );

        let nudged = "Ticket 9 stopped on a question.";
        hub.calls(
            nudged,
            "crew.send",
            json!({ "session_id": "s-9", "message": "Go on with the retry budget." }),
        )
        .await;
        hub.tell(&watch, NoticeKind::TurnEnd, nudged).await;
        done(watch.id).await;
        assert_eq!(
            marks_in(&hub, &watch, nudged)[0].weight,
            Some(Weight::Routine)
        );
        assert_eq!(
            last_note().weight,
            Some(Weight::Important),
            "it acted, even refused"
        );

        let failed = "Ticket 9's session failed: out of disk.";
        hub.tell(&watch, NoticeKind::Failed, failed).await;
        done(watch.id).await;
        assert_eq!(
            marks_in(&hub, &watch, failed)[0].weight,
            Some(Weight::Important)
        );
        assert!(
            marks(&hub, failed).is_empty(),
            "none of the Watch's notices is a row of the person's DM"
        );
        assert_eq!(
            last_note().weight,
            Some(Weight::Important),
            "given what went wrong"
        );
    })
    .await;
}

/// VEL-150: a word said once is one row where it is said, the boss's DM or
/// a thread of it, however often the hub tries it: a helper's, tried again
/// by main when their settings would hold it, isn't said in another place
/// or kept for a roundup too.
#[tokio::test(flavor = "multi_thread")]
async fn a_word_said_once_is_one_row_where_it_is_said() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let quiet = all_day(Cadence::preset("very_quiet").unwrap());
        let hub = Hub::start(dir.path(), pool, &kept, &written(&quiet)).await;
        let c = hub.conversation().await;
        let anchor = Uuid::new_v4().to_string();
        let helper = kept
            .store
            .ensure_helper(Uuid::new_v4(), &c, Uuid::new_v4(), &anchor)
            .await
            .unwrap();
        let said = "I've stopped, and it waits on you.";
        let told = |channel: &str| {
            let session = hub.overseer.sessions.find(channel, PERSON).unwrap();
            session.map_or(0, |s| {
                s.messages.iter().filter(|m| m.content == said).count()
            })
        };
        let parent = Uuid::new_v4().to_string();
        let in_thread = workforce_core::desk::dm_thread_channel(&parent);
        for (event, thread, channel) in [
            ("stuck:1", None, DESK_CHANNEL),
            ("stuck:2", Some(parent), in_thread.as_str()),
        ] {
            for (by, saying) in [
                (&helper, Saying::Answer),
                (&c, Saying::Report(EventKind::Routine)),
            ] {
                let word = Word {
                    text: said.into(),
                    thread: thread.clone(),
                    saying,
                    event: event.into(),
                };
                let hands = HubHands::new(&hub.crew, hub.bosses.clone());
                hands.say_once(by, &word).await.unwrap();
            }
            assert_eq!(told(channel), 1, "{event}");
            let held = kept.store.held(c.id).await.unwrap();
            assert!(held.is_empty(), "{event}: {held:?}");
        }
        assert_eq!(
            told(&workforce_core::desk::dm_thread_channel(&anchor)),
            0,
            "never the thread the helper hangs on"
        );
    })
    .await;
}

/// Session `s` of the boss's finished a turn saying `text`, half an hour
/// before the next roundup.
async fn finished_a_turn(kept: &Kept, c: &Conversation, s: Uuid, text: &str) {
    let notice = NewNotice {
        conversation: c.id,
        kind: NoticeKind::TurnEnd,
        source: "desk".into(),
        about: Some(format!("session:{s}")),
        dedupe: format!("turn:{s}"),
        text: text.into(),
        at: Utc::now(),
        digest: None,
    };
    kept.store.record(&notice).await.unwrap();
}

/// What a muted session did brings no roundup: one left late with nothing
/// else to say is settled unposted, muted still or just turned back on.
/// Beside another's news, only the other's is said.
#[tokio::test(flavor = "multi_thread")]
async fn no_roundup_comes_for_what_a_muted_session_did_then_or_after() {
    use workforce_desk::mutes::{MuteFor, MuteOf};
    for (over, beside) in [(false, false), (true, false), (true, true)] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let hub = Hub::start(
                dir.path(),
                pool,
                &kept,
                &written(&all_day(Cadence::default())),
            )
            .await;
            let c = hub.conversation().await;
            let store = kept.store.as_ref();
            quiet_since_a_roundup(&hub, &kept, &c).await;
            let s = new_session(&hub.d, dir.path(), "acme-web").await;
            let other = new_session(&hub.d, dir.path(), "acme-api").await;
            let mute = async |how| hub.d.mute(MuteOf::Session(s.id), how).await.unwrap();
            mute(MuteFor::Always).await;
            let shards = "Rebuilt the shard map.";
            finished_a_turn(&kept, &c, s.id, shards).await;
            let merged = "Merged the retry budget (#620).";
            let mut held = holding(&c, HeldKind::Finished, Keeping::Hold, merged);
            held.about = Some(format!("session:{}", s.id));
            store.hold(&held).await.unwrap();
            let mut decided = workforce_desk::decision::BossDecision::new(
                BOSS,
                workforce_desk::decision::Need::Approval,
                "allowed acme-web's test run",
                "Because.",
                workforce_desk::decision::How::Own,
            );
            decided.session = Some(s.id);
            hub.d.store().decision_put(&decided).await.unwrap();
            if over {
                mute(MuteFor::Off).await;
            }
            let docs = "Published the docs.";
            if beside {
                finished_a_turn(&kept, &c, other.id, docs).await;
            }
            kept.earlier(c.id, std::time::Duration::from_secs(30 * 60))
                .await;
            let late = left_late(&kept, &c).await;
            swept_twice(&hub).await;
            eventually("it is settled", async || {
                let slot = store.roundup_at(c.id, &late).await.unwrap()?;
                (slot.state == RoundupState::Told).then_some(())
            })
            .await;
            let roundups: Vec<SessionMessage> = rows(&hub, "")
                .into_iter()
                .filter(|m| m.desk.as_ref().and_then(|d| d.said.as_deref()) == Some("roundup"))
                .collect();
            assert_eq!(roundups.len(), usize::from(beside), "over: {over}");
            for text in [shards, merged, "test run"] {
                assert!(rows(&hub, text).is_empty(), "{text}");
            }
            assert_eq!(rows(&hub, docs).len(), usize::from(beside));
            assert!(store.held(c.id).await.unwrap().is_empty(), "folded unsaid");
        })
        .await;
    }
}

/// A roundup already due when they mute the one session it is about is
/// settled unposted, though a decision of its boss's is all it had to say.
#[tokio::test(flavor = "multi_thread")]
async fn a_roundup_due_as_its_session_is_muted_is_settled_unposted() {
    use workforce_desk::mutes::{MuteFor, MuteOf};
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut cadence = all_day(Cadence::default());
        cadence.decisions = workforce_common::oversight::Decided::All;
        // No sweep but the test's: one before the mute would rightly post it.
        let hub = Hub::stopped(dir.path(), pool, &kept, &written(&cadence)).await;
        let c = hub.conversation().await;
        let s = new_session(&hub.d, dir.path(), "acme-web").await;
        let mut decided = workforce_desk::decision::BossDecision::new(
            BOSS,
            workforce_desk::decision::Need::Approval,
            "allowed acme-web's test run",
            "Because.",
            workforce_desk::decision::How::Own,
        );
        decided.session = Some(s.id);
        hub.d.store().decision_put(&decided).await.unwrap();
        let late = late_roundup(&hub, &kept, &c).await;
        hub.d
            .mute(MuteOf::Session(s.id), MuteFor::Always)
            .await
            .unwrap();
        swept_twice(&hub).await;
        eventually("it is settled", async || {
            let slot = kept.store.roundup_at(c.id, &late).await.unwrap()?;
            (slot.state == RoundupState::Told).then_some(())
        })
        .await;
        let roundups = rows(&hub, "")
            .into_iter()
            .filter(|m| m.desk.as_ref().and_then(|d| d.said.as_deref()) == Some("roundup"))
            .count();
        assert_eq!(roundups, 0, "none, not an empty one either");
    })
    .await;
}

/// A card held for the roundup when its session is muted stays held: no
/// roundup puts it before them until the mute is over.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_card_of_a_session_muted_since_is_in_no_roundup() {
    use workforce_desk::mutes::{MuteFor, MuteOf};
    use workforce_desk::open_item::{NewItem, OpenKind};
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(
            dir.path(),
            pool,
            &kept,
            &written(&all_day(Cadence::default())),
        )
        .await;
        let c = hub.conversation().await;
        let s = new_session(&hub.d, dir.path(), "acme-web").await;
        let question = "Ship the billing fix today?";
        let new = NewItem::ask(BOSS, OpenKind::Ask, Some(s.id), question);
        let item = hub.d.store().item_open(&new).await.unwrap().item().clone();
        let mut held = holding(&c, HeldKind::NeedsYou, Keeping::Hold, question);
        held.about = Some(format!("item:{}", item.id));
        kept.store.hold(&held).await.unwrap();
        hub.d
            .mute(MuteOf::Session(s.id), MuteFor::Always)
            .await
            .unwrap();
        let late = late_roundup(&hub, &kept, &c).await;
        swept_twice(&hub).await;
        settled(&kept, &c, &late).await;
        assert!(rows(&hub, question).is_empty());
        let still = kept.store.held(c.id).await.unwrap();
        assert_eq!(still.len(), 1, "held for after the mute");
        assert_eq!(still[0].id, held.id);
    })
    .await;
}
