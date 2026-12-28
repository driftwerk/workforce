use std::sync::Arc;

use workforce_common::oversight::{RoundupEvery, Route, WorkingNotes};

use super::*;
use crate::boss::store::{Held, MemoryBossStore};
use crate::boss::BossKey;

/// A served boss's store, with Ann's and Bob's conversations with it.
async fn served() -> (Bosses, Conversation, Conversation) {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let of = |person: &'static str| {
        let store = bosses.store.clone();
        async move {
            store
                .ensure(Uuid::new_v4(), &BossKey::main("group", person))
                .await
                .unwrap()
        }
    };
    let (ann, bob) = (of("ann").await, of("bob").await);
    (bosses, ann, bob)
}

fn row(base: Cadence) -> Kept<'static> {
    Kept::Row { base }
}

#[tokio::test]
async fn a_persons_own_settings_are_kept_over_their_bosss_and_apart_from_anyone_elses() {
    let (bosses, ann, bob) = served().await;
    let store = bosses.store.as_ref();
    let base = Cadence::default();
    let set = set(
        &bosses,
        &row(base),
        Some(&ann),
        &json!({ "roundup": "2h", "working_notes": "off" }),
        SetBy::Chat,
    )
    .await
    .unwrap();
    assert_eq!(
        set,
        Cadence {
            roundup: RoundupEvery::Minutes(120),
            working_notes: WorkingNotes::Off,
            ..base
        }
    );
    assert_eq!(of(store, &ann, base).await, set);
    assert_eq!(of(store, &bob, base).await, base, "Bob's are his boss's");

    let more = super::set(
        &bosses,
        &row(base),
        Some(&ann),
        &json!({ "preset": "very_quiet", "needs_you": "ask" }),
        SetBy::Chat,
    )
    .await
    .unwrap();
    assert_eq!(more.needs_you, Route::Ask, "a key over the preset");
    assert_eq!(
        more.problems,
        Cadence::preset("very_quiet").unwrap().problems
    );
    assert_eq!(of(store, &ann, base).await, more, "read back as set");
    assert!(
        store.pending(ann.id, 10).await.unwrap().is_empty(),
        "the boss changed them itself: it isn't told"
    );
}

#[tokio::test]
async fn a_change_that_doesnt_read_is_refused_in_the_settings_words_and_nothing_is_kept() {
    let (bosses, ann, _) = served().await;
    let store = bosses.store.as_ref();
    let base = Cadence::default();
    set(
        &bosses,
        &row(base),
        Some(&ann),
        &json!({ "roundup": "2h" }),
        SetBy::Chat,
    )
    .await
    .unwrap();
    let kept = of(store, &ann, base).await;

    assert!(set(
        &bosses,
        &row(base),
        Some(&ann),
        &json!({ "roundup": "weekly" }),
        SetBy::Desk
    )
    .await
    .is_err());
    let never = set(
        &bosses,
        &row(base),
        Some(&ann),
        &json!({ "roundup": "never" }),
        SetBy::Desk,
    )
    .await;
    assert!(
        matches!(&never, Err(NotSet::Refused(why)) if why.starts_with("Not changed: With no roundups")),
        "{never:?}"
    );
    assert_eq!(of(store, &ann, base).await, kept, "unchanged");
    assert!(
        store.pending(ann.id, 10).await.unwrap().is_empty(),
        "nothing told"
    );

    assert!(
        set(
            &bosses,
            &row(base),
            None,
            &json!({ "roundup": "2h" }),
            SetBy::Desk
        )
        .await
        .is_err(),
        "no conversation to keep them for"
    );
}

