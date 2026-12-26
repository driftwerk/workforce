use chrono::Utc;
use uuid::Uuid;

use super::*;
use crate::boss::store::ItemKind;

fn ask(main: Uuid, dedupe: &str, title: &str, detail: &str) -> WorkItem {
    let now = Utc::now();
    WorkItem {
        kind: ItemKind::Ask,
        title: title.into(),
        detail: detail.into(),
        source: Some(format!("asked:{dedupe}")),
        ..work::blank(asks::ask_id(main, dedupe), main, now, now)
    }
}

#[test]
fn a_helper_hangs_on_the_persons_own_row_when_they_wrote_in_the_dm() {
    let main = Uuid::new_v4();
    let theirs = ask(main, "dm:m1", "Why is the export slow?", "");
    assert_eq!(anchor_of(main, &theirs), (person::row_id(main, "m1"), true));
}

#[test]
fn a_helper_on_words_from_elsewhere_hangs_on_a_row_of_its_own() {
    let main = Uuid::new_v4();
    for dedupe in ["slack:1700000000.0001", "thread:t1:m2", "hub"] {
        let elsewhere = ask(main, dedupe, "Why is the export slow?", "");
        let (row, own) = anchor_of(main, &elsewhere);
        assert!(!own, "{dedupe}");
        assert_eq!(
            row,
            Uuid::new_v5(&main, format!("helper:{}", elsewhere.id).as_bytes()).to_string()
        );
        assert_ne!(
            row,
            anchor_of(Uuid::new_v4(), &elsewhere).0,
            "each main its own"
        );
    }
}

#[test]
fn a_helper_is_briefed_with_the_persons_whole_words() {
    let main = Uuid::new_v4();
    let short = ask(main, "dm:m1", "Why is the export slow?", "");
    assert_eq!(words_of(&short), "Why is the export slow?");
    let whole = "Why is the export slow?\nIt took an hour last night.";
    let long = ask(main, "dm:m2", "Why is the export slow?", whole);
    assert_eq!(words_of(&long), whole);
}

#[test]
fn a_helper_is_named_by_its_request_clipped() {
    let main = Uuid::new_v4();
    let named = name(&ask(main, "dm:m1", "Why is the export slow?", ""));
    assert_eq!(named, "the helper on “Why is the export slow?”");
    let long = name(&ask(main, "dm:m2", &"x".repeat(200), ""));
    assert!(long.chars().count() < 100, "{long}");
}

#[test]
fn an_answer_is_known_by_its_helper_and_the_requests_it_finishes() {
    let main = Uuid::new_v4();
    let (one, two) = (
        ask(main, "dm:m1", "Why is the export slow?", ""),
        ask(main, "dm:m2", "And the import?", ""),
    );
    let helper = Uuid::new_v4();
    let both = answer_id(helper, 0, &[one.clone(), two.clone()]);
    assert_eq!(both, answer_id(helper, 0, &[two.clone(), one.clone()]));
    assert_ne!(both, answer_id(helper, 0, std::slice::from_ref(&one)));
    assert_ne!(
        both,
        answer_id(helper, 3, &[one.clone(), two.clone()]),
        "started again"
    );
    assert_ne!(both, answer_id(Uuid::new_v4(), 0, &[one, two]));
}
