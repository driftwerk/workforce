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
