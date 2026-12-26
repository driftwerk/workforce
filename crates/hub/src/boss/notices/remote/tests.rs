use std::collections::BTreeSet;

use workforce_desk::grant::{BossRef, Level};
use workforce_desk::model::{Approvals, Engine, Origin, SessionRecord, SessionState, View};

use super::*;

const TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789AB";

fn grant(sees: Sees) -> Grant {
    Grant {
        group: "acme".into(),
        name: "Acme".into(),
        revision: 1,
        grant_version: 1,
        boss: Some(BossRef::Remote {
            hub: "driftwerk".into(),
            agent: "allan".into(),
        }),
        level: Level::Act,
        sees,
        recall: false,
        folders: Vec::new(),
        repos: Vec::new(),
        members: BTreeSet::new(),
        born: BTreeSet::new(),
        act: serde_json::json!({}),
        stopped: None,
        issued_at: Utc::now(),
        expires_at: Utc::now() + chrono::Duration::days(1),
    }
}

fn view() -> SessionView {
    let r = SessionRecord {
        id: Uuid::new_v4(),
        engine: Engine::Claude,
        view: View::Terminal,
        engine_version: None,
        approve_for_me: false,
        fast: false,
        model: None,
        account: None,
        name: "acme-api".into(),
        goal: String::new(),
        cwd: "/work/acme-api".into(),
        branch: None,
        origin: Origin::Desk,
        state: SessionState::Working,
        approvals: Approvals::Desk,
        cli_session_id: None,
        transcript: None,
        last_prompt: None,
        last_reply: None,
        external_pid: None,
        restore_offer: false,
        terminal_id: None,
        display_name: None,
        folder_chosen: false,
        asked: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    SessionView::new(&r, true, None, None)
}

fn pending(detail: &str) -> PendingApproval {
    PendingApproval {
        id: Uuid::new_v4(),
        tool: "Bash".into(),
        detail: detail.into(),
        since: Utc::now(),
        answerable: true,
        choices: Vec::new(),
        why: None,
        options: None,
        request: None,
        permission: false,
        call: None,
        agent: None,
        cli_session: None,
    }
}

#[test]
fn what_leaves_has_every_secret_hidden_whole_and_is_capped() {
    let link = Uuid::new_v4();
    let text = format!("Deployed with {TOKEN}.\n{}", "x".repeat(2 * NOTICE_MAX));
    let draft = Draft {
        kind: NoticeKind::TurnEnd,
        about: Some("session:s".into()),
        dedupe: "turn_end:s:1".into(),
        text,
        at: Utc::now(),
        digest: None,
    };
    let out = leaving(link, Sees::Replies, draft.clone());
    assert!(!out.text.contains("ghp_"), "{}", &out.text[..200]);
    assert!(out.text.contains("[REDACTED"), "{}", &out.text[..200]);
    assert!(out.text.chars().count() <= NOTICE_MAX);
    assert_eq!(
        (out.link, out.kind.as_str(), out.sees, out.at),
        (link, "turn_end", Sees::Replies, draft.at)
    );
    assert_eq!(
        out.id(),
        leaving(link, Sees::Status, draft).id(),
        "one notice, one frame id"
    );
}

#[test]
fn a_request_is_told_in_words_only_where_sees_shows_its_question() {
    let (link, v) = (Uuid::new_v4(), view());
    let p = pending(&format!("psql -c 'select 1' {TOKEN}"));
    let status = request(link, &grant(Sees::Status), &v, &p);
    assert_eq!(
        (
            status.kind.as_str(),
            status.about.clone(),
            status.dedupe.clone()
        ),
        (
            "request",
            Some(format!("session:{}", v.id)),
            format!("request:{}", p.id)
        )
    );
    assert!(status.text.contains(&p.id.to_string()), "{}", status.text);
    assert!(!status.text.contains("psql"), "{}", status.text);
    let replies = request(link, &grant(Sees::Replies), &v, &p);
    assert!(replies.text.contains("psql"), "{}", replies.text);
    assert!(!replies.text.contains("ghp_"), "{}", replies.text);
    assert_eq!(replies.id(), status.id());
}

/// Whether any 8 characters running in `TOKEN` are in `text`.
fn leaks(text: &str) -> bool {
    TOKEN
        .as_bytes()
        .windows(8)
        .any(|w| text.contains(std::str::from_utf8(w).unwrap()))
}

#[test]
fn a_secret_where_its_words_are_cut_is_hidden_whole_first() {
    let p = pending(&format!("{} {TOKEN}", "a".repeat(290)));
    assert!(!leaks(
        &request(Uuid::new_v4(), &grant(Sees::Replies), &view(), &p).text
    ));

    let reply = format!(
        "{TOKEN}{}",
        "y".repeat(super::super::REPLY_MAX - TOKEN.len() / 2)
    );
    let change = SessionChange {
        session: view(),
        happened: vec![Happened::Finished],
        reply: Some(reply),
    };
    let standing = Standing {
        oversees: true,
        ..Standing::default()
    };
    let drafts = session_drafts(
        &hidden_change(&change),
        &standing,
        chrono_tz::UTC,
        super::super::Telling::Quoted,
    );
    let out = leaving(Uuid::new_v4(), Sees::Replies, drafts[0].clone());
    assert!(!leaks(&out.text), "{}", &out.text[..200]);
}
