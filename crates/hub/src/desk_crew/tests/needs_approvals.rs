//! Approvals and plans in the person's Needs you list (DW-972 §6): a card
//! of grouped asks is one item however many requests join it, its card in
//! the boss's DM its anchor; its answer decides every request still on it,
//! as the person, and nothing else settles it from the list; a card decided
//! anywhere else settles it; a plan waiting on the person is one item a
//! revision, answered with the plan's decision; and either alerts the
//! person once, by its item's popup, its own card quiet.

use super::*;
use crate::approvals::grant;
use crate::approvals::store::{
    ApprovalCard, ApprovalOutcome, PendingApprovalStore, SqlitePendingApprovalStore,
};
use workforce_agent::runner::{PendingApprovalCore, RunKind, RunSource};
use workforce_common::channels::desk::{DeliveryKind, DeskPlace, DeskTarget};
use workforce_desk::crew::{Extras, ItemRefused, MentionedPlan, NeedsAct};
use workforce_desk::needs_you::approvals::{
    Decided, ALLOW, ALLOW_EVERYONE, APPROVE_ALL, APPROVE_PLAN, CARD_KEY, GRANT_REFUSAL, NO,
    PLAN_KEY,
};
use workforce_desk::needs_you::{default_setting, NeedsFrom, NeedsKind, NeedsState};
use workforce_desk::needs_you_store::ChangedBy;
use workforce_desk::open_item::{ClosedBy, OpenItem, OpenState};
use workforce_desk::open_item_store::Opened;

/// Robin's daily books job asks `person` alone to update an entry, as `id`.
fn asked(store: &dyn PendingApprovalStore, person: &str, id: &str) {
    asked_for(store, person, id, "ledger.entry_update");
}

/// [`asked`], for `tool`.
fn asked_for(store: &dyn PendingApprovalStore, person: &str, id: &str, tool: &str) {
    let core = PendingApprovalCore {
        request_id: id.into(),
        agent_id: "robin".into(),
        session_key: "scheduler:j1".into(),
        channel_id: String::new(),
        requester_user_id: person.into(),
        tool_name: tool.into(),
        tool_input: json!({ "id": id }),
        reason: "Changes your books".into(),
        allow_self_approval: true,
        approver_user_ids: vec![person.into()],
        ttl: Duration::from_secs(3600),
        chat: false,
        origin: None,
        content_scope: None,
        source: Some(RunSource::new(RunKind::Job, "j1", "Daily books")),
    };
    store
        .insert_core(
            &core,
            None,
            None,
            chrono::Utc::now() + chrono::Duration::hours(1),
        )
        .unwrap();
    store.add_target(id, person, "").unwrap();
}

/// The card `opener` claims for `batch` in `agent`'s DM with `person`: the
/// card that stands.
fn carded(
    store: &dyn PendingApprovalStore,
    batch: &str,
    opener: &str,
    agent: &str,
    person: &str,
) -> ApprovalCard {
    let since = store.get(opener).unwrap().unwrap().created_at;
    let card = ApprovalCard {
        agent: agent.into(),
        owner: person.into(),
        channel: DESK_CHANNEL.into(),
        place: DeskPlace::Dm { thread: None },
        message_id: crate::approvals::card::message_id(batch, since),
        opener: opener.into(),
        since,
    };
    store.claim_card(opener, batch, &card).unwrap()
}

/// The item of `card`, open or not.
async fn item_of(d: &Desk, card: &ApprovalCard) -> Option<OpenItem> {
    d.store()
        .needs_listed(chrono::Utc::now() - chrono::Duration::hours(1))
        .await
        .unwrap()
        .into_iter()
        .find(|i| {
            matches!(Decided::of(&i.dedupe_key), Some(Decided::Card(c)) if c.card.to_string() == card.message_id)
        })
}

/// The popups of item `id` to `person` nobody has acted on.
async fn popups(person: &str, id: uuid::Uuid) -> usize {
    crate::notices::install(&Default::default())
        .await
        .unwrap()
        .open_items(person)
        .await
        .unwrap()
        .iter()
        .filter(|(_, item)| *item == id)
        .count()
}

