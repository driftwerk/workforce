//! A boss on another hub that runs as one conversation there hears what
//! happens in its group from this engine's outbox (DW-868, H11): only its
//! grant's sessions, only what the grant's Sees shows, every secret hidden,
//! each notice sent until its hub acks it and never as an `event` frame.

use futures::StreamExt;

use super::uplink_client::{send, with_vault, HubToken, BOSS_HUB};
use super::*;
use crate::desk_uplink::{self, Ended, Uplink};

const TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789AB";
const SAID: &str = "only-a-boss-seeing-replies-reads-this";

/// A boss hub that readies `links` as said, offering `features`: every
/// frame the engine sends is kept in `got`, and each sent on `down` goes to
/// the engine; `{"close": true}` closes the socket.
struct BossHub {
    addr: std::net::SocketAddr,
    got: Arc<tokio::sync::Mutex<Vec<Value>>>,
    down: tokio::sync::mpsc::UnboundedSender<Value>,
}

impl BossHub {
    async fn start(links: Value, features: Value) -> Self {
        let got = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let (down, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let app = {
            let got = Arc::clone(&got);
            axum::Router::new().route(
                "/ws/desk-boss",
                axum::routing::get(move |ws: axum::extract::WebSocketUpgrade| {
                    let (got, rx, links, features) = (
                        Arc::clone(&got),
                        Arc::clone(&rx),
                        links.clone(),
                        features.clone(),
                    );
                    async move {
                        ws.on_upgrade(move |mut s| async move {
                            use axum::extract::ws::Message as M;
                            let nonce = base64::Engine::encode(
                                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                                [7u8; 32],
                            );
                            let challenge = json!({"type": "challenge", "nonce": nonce});
                            let _ = s.send(M::Text(challenge.to_string().into())).await;
                            let Some(Ok(M::Text(_hello))) = s.next().await else {
                                return;
                            };
                            let ready = json!({"type": "ready", "refused": [],
                                               "links": links, "features": features});
                            let _ = s.send(M::Text(ready.to_string().into())).await;
                            let mut rx = rx.lock().await;
                            loop {
                                tokio::select! {
                                    m = s.next() => match m {
                                        Some(Ok(M::Text(t))) => {
                                            got.lock().await.push(serde_json::from_str(&t).unwrap());
                                        }
                                        Some(Ok(_)) => {}
                                        _ => return,
                                    },
                                    d = rx.recv() => match d {
                                        Some(d) if d["close"] == json!(true) => return,
                                        Some(d) => {
                                            let _ = s.send(M::Text(d.to_string().into())).await;
                                        }
                                        None => return,
                                    },
                                }
                            }
                        })
                    }
                }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { addr, got, down }
    }

    /// The `notice` frames it got, in order.
    async fn notices(&self) -> Vec<Value> {
        self.got
            .lock()
            .await
            .iter()
            .filter(|f| f["type"] == "notice")
            .cloned()
            .collect()
    }

    /// Waits for the `notice` frames it got to be `n`.
    async fn notices_got(&self, n: usize) -> Vec<Value> {
        eventually("the notices sent up", async || {
            let got = self.notices().await;
            (got.len() >= n).then_some(got)
        })
        .await
    }
}

/// Grants `group`, with `members` in it, to Allan on Driftwerk at `sees`,
/// as the home's `revision`th write.
async fn grant(d: &Desk, group: &str, revision: i64, sees: &str, members: &[uuid::Uuid]) {
    let app = workforce_desk::sessions_router(d.clone(), Arc::new(HubToken));
    let (code, out) = send(
        &app,
        "PUT",
        &format!("/api/desk/grants/{group}"),
        "hub",
        json!({"grantVersion": 1, "revision": revision, "name": group,
               "boss": "remote:driftwerk/allan", "level": "act", "sees": sees,
               "members": members}),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{out}");
}

/// Holds a link to Allan on Driftwerk for `group`.
async fn hold(state: &Arc<GatewayState>, group: &str, link: uuid::Uuid) {
    let (code, _) = send(
        &desk_uplink::routes(Arc::clone(state)),
        "PUT",
        &format!("/api/desk/boss-links/{group}"),
        &state.auth_token,
        json!({"hub": "driftwerk", "hubUrl": BOSS_HUB, "canonicalHub": BOSS_HUB,
               "linkId": link, "tokenId": uuid::Uuid::new_v4(),
               "token": format!("wfb_{}", "abcdefghij".repeat(4)), "engineId": "devbox",
               "agentId": "allan", "expiresAt": chrono::Utc::now() + chrono::Duration::days(1)}),
    )
    .await;
    assert_eq!(code, StatusCode::NO_CONTENT);
}

/// An uplink of `state`'s engine, dialing `hub`.
fn uplink(state: &Arc<GatewayState>, crew: &Arc<CrewHub>, hub: &BossHub) -> Uplink {
    Uplink {
        state: Arc::clone(state),
        crew: Arc::clone(crew),
        limits: Default::default(),
        dial: Some(format!("ws://{}", hub.addr)),
        rates: Default::default(),
    }
}

/// What the link is owed now, oldest first.
async fn owed(d: &Desk, link: uuid::Uuid) -> Vec<workforce_desk::boss_outbox::Owed> {
    d.store()
        .outbox_due(link, chrono::Utc::now() + chrono::Duration::days(1), 100)
        .await
        .unwrap()
}

/// `url`'s session takes a prompt from the person and ends its turn on
/// `reply`.
async fn turn(url: &str, reply: &str) {
    hook(
        url,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": "go on"}),
    )
    .await;
    hook(
        url,
        json!({"hook_event_name": "Stop", "last_assistant_message": reply}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversing_remote_boss_hears_only_what_its_grant_shows_until_its_hub_acks_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let state = with_vault(dir.path());
        let d = desk(pool, dir.path()).await;
        let crew = CrewHub::start(
            Arc::clone(&state),
            d.clone(),
            FAST,
            CancellationToken::new(),
        );
        crate::boss::notices::install(
            &crew,
            &crate::boss::Bosses::local(Arc::new(crate::boss::store::MemoryBossStore::default())),
        );
        let mine = new_session(&d, dir.path(), "acme-api").await;
        let other = new_session(&d, dir.path(), "elsewhere").await;
        let item = workforce_desk::session_item(mine.id);
        d.change_layout(|l| l.create("acme", "Acme", std::slice::from_ref(&item), None))
            .await
            .unwrap();
        grant(&d, "acme", 1, "status", &[mine.id]).await;
        let (mine_url, other_url) = (
            hook_url(dir.path(), mine.id).await,
            hook_url(dir.path(), other.id).await,
        );
        for (url, s) in [(&mine_url, &mine), (&other_url, &other)] {
            hook(
                url,
                json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()}),
            )
            .await;
        }

        let link = uuid::Uuid::new_v4();
        hold(&state, "acme", link).await;
        let vault = state.vault.as_ref().unwrap();

        // Before its hub says it takes notices, none is kept for it.
        turn(&mine_url, "before the hub said").await;
        eventually("the turn's end kept", async || {
            d.store()
                .get(mine.id)
                .await
                .unwrap()
                .filter(|r| r.state == workforce_desk::model::SessionState::Done)
        })
        .await;
        assert!(owed(&d, link).await.is_empty());

        let hub = BossHub::start(json!([{"linkId": link, "notices": true}]), json!([])).await;
        let uplink = uplink(&state, &crew, &hub);
        let connect = || {
            let (u, held) = (uplink.clone(), desk_uplink::held_links(vault));
            tokio::spawn(async move { u.connect_once(BOSS_HUB, &held, None).await })
        };
        let close = || hub.down.send(json!({"close": true})).unwrap();

        // Its hub says so: kept, across sockets.
        let first = connect();
        eventually("the link kept as taking notices", async || {
            desk_uplink::held_links(vault)
                .iter()
                .any(|l| l.link_id == link && l.notices)
                .then_some(())
        })
        .await;
        close();
        assert!(matches!(first.await.unwrap(), Ended::Dropped(_)));

        // Away: a turn of its grant's session, at Status, and one of a
        // session outside it.
        turn(&mine_url, &format!("{SAID} with {TOKEN}")).await;
        turn(&other_url, "outside the grant").await;
        let [kept] = eventually("the turn's notice kept", async || {
            let o = owed(&d, link).await;
            (!o.is_empty()).then_some(o)
        })
        .await
        .try_into()
        .unwrap();
        eventually("the other session's turn kept", async || {
            d.store()
                .get(other.id)
                .await
                .unwrap()
                .filter(|r| r.state == workforce_desk::model::SessionState::Done)
        })
        .await;
        assert_eq!(
            owed(&d, link).await.len(),
            1,
            "never a session outside the grant"
        );
        assert_eq!(kept.kind, "turn_end");
        assert_eq!(kept.about, Some(format!("session:{}", mine.id)));
        assert_eq!(kept.sees, workforce_desk::grant::Sees::Status);
        assert!(
            !kept.text.contains(SAID) && !kept.text.contains("ghp_"),
            "{}",
            kept.text
        );

        // Back: it goes up at once; not acked, it goes again on the next
        // socket, the same frame.
        let second = connect();
        let [sent] = hub.notices_got(1).await.try_into().unwrap();
        assert_eq!(
            (
                &sent["linkId"],
                &sent["id"],
                &sent["kind"],
                &sent["about"],
                &sent["text"]
            ),
            (
                &json!(link),
                &json!(kept.id),
                &json!("turn_end"),
                &json!(kept.about),
                &json!(kept.text)
            )
        );
        // Another link's ack or refusal takes nothing of this one's.
        hub.down
            .send(
                json!({"type": "notice_ack", "linkId": uuid::Uuid::new_v4(), "ids": [kept.id],
                         "refused": [{"id": kept.id, "why": "not yours"}]}),
            )
            .unwrap();
        close();
        second.await.unwrap();
        let third = connect();
        let again = hub.notices_got(2).await;
        assert_eq!(again[1], sent, "sent again as it was");

        // Acked: never again.
        hub.down
            .send(json!({"type": "notice_ack", "linkId": link, "ids": [kept.id]}))
            .unwrap();
        eventually("acked", async || {
            owed(&d, link).await.is_empty().then_some(())
        })
        .await;

        // At Replies its reply goes, its secret hidden whole.
        grant(&d, "acme", 2, "replies", &[mine.id]).await;
        turn(&mine_url, &format!("{SAID} with {TOKEN}")).await;
        let replied = hub.notices_got(3).await[2].clone();
        let text = replied["text"].as_str().unwrap();
        assert!(text.contains(SAID), "{text}");
        assert!(
            !text.contains("ghp_") && text.contains("[REDACTED"),
            "{text}"
        );
        hub.down
            .send(json!({"type": "notice_ack", "linkId": link, "ids": [replied["id"]]}))
            .unwrap();
        eventually("acked", async || {
            owed(&d, link).await.is_empty().then_some(())
        })
        .await;

        // Written at Replies while away, then narrowed to Status before it
        // went: let go, never sent.
        close();
        third.await.unwrap();
        turn(&mine_url, "narrowed before it went").await;
        eventually("kept at Replies", async || {
            let o = owed(&d, link).await;
            (!o.is_empty()).then_some(())
        })
        .await;
        grant(&d, "acme", 3, "status", &[mine.id]).await;
        let fourth = connect();
        eventually("let go", async || {
            owed(&d, link).await.is_empty().then_some(())
        })
        .await;
        close();
        fourth.await.unwrap();

        // Kept while its session was the grant's, which then let it go:
        // never sent.
        turn(&mine_url, "out of the grant before it went").await;
        eventually("kept", async || {
            (!owed(&d, link).await.is_empty()).then_some(())
        })
        .await;
        grant(&d, "acme", 4, "status", &[]).await;
        let fifth = connect();
        eventually("let go", async || {
            owed(&d, link).await.is_empty().then_some(())
        })
        .await;
        close();
        fifth.await.unwrap();

        // One its hub refuses is let go, never sent again.
        grant(&d, "acme", 5, "status", &[mine.id]).await;
        let sixth = connect();
        turn(&mine_url, "refused").await;
        let refused = hub.notices_got(4).await[3].clone();
        hub.down
            .send(json!({"type": "notice_ack", "linkId": link, "ids": [],
                         "refused": [{"id": refused["id"], "why": "malformed"}]}))
            .unwrap();
        eventually("refused", async || {
            owed(&d, link).await.is_empty().then_some(())
        })
        .await;

        // A socket given up sends nothing more, its sender stopped with it.
        sixth.abort();
        turn(&mine_url, "after the socket was given up").await;
        eventually("kept", async || {
            (!owed(&d, link).await.is_empty()).then_some(())
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let tries: Vec<i32> = owed(&d, link).await.iter().map(|o| o.tries).collect();
        assert_eq!(tries, [0], "never sent");

        let got = hub.got.lock().await.clone();
        assert_eq!(hub.notices().await.len(), 4, "{got:?}");
        assert!(got.iter().all(|f| f["type"] != "event"), "{got:?}");
        let all = serde_json::to_string(&got).unwrap();
        assert!(!all.contains("narrowed before it went"), "{all}");
        assert!(!all.contains("ghp_"), "{all}");
        assert!(!all.contains("outside the grant"), "{all}");
    })
    .await;
}

/// A boss on another hub can't be held to what a phone may do, so what one
/// that may not run things said is told to it without its words; anyone
/// else's is told whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_elsewhere_isnt_shown_what_a_limited_phone_said() {
    use workforce_desk::crew::Party;
    use workforce_desk::line::{LineKind, LineMessage};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let state = with_vault(dir.path());
        let d = desk(pool, dir.path()).await;
        let stop = CancellationToken::new();
        let crew = CrewHub::start(state, d.clone(), FAST, stop);
        let s = new_session(&d, dir.path(), "acme-api").await;
        let item = workforce_desk::session_item(s.id);
        d.change_layout(|l| l.create("acme", "Acme", std::slice::from_ref(&item), None))
            .await
            .unwrap();
        grant(&d, "acme", 1, "replies", &[s.id]).await;
        let boss = workforce_desk::grant::BossRef::parse("remote:driftwerk/allan").unwrap();
        let (person, phone) = super::phone_words::phone_of(&crew, &d, false).await;
        let shown = async |phone: Option<uuid::Uuid>| {
            let m = workforce_desk::phone::speaking(phone, async {
                let (you, to) = (Party::you(), Party::session(&s));
                LineMessage::new(you, to, LineKind::Tell, "ship it".into(), 0)
            });
            crate::boss::notices::remote::shows_words(&crew, "acme", &boss, &m.await).await
        };
        assert!(shown(None).await, "said at the computer");
        assert!(!shown(Some(phone)).await);
        d.store()
            .phone_change(&person, phone, None, Some(true))
            .await
            .unwrap();
        assert!(shown(Some(phone)).await);
    })
    .await;
}

/// One socket carrying a link whose boss runs as one conversation and a
/// classic one: the first hears notices alone, the second `event` frames
/// alone, as it always has.
#[tokio::test(flavor = "multi_thread")]
async fn a_classic_link_beside_a_conversing_one_still_hears_events() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let state = with_vault(dir.path());
        let d = desk(pool, dir.path()).await;
        let crew = CrewHub::start(
            Arc::clone(&state),
            d.clone(),
            FAST,
            CancellationToken::new(),
        );
        crate::boss::notices::install(
            &crew,
            &crate::boss::Bosses::local(Arc::new(crate::boss::store::MemoryBossStore::default())),
        );
        let acme = new_session(&d, dir.path(), "acme-api").await;
        let globex = new_session(&d, dir.path(), "globex-api").await;
        for (group, s) in [("acme", &acme), ("globex", &globex)] {
            let item = workforce_desk::session_item(s.id);
            d.change_layout(|l| l.create(group, group, std::slice::from_ref(&item), None))
                .await
                .unwrap();
            grant(&d, group, 1, "replies", &[s.id]).await;
        }
        let (conversing, classic) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        hold(&state, "acme", conversing).await;
        hold(&state, "globex", classic).await;

        let hub = BossHub::start(
            json!([{"linkId": conversing, "notices": true}, {"linkId": classic}]),
            json!([]),
        )
        .await;
        let vault = state.vault.as_ref().unwrap();
        let (u, held) = (uplink(&state, &crew, &hub), desk_uplink::held_links(vault));
        let socket = tokio::spawn(async move { u.connect_once(BOSS_HUB, &held, None).await });
        eventually("the conversing link kept as taking notices", async || {
            desk_uplink::held_links(vault)
                .iter()
                .any(|l| l.link_id == conversing && l.notices)
                .then_some(())
        })
        .await;
        for (s, said) in [(&acme, "acme's turn"), (&globex, "globex's turn")] {
            let url = hook_url(dir.path(), s.id).await;
            hook(
                &url,
                json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()}),
            )
            .await;
            turn(&url, said).await;
        }

        let [notice] = hub.notices_got(1).await.try_into().unwrap();
        let event = eventually("the classic link's event", async || {
            let got = hub.got.lock().await;
            got.iter().find(|f| f["type"] == "event").cloned()
        })
        .await;
        assert_eq!(notice["linkId"], json!(conversing));
        assert!(
            notice["text"].as_str().unwrap().contains("acme's turn"),
            "{notice}"
        );
        assert_eq!(event["linkId"], json!(classic));
        assert!(
            event["line"].as_str().unwrap().contains("globex's turn"),
            "{event}"
        );
        let got = hub.got.lock().await.clone();
        assert!(
            got.iter().all(|f| match f["type"].as_str() {
                Some("event") => f["linkId"] == json!(classic),
                Some("notice") => f["linkId"] == json!(conversing),
                _ => true,
            }),
            "{got:?}"
        );
        socket.abort();
    })
    .await;
}

