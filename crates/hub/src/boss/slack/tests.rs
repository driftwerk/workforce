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
    assert_eq!(button_of(&format!("{id}:2")), Some((id, 2)));
    for not in [
        "",
        "2",
        &format!("{id}"),
        &format!("{id}:x"),
        "x:1",
        &format!("{id}:-1"),
    ] {
        assert_eq!(button_of(not), None, "{not}");
    }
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