/// Whether card `card`, as posted in its chat, notifies the person: none
/// when it says nothing of it.
fn notifies(crew: &CrewHub, card: &ApprovalCard) -> Option<bool> {
    let svc = crew.state.registry.get(&card.agent).unwrap();
    let head = svc
        .sessions
        .find(DESK_CHANNEL, &card.owner)
        .unwrap()
        .unwrap();
    svc.sessions
        .get(&head.id)
        .unwrap()
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.id == card.message_id)
        .expect("the card posted")
        .desk
        .and_then(|d| d.notify)
}

/// Posts every card left unposted, as the hub does once their posting is
/// overdue.
async fn posted(crew: &CrewHub, store: &Arc<dyn PendingApprovalStore>) {
    crate::approvals::card::repost(
        &crew.state.registry,
        store,
        chrono::Utc::now() + chrono::Duration::minutes(3),
    )
    .await;
}

/// A hub whose boss oversees Robin, with `person`'s DM open and Robin's
/// approvals kept: the boss, the crew, its Desk and the approvals.
async fn approvals_hub(
    base: &Path,
    pool: workforce_postgres::PostgresPool,
    person: &str,
) -> (
    Arc<AgentService>,
    Arc<CrewHub>,
    Desk,
    Arc<dyn PendingApprovalStore>,
) {
    let (robin, _) = agent_configured(base, "robin", "ok", &[], |c| c.desk.enabled = true).await;
    let (overseer, crew, d, _llm) = overseeing(
        base,
        pool,
        "ok",
        "[oversight]\nenabled = true\n",
        std::slice::from_ref(&robin),
    )
    .await;
    let dm = overseer
        .sessions
        .get_or_create(DESK_CHANNEL, person, "desk")
        .unwrap();
    overseer.sessions.save(&dm).unwrap();
    let store: Arc<dyn PendingApprovalStore> =
        Arc::new(SqlitePendingApprovalStore::in_memory().unwrap());
    for service in [&robin, &overseer] {
        service.set_pending_approval_store(Arc::clone(&store));
    }
    (overseer, crew, d, store)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_card_of_asks_is_one_item_decided_only_by_its_decisions() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let person = uuid::Uuid::new_v4().to_string();
        let (_overseer, crew, d, store) = approvals_hub(&base, pool, &person).await;
        crate::notices::install(&Default::default()).await.unwrap();
        asked(store.as_ref(), &person, "r1");
        asked(store.as_ref(), &person, "r2");
        let card = carded(store.as_ref(), "books1", "r1", "desk", &person);
        assert_eq!(
            carded(store.as_ref(), "books1", "r2", "desk", &person),
            card,
            "the second request joins the card"
        );

        crew.sync_approvals().await;
        crew.sync_approvals().await;
        let open = d.store().items_keyed_from(CARD_KEY).await.unwrap();
        assert_eq!(open.len(), 1, "one item for the card: {open:?}");
        let item = &open[0];
        assert_eq!(
            item.anchor.as_deref(),
            Some(card.message_id.as_str()),
            "the card in the boss's DM is the item's card"
        );
        eventually("its item's one popup", async || {
            (popups(&person, item.id).await == 1).then_some(())
        })
        .await;
        let n = crew
            .needs_listed()
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.id == item.id)
            .expect("in the list");
        assert_eq!((n.kind, n.state), (NeedsKind::Approval, NeedsState::Open));
        assert!(n.blocking, "a job waits on it");
        assert!(n.title.starts_with("Robin wants to"), "{}", n.title);
        assert!(
            n.holding_up
                .as_deref()
                .unwrap_or_default()
                .contains("Daily books"),
            "{:?}",
            n.holding_up
        );
        let at = n.approval.clone().expect("its card");
        assert_eq!(
            (
                at.batch.as_str(),
                at.card.to_string(),
                at.since.timestamp_micros()
            ),
            (
                "books1",
                card.message_id.clone(),
                card.since.timestamp_micros()
            )
        );

        for act in [NeedsAct::Dismiss, NeedsAct::Delegate] {
            assert!(
                matches!(
                    crew.needs_act(item.id, act, None).await,
                    Err(ItemRefused::Cant(_))
                ),
                "only a decision settles it"
            );
        }
        assert!(matches!(
            crew.needs_act(item.id, NeedsAct::Answer("Only the first".into()), None)
                .await,
            Err(ItemRefused::Cant(_))
        ));
        let answered = crew
            .needs_act(item.id, NeedsAct::Answer(APPROVE_ALL.into()), None)
            .await
            .unwrap();
        assert_eq!(answered.state, NeedsState::Answered);
        assert_eq!(answered.result.as_deref(), Some("You approved all 2."));
        assert!(
            !answered.undo,
            "a decision can't be taken back from the list"
        );
        for request in ["r1", "r2"] {
            let row = store.get(request).unwrap().unwrap();
            assert_eq!(
                (row.status.as_str(), row.resolved_by.as_deref()),
                ("approved", Some(person.as_str())),
                "{request} is decided as the person"
            );
        }
        assert!(matches!(
            crew.needs_act(item.id, NeedsAct::Undo, None).await,
            Err(ItemRefused::Cant(_))
        ));

        asked(store.as_ref(), &person, "r3");
        let next = carded(store.as_ref(), "books1", "r3", "desk", &person);
        assert_ne!(
            next, card,
            "once the card folded, the next request opens a new one"
        );
        crew.sync_approvals().await;
        let again = item_of(&d, &next).await.expect("the new card's item");
        assert_ne!(again.id, item.id, "a new card is an item of its own");
        assert_eq!(again.state, OpenState::Open);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_ask_raised_in_a_conversation_lands_in_needs_you_with_its_answers() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let person = uuid::Uuid::new_v4().to_string();
        let (overseer, crew, d, store) = approvals_hub(&base, pool, &person).await;
        let ask = grant::Ask {
            skill: "pr-board".into(),
            contract: "c1".into(),
            build: None,
            description: "Reads pull requests from GitHub.".into(),
            tools: vec![grant::AskedTool {
                tool: "github.pulls_list".into(),
                does: "List open pull requests.".into(),
                reads: true,
            }],
            hosts: vec![],
            reach: "yours, visible to private".into(),
        };
        let row =
            grant::kept(&overseer, store.as_ref(), &person, &ask, ask.reason("Desk")).unwrap();
        let dm = DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false);
        assert!(
            crate::approvals::card::ask(
                &overseer,
                &store,
                &row,
                Some(&person),
                crate::approvals::place::Place::Conversation(dm),
            )
            .await,
            "its card is in the conversation"
        );
        let card = store
            .get(&row.request_id)
            .unwrap()
            .unwrap()
            .card
            .expect("its card");

        crew.sync_approvals().await;
        let item = item_of(&d, &card).await.expect("its item in Needs you");
        assert_eq!(
            item.options,
            [ALLOW, NO],
            "a non-admin is offered Allow and No"
        );
        let n = crew
            .needs_listed()
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.id == item.id)
            .expect("in the list");
        assert_eq!((n.kind, n.state), (NeedsKind::Approval, NeedsState::Open));
        assert!(
            crew.needs_act(item.id, NeedsAct::Answer(ALLOW_EVERYONE.into()), None)
                .await
                .is_err(),
            "an answer its item doesn't offer them decides nothing"
        );
        assert!(
            matches!(
                crew.needs_act(item.id, NeedsAct::Answer(APPROVE_ALL.into()), None).await,
                Err(ItemRefused::Cant(why)) if why == GRANT_REFUSAL
            ),
            "a request card's answer doesn't answer a grant"
        );
        let phone = connected(&d, &person).await;
        let on_the_phone = async |answer: &str| {
            crew.phone_may(&phone, item.id, &NeedsAct::Answer(answer.into()))
                .await
        };
        for allows in [ALLOW, ALLOW_EVERYONE] {
            assert_eq!(
                on_the_phone(allows).await,
                Err(workforce_desk::phone::PhoneRefused::NeedsFaceId),
                "a grant stands from then on"
            );
        }
        assert_eq!(on_the_phone(NO).await, Ok(()));
        assert!(store.get(&row.request_id).unwrap().unwrap().is_pending());
        let answered = crew
            .needs_act(item.id, NeedsAct::Answer(NO.into()), None)
            .await
            .unwrap();
        assert_eq!(answered.state, NeedsState::Answered);
        let decided = store.get(&row.request_id).unwrap().unwrap();
        assert_eq!(
            (decided.status.as_str(), decided.resolved_by.as_deref()),
            ("denied", Some(person.as_str()))
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_card_elsewhere_gets_its_own_card_in_the_boss_dm_and_settles_however_it_is_decided() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let person = uuid::Uuid::new_v4().to_string();
        let (_overseer, crew, d, store) = approvals_hub(&base, pool, &person).await;
        asked(store.as_ref(), &person, "s1");
        let own = carded(store.as_ref(), "books2", "s1", "robin", &person);
        posted(&crew, &store).await;
        assert_eq!(
            notifies(&crew, &own),
            Some(false),
            "Robin's card is quiet: its item's popup is the one alert of it"
        );
        crew.sync_approvals().await;
        let item = eventually("the item's own card in the boss's DM", async || {
            item_of(&d, &own).await.filter(|i| i.anchor.is_some())
        })
        .await;
        assert_eq!(item.boss, "desk", "kept by the boss Robin answers to");
        assert_ne!(
            item.anchor.as_deref(),
            Some(own.message_id.as_str()),
            "Robin's own chat isn't the boss's DM"
        );

        assert!(store
            .claim("s1", ApprovalOutcome::Denied, "approver-2")
            .unwrap());
        crew.sync_approvals().await;
        let closed = d.store().open_item(item.id).await.unwrap().unwrap();
        assert_eq!(
            (closed.state, closed.closed_by, closed.closed_why.as_deref()),
            (
                OpenState::Closed,
                Some(ClosedBy::Lapsed),
                Some("It was settled without you.")
            )
        );

        asked(store.as_ref(), &person, "s2");
        let lapsing = carded(store.as_ref(), "books3", "s2", "desk", &person);
        crew.sync_approvals().await;
        let open = item_of(&d, &lapsing).await.expect("its item");
        assert!(store
            .claim("s2", ApprovalOutcome::Expired, "sweeper")
            .unwrap());
        crew.sync_approvals().await;
        let lapsed = d.store().open_item(open.id).await.unwrap().unwrap();
        assert_eq!(
            (lapsed.state, lapsed.closed_why.as_deref()),
            (OpenState::Closed, Some("It lapsed."))
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn with_agents_switched_off_no_card_is_an_item() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let person = uuid::Uuid::new_v4().to_string();
        let (_overseer, crew, d, store) = approvals_hub(&base, pool, &person).await;
        asked(store.as_ref(), &person, "t1");
        let card = carded(store.as_ref(), "books4", "t1", "desk", &person);
        crew.sync_approvals().await;
        let item = item_of(&d, &card).await.expect("its item");
        d.store()
            .needs_sources_set(
                &[workforce_desk::needs_you::SourceSetting {
                    enabled: false,
                    ..default_setting(NeedsFrom::Agents)
                }],
                ChangedBy::Desk,
            )
            .await
            .unwrap();
        crew.sync_approvals().await;
        let closed = d.store().open_item(item.id).await.unwrap().unwrap();
        assert_eq!(closed.state, OpenState::Closed);
        asked(store.as_ref(), &person, "t2");
        let own = carded(store.as_ref(), "books5", "t2", "robin", &person);
        posted(&crew, &store).await;
        assert_eq!(
            notifies(&crew, &own),
            None,
            "with no item to carry it, a card alerts as it always did"
        );
        eventually(
            "nothing open while agents are off, once a look begun before they went off is done",
            async || {
                crew.sync_approvals().await;
                d.store()
                    .items_keyed_from(CARD_KEY)
                    .await
                    .unwrap()
                    .is_empty()
                    .then_some(())
            },
        )
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_waiting_on_the_person_is_an_item_answered_with_the_plans_decision() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, state, d, _llm) =
            super::plans::hub_with(dir.path(), pool, "[oversight]\nenabled = true\n").await;
        let plan = super::plans::proposed(&d, dir.path(), 1).await;
        let id = plan.summary.plan.id;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        crew.sync_approvals().await;
        let item = eventually("the plan's item", async || {
            d.store()
                .items_keyed_from(PLAN_KEY)
                .await
                .unwrap()
                .into_iter()
                .next()
        })
        .await;
        assert_eq!(
            Decided::of(&item.dedupe_key),
            Some(Decided::Plan(
                workforce_desk::needs_you::approvals::PlanRef { id, revision: 1 }
            ))
        );
        assert_eq!(item.options, [APPROVE_PLAN]);
        let answered = crew
            .needs_act(item.id, NeedsAct::Answer(APPROVE_PLAN.into()), None)
            .await
            .unwrap();
        assert_eq!(
            (answered.state, answered.result.as_deref()),
            (NeedsState::Answered, Some("You approved it."))
        );
        assert_eq!(
            d.plan(id).await.unwrap().summary.plan.approved_revision,
            Some(1)
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plans_card_in_the_boss_dm_is_its_items_card() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, _llm) =
            super::plans::hub_with(dir.path(), pool, "[oversight]\nenabled = true\n").await;
        let plan = super::plans::proposed(&d, dir.path(), 1).await.summary.plan;
        let card = uuid::Uuid::new_v4().to_string();
        let extras = Extras {
            plan: Some(MentionedPlan {
                id: plan.id,
                revision: plan.revision,
            }),
            ..Default::default()
        };
        d.store().put_extras(&card, "desk", &extras).await.unwrap();
        crate::desk_surface::deliver_as(
            &overseer,
            PERSON,
            &DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false),
            crate::desk_surface::Delivery::text(
                DeliveryKind::Plan,
                "Desk's plan for you to review",
            ),
            card.clone(),
        )
        .await
        .unwrap();
        crate::notices::install(&Default::default()).await.unwrap();
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        crew.sync_approvals().await;
        let item = eventually("the plan's item", async || {
            d.store()
                .items_keyed_from(PLAN_KEY)
                .await
                .unwrap()
                .into_iter()
                .next()
        })
        .await;
        assert_eq!(
            item.anchor.as_deref(),
            Some(card.as_str()),
            "the plan's card is the item's card, never a second card beside it"
        );
        eventually("its item's one popup", async || {
            (popups(PERSON, item.id).await == 1).then_some(())
        })
        .await;
    })
    .await;
}