/// Allan's call of `tool` with `input` to Acme's grant, on `link` as its
/// call `id`.
async fn allans(
    crew: &Arc<CrewHub>,
    tool: &str,
    link: uuid::Uuid,
    id: uuid::Uuid,
    input: Value,
) -> crate::desk_crew::served::Served {
    use crate::desk_crew::served::{ServedCall, SERVED_UNSAID};
    crew.serve_crew(
        ServedCall {
            tool: tool.into(),
            input,
            boss: workforce_desk::grant::BossRef::Remote {
                hub: "driftwerk".into(),
                agent: "allan".into(),
            },
            link_id: Some(link.to_string()),
            call_id: Some(id.to_string()),
            ceiling: None,
            outside: Some(SERVED_UNSAID.to_string()),
        },
        "acme",
    )
    .await
}

/// Connects `state`'s engine once to a boss hub that readies `link` as
/// taking notices and offers `features`, until the engine keeps what it
/// said.
async fn ready_once(
    state: &Arc<GatewayState>,
    crew: &Arc<CrewHub>,
    link: uuid::Uuid,
    features: Value,
) {
    let cards = features.to_string().contains("cards");
    let hub = BossHub::start(json!([{"linkId": link, "notices": true}]), features).await;
    let vault = state.vault.as_ref().unwrap();
    let (u, held) = (uplink(state, crew, &hub), desk_uplink::held_links(vault));
    let socket = tokio::spawn(async move { u.connect_once(BOSS_HUB, &held, None).await });
    eventually("the link kept as the hub said", async || {
        desk_uplink::held_links(vault)
            .iter()
            .any(|l| l.link_id == link && l.notices && l.cards == cards)
            .then_some(())
    })
    .await;
    hub.down.send(json!({"close": true})).unwrap();
    socket.await.unwrap();
}