#[tokio::test]
async fn a_change_in_desk_is_told_to_the_boss_and_a_row_that_no_longer_reads_is_passed_over() {
    let (bosses, ann, _) = served().await;
    let store = bosses.store.as_ref();
    let base = Cadence::default();
    let quiet = set(
        &bosses,
        &row(base),
        Some(&ann),
        &json!({ "preset": "very_quiet" }),
        SetBy::Desk,
    )
    .await
    .unwrap();
    let told = store.pending(ann.id, 10).await.unwrap();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].notice.kind, NoticeKind::Preference);
    assert_eq!(
        told[0].notice.text,
        format!(
            "Update settings changed in Desk: {}",
            describe(&quiet, Runtime::Conversation)
        )
    );
    assert_eq!(
        set(&bosses, &row(base), Some(&ann), &json!({}), SetBy::Desk)
            .await
            .unwrap(),
        quiet,
        "nothing given: what they are, nothing told"
    );
    assert_eq!(store.pending(ann.id, 10).await.unwrap().len(), 1);

    let was = store
        .update_settings(ann.id)
        .await
        .unwrap()
        .unwrap()
        .settings;
    let mut stale = Map::new();
    stale.insert("roundup".into(), json!("weekly"));
    assert!(store
        .set_update_settings(ann.id, Some(&was), &stale, SetBy::Desk)
        .await
        .unwrap()
        .is_some());
    assert_eq!(of(store, &ann, base).await, base);
}

#[tokio::test]
async fn two_changes_at_once_each_keep_their_keys_over_the_others() {
    let (bosses, ann, _) = served().await;
    let base = Cadence::default();
    let kept = row(base);
    let (roundup, notes) = (
        json!({ "roundup": "2h" }),
        json!({ "working_notes": "off" }),
    );
    let (one, two) = tokio::join!(
        set(&bosses, &kept, Some(&ann), &roundup, SetBy::Desk),
        set(&bosses, &kept, Some(&ann), &notes, SetBy::Chat),
    );
    one.unwrap();
    two.unwrap();
    let now = of(bosses.store.as_ref(), &ann, base).await;
    assert_eq!(
        (now.roundup, now.working_notes),
        (RoundupEvery::Minutes(120), WorkingNotes::Off),
        "neither lost"
    );
}

#[tokio::test]
async fn desk_is_shown_the_settings_where_they_are_kept_and_what_waits_for_the_roundup() {
    let (bosses, ann, _) = served().await;
    let store = bosses.store.as_ref();
    let hold = |kind, keeping| Held {
        id: Uuid::new_v4(),
        conversation: ann.id,
        kind,
        keeping,
        about: None,
        text: "x".into(),
        card: None,
        at: Utc::now(),
        roundup: None,
        settled_at: None,
    };
    for held in [
        hold(HeldKind::Progress, Keeping::Hold),
        hold(HeldKind::NeedsYou, Keeping::Hold),
        hold(HeldKind::Progress, Keeping::Keep),
    ] {
        assert!(store.hold(&held).await.unwrap());
    }
    let base = Cadence::default();
    let shown = shown(store, &row(base), base, chrono_tz::UTC, Some(&ann))
        .await
        .unwrap();
    assert_eq!(shown.preset, Some("balanced"));
    assert_eq!(shown.settings, base.written());
    assert_eq!(shown.options, OPTIONS);
    assert_eq!(shown.store, "person");
    assert_eq!(
        shown.held,
        Waiting {
            roundup: 2,
            kept: 1,
            needs_you: 1
        }
    );
    let said = serde_json::to_value(&shown).unwrap();
    for key in [
        "settings",
        "preset",
        "options",
        "nextRoundup",
        "held",
        "quietNow",
        "store",
    ] {
        assert!(said.get(key).is_some(), "{key} in {said}");
    }
    assert_eq!(
        said["held"],
        json!({ "roundup": 2, "kept": 1, "needsYou": 1 })
    );
    assert_eq!(said["settings"]["channels"], json!("on"));
    assert!(
        !said["options"]
            .as_array()
            .unwrap()
            .contains(&json!("channels")),
        "the channels setting is kept, and its switch offered no more: {said}"
    );

    let custom = Cadence {
        roundup: RoundupEvery::Minutes(30),
        ..Cadence::preset("very_quiet").unwrap()
    };
    let shown = shown_of(store, custom).await;
    assert_eq!(shown.preset, None, "Custom");
    assert_eq!(shown.held, Waiting::default(), "no conversation yet");
}

async fn shown_of(store: &dyn BossStore, cadence: Cadence) -> Shown {
    shown(store, &row(cadence), cadence, chrono_tz::UTC, None)
        .await
        .unwrap()
}

#[test]
fn the_line_following_the_settings_says_them_and_where_to_change_them() {
    let c = Cadence::default();
    assert_eq!(
        following(&c),
        format!(
            "I now follow your Updates settings: {} Change them beside this chat, or just tell me.",
            describe(&c, Runtime::Conversation)
        )
    );
}