/// A phone of `person`'s, connected, that may not run things.
async fn connected(d: &Desk, person: &str) -> workforce_desk::phone::Phone {
    let phone = workforce_desk::phone_store::testing::paired(d.store(), person, false).await;
    let holds: workforce_desk::phone::HoldsHub = Arc::new(|_: &str| Ok(true));
    workforce_desk::phone::Phone::connect(d.clone(), phone.id, holds)
        .await
        .unwrap()
}

/// The person's phone, which can sign nothing: a card is approved from it
/// only when every ask on it is known to be undoable, a plan or a request to
/// talk never is, and any of them is turned down.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_approves_only_what_is_known_to_be_undoable() {
    use crate::approvals::trust::testing::Books;
    use workforce_agent::tools::view::Undo;
    use workforce_desk::needs_you::approvals::{
        PlanRef, TalkRef, DENY_ALL, KEEP_PLAN, TALK_ON_ITS_CARD,
    };
    use workforce_desk::open_item::{approval_key, NewItem, OpenKind};
    use workforce_desk::phone::PhoneRefused;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let person = uuid::Uuid::new_v4().to_string();
        let (_overseer, crew, d, store) = approvals_hub(&base, pool, &person).await;
        crate::notices::install(&Default::default()).await.unwrap();
        asked(store.as_ref(), &person, "r1");
        let card = carded(store.as_ref(), "books1", "r1", "desk", &person);
        crew.sync_approvals().await;
        let item = item_of(&d, &card).await.expect("the card's item").id;
        let phone = connected(&d, &person).await;
        let says = |id, answer: &str| {
            let (crew, phone) = (Arc::clone(&crew), phone.clone());
            let act = NeedsAct::Answer(answer.into());
            async move { crew.phone_may(&phone, id, &act).await }
        };
        let needs_face_id = Err(PhoneRefused::NeedsFaceId);
        assert_eq!(
            says(item, APPROVE_ALL).await,
            needs_face_id,
            "it can't be told"
        );
        assert_eq!(says(item, DENY_ALL).await, Ok(()));
        crew.state
            .registry
            .get("robin")
            .unwrap()
            .tools
            .register(Arc::new(Books {
                name: "ledger.entry_update",
                undo: Undo::Undoable,
            }));
        assert_eq!(says(item, APPROVE_ALL).await, Ok(()));

        // One that can't be taken back joins the card after it was read:
        // what is decided is what was read, and is checked again.
        let revision = async || {
            let listed = crew.needs_listed().await.unwrap();
            listed.into_iter().find(|n| n.id == item).unwrap().revision
        };
        let read = revision().await;
        asked_for(store.as_ref(), &person, "r2", "ledger.entry_delete");
        carded(store.as_ref(), "books1", "r2", "desk", &person);
        let approves = async |seen: Option<&str>| {
            let approve = NeedsAct::Answer(APPROVE_ALL.into());
            let act = crew.needs_act(item, approve, seen);
            workforce_desk::phone::speaking(Some(phone.id()), act).await
        };
        assert_eq!(approves(None).await, Err(ItemRefused::Reworded));
        assert_eq!(approves(Some(&read)).await, Err(ItemRefused::Reworded));
        let row = d.store().open_item(item).await.unwrap().unwrap();
        let card = Decided::of(&row.dedupe_key).unwrap();
        assert_eq!(
            crew.decide_item(&card, APPROVE_ALL, Some(&read)).await,
            Err(ItemRefused::Reworded),
            "held to the very requests it decides"
        );
        let now = revision().await;
        assert_ne!(now, read);
        let decided = approves(Some(&now)).await;
        assert!(
            matches!(&decided, Err(ItemRefused::Cant(why)) if why == PhoneRefused::NeedsFaceId.said()),
            "{decided:?}"
        );

        let opened = async |key: String, options: &[&str]| {
            let mut new = NewItem::ask("desk", OpenKind::Ask, None, "Shall I go on with it?");
            new.dedupe_key = key;
            new.options = options.iter().map(|o| o.to_string()).collect();
            match d.store().item_open(&new).await.unwrap() {
                Opened::New(i) | Opened::Again(i) => i.id,
            }
        };
        let plan = PlanRef {
            id: uuid::Uuid::new_v4(),
            revision: 1,
        };
        let plan = opened(plan.key(), &[]).await;
        assert_eq!(says(plan, APPROVE_PLAN).await, needs_face_id);
        assert_eq!(says(plan, KEEP_PLAN).await, Ok(()));

        let talk = TalkRef {
            id: uuid::Uuid::new_v4(),
        };
        let talk = opened(talk.key(), &["Allow once", "Allow for this pair", NO]).await;
        for allows in ["Allow once", "Allow for this pair"] {
            // Whatever the phone could sign: only its card allows it.
            let act = NeedsAct::Answer(allows.into());
            let refused = crew.needs_act(talk, act, None).await;
            assert_eq!(
                refused,
                Err(ItemRefused::Cant(TALK_ON_ITS_CARD.into())),
                "{allows}"
            );
        }
        assert_eq!(says(talk, NO).await, Ok(()));

        let question = opened("asked:q1".into(), &["Yes", "No"]).await;
        assert_eq!(says(question, "Yes").await, Ok(()), "a message to its boss");
        for act in [NeedsAct::Delegate, NeedsAct::Dismiss, NeedsAct::Wake] {
            assert_eq!(crew.phone_may(&phone, question, &act).await, Ok(()));
        }
        let settled = approval_key(
            &uuid::Uuid::new_v4().to_string(),
            &uuid::Uuid::new_v4().to_string(),
        );
        let settled = opened(settled, &[]).await;
        assert_eq!(
            says(settled, "Allow it").await,
            Ok(()),
            "nothing waits on it"
        );
    })
    .await;
}