/// A call a conversing remote boss's grant leaves to the person is one card
/// here, kept with its link and sent up for its hub to put before them, the
/// boss told so; "Do it" does it as the person's own and "Dismiss" doesn't,
/// and each answer goes up to the boss as the person's doing. A hub that
/// doesn't put cards before the person, or a link that takes no notices, is
/// sent none and the boss is told nothing was; a session the grant could
/// never start is refused, never a card.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_call_left_to_the_person_is_one_card_sent_up_and_its_answer_told_back() {
    use crate::desk_crew::served::ServedStatus;
    use workforce_desk::crew::Suggestion;

    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let state = with_vault(dir.path());
        let d = desk(pool, dir.path()).await;
        let crew = CrewHub::start(
            Arc::clone(&state),
            d.clone(),
            FAST,
            CancellationToken::new(),
        );
        let mine = new_session(&d, dir.path(), "acme-api").await;
        let item = workforce_desk::session_item(mine.id);
        d.change_layout(|l| l.create("acme", "Acme", std::slice::from_ref(&item), None))
            .await
            .unwrap();
        grant(&d, "acme", 1, "status", &[mine.id]).await;
        let link = uuid::Uuid::new_v4();
        hold(&state, "acme", link).await;
        let told = |message: &str| {
            json!({"session_id": mine.id, "message": message, "reason": "It is behind main."})
        };
        let nothing_put = |r: &crate::desk_crew::served::Served| {
            assert_eq!(r.status, ServedStatus::Suggested, "{:?}", r.body);
            assert!(r.body["card"].is_null(), "{:?}", r.body);
            assert!(
                r.body["note"]
                    .as_str()
                    .unwrap()
                    .contains("Nothing was put before the person"),
                "{:?}",
                r.body
            );
        };

        // Its hub takes notices but puts no cards before the person: none.
        ready_once(&state, &crew, link, json!(["asks", "decide"])).await;
        let r = allans(&crew, "crew.nudge", link, uuid::Uuid::new_v4(), told("Pull first.")).await;
        nothing_put(&r);
        assert!(d.store().suggestions(10).await.unwrap().is_empty());
        assert!(owed(&d, link).await.is_empty());

        // It does: Allan doesn't run the session, so telling it is the
        // person's, one card.
        ready_once(&state, &crew, link, json!(["asks", "decide", "cards"])).await;
        let first = uuid::Uuid::new_v4();
        let r = allans(&crew, "crew.nudge", link, first, told("Rebase on main.")).await;
        assert_eq!(r.status, ServedStatus::Suggested, "{:?}", r.body);
        let said = r.body["said"].as_str().unwrap();
        assert!(said.starts_with("Suggested to the person (card "), "{said}");
        let id = r.body["card"].as_str().unwrap().to_string();
        let card = d.store().suggestion(&id).await.unwrap().unwrap();
        assert_eq!(card.action["link"], json!(link), "its answer goes back on its link");
        assert_eq!(card.action["shown"], json!(card.text));
        let [sent]: [workforce_desk::boss_outbox::Owed; 1] =
            owed(&d, link).await.try_into().unwrap();
        assert_eq!(
            (sent.kind.as_str(), sent.about.clone(), sent.text.as_str()),
            ("card", Some(format!("card:{id}")), card.text.as_str())
        );

        // The same call sent again makes no second card.
        let again = allans(&crew, "crew.nudge", link, first, told("Rebase on main.")).await;
        assert_eq!(again.status, ServedStatus::Suggested, "{:?}", again.body);
        assert_eq!(d.store().suggestions(10).await.unwrap().len(), 1);
        assert_eq!(owed(&d, link).await.len(), 1);

        // "Do it": done as the person's own, and told back.
        crew.accept(&card).await.unwrap();
        let line = d.line_thread(mine.id, None, None).await.unwrap();
        assert!(
            line.iter()
                .any(|m| m.text.contains("Rebase on main.") && m.from.kind == PartyKind::You),
            "{line:?}"
        );
        let done = Suggestion {
            state: SuggestionState::Done,
            ..card
        };
        d.store().put_suggestion(&done).await.unwrap();
        crew.card_answered(&done).await;

        // "Dismiss": nothing done, and told back.
        let r = allans(
            &crew,
            "crew.nudge",
            link,
            uuid::Uuid::new_v4(),
            told("Squash your commits."),
        )
        .await;
        let other = d
            .store()
            .suggestion(r.body["card"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        let dismissed = Suggestion {
            state: SuggestionState::Dismissed,
            ..other
        };
        d.store().put_suggestion(&dismissed).await.unwrap();
        crew.card_answered(&dismissed).await;
        let line = d.line_thread(mine.id, None, None).await.unwrap();
        assert!(!line.iter().any(|m| m.text.contains("Squash")), "{line:?}");

        // A request whose words the grant hides: its card is shown to the
        // boss, and its answer told, without them.
        let r = allans(
            &crew,
            "crew.approve",
            link,
            uuid::Uuid::new_v4(),
            json!({"session_id": mine.id, "approval_id": uuid::Uuid::new_v4(),
                   "reason": "It waits on you."}),
        )
        .await;
        let hidden = "Allow acme-api's request";
        assert_eq!(r.body["suggested"], json!(hidden), "{:?}", r.body);
        let request = d
            .store()
            .suggestion(r.body["card"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(request.text, hidden, "the person reads it whole");
        let request = Suggestion {
            state: SuggestionState::Dismissed,
            ..request
        };
        d.store().put_suggestion(&request).await.unwrap();
        crew.card_answered(&request).await;
        let up = owed(&d, link).await;
        let sent = |dedupe: String| {
            let id = uuid::Uuid::new_v5(&link, dedupe.as_bytes());
            up.iter().find(|o| o.id == id).unwrap().text.clone()
        };
        assert_eq!(sent(format!("card:{}", request.id)), hidden);
        let answered = sent(format!("suggestion:{}:dismissed", request.id));
        assert!(
            answered.contains(hidden) && !answered.contains(&request.text),
            "{answered}"
        );

        let owed = owed(&d, link).await;
        let answer = |card: &str, state: &str| {
            let id = uuid::Uuid::new_v5(&link, format!("suggestion:{card}:{state}").as_bytes());
            owed.iter().find(|o| o.id == id).cloned().unwrap()
        };
        let (accepted, dropped) = (answer(&done.id, "accepted"), answer(&dismissed.id, "dismissed"));
        for (o, words) in [
            (&accepted, "accepted your card, and it was done"),
            (&dropped, "dismissed your card; nothing was done"),
        ] {
            assert_eq!(o.kind, "person_elsewhere");
            assert_eq!(o.about, Some(format!("session:{}", mine.id)));
            assert!(o.text.contains(words), "{}", o.text);
        }

        // One its hub refuses, or that is let go unsent, never reached the
        // person: it is withdrawn.
        let r = allans(
            &crew,
            "crew.nudge",
            link,
            uuid::Uuid::new_v4(),
            told("Drop the stash."),
        )
        .await;
        let unshown = r.body["card"].as_str().unwrap().to_string();
        let frame = uuid::Uuid::new_v5(&link, format!("card:{unshown}").as_bytes());
        let dropped = d.store().outbox_drop(link, &[frame]).await.unwrap();
        crew.withdraw_dropped(&dropped).await;
        assert_eq!(
            d.store().suggestion(&unshown).await.unwrap().unwrap().state,
            SuggestionState::Dismissed
        );

        // A link that takes no notices: none.
        let r = allans(
            &crew,
            "crew.nudge",
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            told("Pull first."),
        )
        .await;
        nothing_put(&r);

        // A session outside the grant's folders is never offered.
        let r = allans(
            &crew,
            "crew.start_session",
            link,
            uuid::Uuid::new_v4(),
            json!({"folder": dir.path().to_string_lossy(), "goal": "Fix the date picker",
                   "reason": "Next up."}),
        )
        .await;
        assert_eq!(r.status, ServedStatus::Refused, "{:?}", r.body);
        assert!(
            r.body["error"].as_str().unwrap().contains("isn't one of acme's folders"),
            "{:?}",
            r.body
        );
        assert_eq!(d.store().suggestions(10).await.unwrap().len(), 4);
    })
    .await;
}
