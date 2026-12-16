//! DW-871: a boss that runs as one conversation under each of the
//! person's update settings, end to end.

use workforce_common::oversight::{Cadence, Route, WorkingNotes, PRESETS};
use workforce_core::desk::DeskMark;

use super::*;
use crate::boss::store::{HeldKind, Keeping};

/// `c`'s cadence keys as `[oversight.updates]` says them.
fn written(c: &Cadence) -> String {
    let quiet = c.quiet_hours.map_or(String::new(), |((fh, fm), (uh, um))| {
        format!("{fh:02}:{fm:02}-{uh:02}:{um:02}")
    });
    let keys = Cadence::ROWS
        .iter()
        .zip(c.rows())
        .map(|((k, _), r)| format!("{k} = \"{}\"", r.as_str()))
        .chain([
            format!("roundup = \"{}\"", c.roundup.as_str()),
            format!("working_notes = \"{}\"", c.working_notes.as_str()),
            format!("quiet_hours = \"{quiet}\""),
        ])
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
