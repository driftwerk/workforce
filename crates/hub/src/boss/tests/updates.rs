//! DW-871: a boss that runs as one conversation under each of the
//! person's update settings: each reads back through the hub as written,
//! the boss keeps overseeing under it, and what it says reaches the person
//! as it says.

use workforce_common::oversight::{Cadence, Route, WorkingNotes, PRESETS};
use workforce_core::desk::DeskMark;
use workforce_desk::update_cadence::Saying;
use workforce_desk::update_write::EventKind;

use super::*;
use crate::boss::deliver::Word;
use crate::boss::store::{HeldKind, Keeping};

/// `c`'s cadence keys as `[oversight.updates]` says them.
fn written(c: &Cadence) -> String {
    let quiet = c.quiet_hours.map_or(String::new(), |((fh, fm), (uh, um))| {
        format!("{fh:02}:{fm:02}-{uh:02}:{um:02}")
    });
    let keys = c
        .preset_keys()
        .map(|(k, v)| format!("{k} = \"{v}\""))
        .chain([format!("quiet_hours = \"{quiet}\"")])
        .collect::<Vec<_>>()
        .join(", ");
    conversing(&format!("updates = {{ {keys} }}\n"))
}

/// `c` with no quiet hours, so what it lets through never hangs on the
/// time of day.
fn all_day(c: Cadence) -> Cadence {
    Cadence {
        quiet_hours: None,
        ..c
    }
}

/// The marks of the boss's DM rows that say `text`.
fn marks(hub: &Hub, text: &str) -> Vec<DeskMark> {
    hub.overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .map_or_else(Vec::new, |dm| {
            dm.messages
                .iter()
                .filter(|m| m.content.contains(text))
                .filter_map(|m| m.desk.clone())
                .collect()
        })
}

/// What the boss says to the person on a notice: its `text`, of `kind`.
struct Telling<'a> {
    notice: NoticeKind,
    marker: &'a str,
    text: &'a str,
    kind: Option<&'a str>,
}

/// The boss answers the notice `t.marker` by telling the person `t.text`,
/// and the turn it does so in is done.
async fn tells(hub: &Hub, kept: &Kept, c: &Conversation, t: Telling<'_>) {
    let args = match t.kind {
        Some(kind) => json!({ "text": t.text, "kind": kind }),
        None => json!({ "text": t.text }),
    };
    hub.calls(t.marker, "crew.tell_person", args).await;
    hub.tell(c, t.notice, t.marker).await;
    eventually("its turn is done", async || {
        let rows = kept.inbox(c.id).await;
        rows.iter().all(|r| r.state == "done").then_some(())
    })
    .await;
}

/// A report of `kind` saying `text` on a session's turn ending `marker`.
fn report<'a>(marker: &'a str, text: &'a str, kind: Option<&'a str>) -> Telling<'a> {
    Telling {
        notice: NoticeKind::TurnEnd,
        marker,
        text,
        kind,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_report_reaches_the_person_as_their_settings_say_and_an_answer_always_does() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let balanced = all_day(Cadence::default());
        let hub = Hub::start(dir.path(), pool, &kept, &written(&balanced)).await;
        let c = hub.conversation().await;

        let red = "CI is red on the docs lint.";
        tells(
            &hub,
            &kept,
            &c,
            report("Docs sweep failed", red, Some("problem")),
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
            &c,
            report("Ticket 3 finished", merged, Some("finished")),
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
            &c,
            report("Search index turn ended", index, None),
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
            &c,
            report("Docs session quiet", routine, Some("routine")),
        )
        .await;
        assert!(
            marks(&hub, routine).is_empty(),
            "routine is kept for when they ask"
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
                (HeldKind::Finished, Keeping::Hold, merged.to_string()),
                (HeldKind::Progress, Keeping::Hold, index.to_string()),
                (HeldKind::Routine, Keeping::Keep, routine.to_string()),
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
            &c,
            report("Deploy waits", problem, Some("problem")),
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
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let quiet = all_day(Cadence::preset("very_quiet").unwrap());
        let hub = Hub::start(dir.path(), pool, &kept, &written(&quiet)).await;
        let c = hub.conversation().await;
        let asked = "Did the nightly build pass?";
        hub.calls(asked, "crew.sessions", json!({})).await;
        crate::desk_crew::tests::says_once(&hub.llm, asked, "").await;
        let answer = "Yes: the nightly build passed.";
        hub.calls(
            "[Unanswered]",
            "crew.tell_person",
            json!({ "text": answer }),
        )
        .await;
        hub.tell(&c, NoticeKind::Person, asked).await;
        eventually("the answer is told", async || {
            (!marks(&hub, answer).is_empty()).then_some(())
        })
        .await;
        let told = marks(&hub, answer);
        assert_eq!(
            (told.len(), told[0].notify, told[0].said.as_deref()),
            (1, Some(true), None)
        );
        assert!(kept.store.held(c.id).await.unwrap().is_empty());
        eventually("the person's words are settled", async || {
            let rows = kept.inbox(c.id).await;
            rows.iter().all(|r| r.state == "done").then_some(())
        })
        .await;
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
            ..Cadence::preset("very_quiet").unwrap()
        };
        let hub = Hub::start(dir.path(), pool, &kept, &written(&quiet_off)).await;
        let c = hub.conversation().await;
        assert_eq!(
            hub.crew.oversight_of(&hub.overseer).updates.cadence,
            quiet_off
        );

        let told = "Ticket 4 finished: PR #640 is open.";
        hub.tell(&c, NoticeKind::TurnEnd, told).await;
        eventually("the boss took its notice", async || {
            let rows = kept.inbox(c.id).await;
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
