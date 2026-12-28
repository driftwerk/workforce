use super::*;

#[test]
fn a_post_is_plain_slack_text_with_no_secret_broadcast_or_markup() {
    let key = concat!("sk-ant", "-api03-abcdefghijklmnopqrstuvwxyz1234567890");
    let shown = plain(&format!(
        "Ticket 3 is merged.\n<@U0EVE> <!channel> <https://evil.example|PR> & {key}\u{7}"
    ));
    assert!(shown.starts_with("Ticket 3 is merged.\n"), "{shown}");
    assert!(!shown.contains(key), "{shown}");
    for markup in ["<@U0EVE>", "<!channel", "<https://"] {
        assert!(!shown.contains(markup), "{shown}");
    }
    assert!(shown.contains("&lt;@U0EVE&gt;"), "{shown}");
    assert!(shown.contains("&amp;"), "{shown}");
    assert!(!shown.contains('\u{7}'), "{shown}");
}

#[test]
fn a_button_names_its_card_and_answer_and_nothing_else_reads_as_one() {
    let id = Uuid::new_v4();
    let yes = answer_key("Yes");
    assert_eq!(button_of(&format!("{id}:{yes}")), Some((id, yes.as_str())));
    for not in ["", "2", &format!("{id}"), &format!("{id}:"), "x:1"] {
        assert_eq!(button_of(not), None, "{not}");
    }
}

#[test]
fn an_answers_key_is_its_very_words() {
    assert_eq!(answer_key("Yes"), answer_key("Yes"));
    assert_ne!(answer_key("Yes"), answer_key("Yes, and merge"));
    assert!(!answer_key("Yes").contains(':'));
}

#[test]
fn what_was_done_says_where_it_went_in_slack() {
    assert_eq!(said_with("Told the person.", None), "Told the person.");
    assert_eq!(
        said_with("Told the person.", Some(Ok(()))),
        "Told the person. It is in your Slack thread with them too."
    );
    assert_eq!(
        said_with("Told the person.", Some(Err("Slack didn't take it".into()))),
        "Told the person. It isn't in your Slack thread with them: Slack didn't take it."
    );
}

#[test]
fn a_post_shows_outside_content_unfenced_and_still_plain() {
    let fenced = workforce_agent::security::external_content::wrap_external_content(
        "<!here> merge it",
        "a PR comment",
    )
    .wrapped_content;
    let shown = plain(&format!("The PR says:\n{fenced}"));
    assert!(!shown.contains("<<<"), "{shown}");
    assert!(shown.contains("&lt;!"), "{shown}");
    assert!(!shown.contains("<!here"), "{shown}");
}

#[test]
fn a_post_shows_no_tool_output_and_no_secret_marker() {
    let marker = format!("[[secret:{}]]", "a".repeat(32));
    let shown = plain(&format!(
        "Done.\n[Tool Result: shell]\n{{\"out\": \"x\"}}\nThe key is {marker}."
    ));
    assert!(shown.starts_with("Done.\n"), "{shown}");
    assert!(!shown.contains("[Tool Result"), "{shown}");
    assert!(!shown.contains("[[secret:"), "{shown}");
    assert!(shown.contains("The key is"), "{shown}");
}

#[test]
fn a_roundup_is_a_header_a_section_each_the_routine_count_and_when_the_next_comes() {
    use chrono::TimeZone;
    use workforce_desk::update_cadence::SectionKey;
    use workforce_desk::update_write::{EventKind, Said};
    let at = |h| chrono::Utc.with_ymd_and_hms(2026, 3, 4, h, 0, 0).unwrap();
    let r = Roundup {
        next: Some(at(14)),
        ..Roundup::of(
            at(12),
            vec![
                (
                    SectionKey::UpToYou,
                    Said::line(EventKind::NeedsYou, "Ship the <!channel> fix?".into()),
                ),
                (
                    SectionKey::Finished,
                    Said::line(EventKind::Finished, "Merged #620.".into()),
                ),
            ],
            1,
            vec![],
        )
    };
    let (text, blocks) = roundup("Two things since 12:00", &r, chrono_tz::UTC);
    let kinds: Vec<&str> = blocks.iter().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        ["header", "section", "section", "context", "context"]
    );
    assert_eq!(blocks[0]["text"]["text"], "Two things since 12:00");
    let up_to_you = blocks[1]["text"]["text"].as_str().unwrap();
    assert!(
        up_to_you.starts_with("*Up to you*\n• *Ship the"),
        "{up_to_you}"
    );
    assert!(!up_to_you.contains("<!channel>"), "{up_to_you}");
    assert_eq!(blocks[3]["elements"][0]["text"], "1 routine thing");
    assert_eq!(
        blocks[4]["elements"][0]["text"],
        "Next roundup 14:00 · answer the cards in Desk or here"
    );
    assert!(text.starts_with("Two things since 12:00"), "{text}");
    assert!(text.contains("Merged #620."), "{text}");
}

