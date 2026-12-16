//! DW-871: a boss that runs as one conversation under each of the
//! person's update settings, end to end.

use workforce_common::oversight::{Cadence, Route, WorkingNotes, PRESETS};

use super::*;

/// `c`'s cadence keys as `[oversight.updates]` says them.
fn written(c: &Cadence) -> String {
    let keys = Cadence::ROWS
        .iter()
        .zip(c.rows())
        .map(|((k, _), r)| format!("{k} = \"{}\"", r.as_str()))
        .chain([
            format!("roundup = \"{}\"", c.roundup.as_str()),
            format!("working_notes = \"{}\"", c.working_notes.as_str()),
        ])
        .collect::<Vec<_>>()
        .join(", ");
    conversing(&format!("updates = {{ {keys} }}\n"))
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