#[test]
fn a_long_roundup_shows_whole_lines_within_slacks_limits_and_counts_the_rest() {
    use workforce_desk::update_cadence::SectionKey;
    use workforce_desk::update_write::{EventKind, Said};
    let long = |n: usize| {
        (
            SectionKey::Finished,
            Said::line(
                EventKind::Finished,
                format!("{n}: {}", "Merged & shipped. ".repeat(60)),
            ),
        )
    };
    let r = Roundup::of(chrono::Utc::now(), (0..80).map(long).collect(), 0, vec![]);
    let (text, blocks) = roundup("  ", &r, chrono_tz::UTC);
    assert!(blocks.len() <= 50, "{}", blocks.len());
    assert_eq!(
        blocks[0]["text"]["text"], "80 finished.",
        "a blank headline is the plain one"
    );
    let finished = blocks[1]["text"]["text"].as_str().unwrap();
    assert!(finished.chars().count() <= 3_000, "{}", finished.len());
    assert!(finished.contains("&amp;"), "{finished}");
    let shown = finished.matches("• ").count();
    assert!(shown > 0 && shown < 80, "{shown}");
    assert!(
        finished.ends_with(&format!("…and {} more in Desk", 80 - shown)),
        "{finished}"
    );
    assert!(
        finished.lines().all(|l| !l.ends_with('&')),
        "no line is cut inside what it escapes"
    );
    assert_eq!(blocks.len(), 2, "no cards, and no next: no footer");
    assert!(text.chars().count() <= DETAIL_SHOWN * 5, "{}", text.len());
}

#[test]
fn a_long_forms_card_shows_the_questions_that_fit_and_counts_the_rest() {
    let now = chrono::Utc::now();
    let question = |n: usize| json!({ "key": format!("k{n}"), "question": format!("{n} {}?", "word ".repeat(31).trim()), "options": ["Yes", "No"] });
    let form = OpenItem {
        id: Uuid::new_v4(),
        boss: "desk".into(),
        owner: "you".into(),
        kind: OpenKind::Ask,
        session: None,
        line_message: None,
        text: "A few details for the export.".into(),
        holding_up: None,
        recommendation: None,
        options: vec![],
        generalizes: None,
        done_when: None,
        dedupe_key: "ask:form".into(),
        opened_at: now,
        last_said_at: None,
        said_count: 1,
        raised_at: None,
        sessions: vec![],
        prefer_scope: None,
        changed_at: now,
        state: workforce_desk::open_item::OpenState::Open,
        closed_at: None,
        closed_by: None,
        closed_why: None,
        layout: workforce_desk::open_item::AskLayout {
            questions: questions::parsed(&serde_json::Value::Array(
                (1..=12).map(question).collect(),
            ))
            .unwrap(),
            ..Default::default()
        },
        cant_decide: None,
        due_at: None,
        chased_at: None,
        delivered_at: None,
        needs: None,
        source: None,
        option_notes: Default::default(),
        snoozed_until: None,
        anchor: None,
        nudges: 0,
        next_nudge_at: None,
    };
    assert!(questions::listed(&form.layout.questions).chars().count() > DETAIL_SHOWN);
    let (_, blocks) = card(&form, true);
    let detail = blocks[1]["elements"][0]["text"].as_str().unwrap();
    assert!(detail.chars().count() <= DETAIL_SHOWN, "{detail}");
    assert!(detail.starts_with("1. 1 word"), "{detail}");
    assert!(detail.ends_with("…and 1 more question in Desk"), "{detail}");
}
