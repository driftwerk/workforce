use std::sync::Mutex as StdMutex;

use async_trait::async_trait;
use serde_json::json;
use workforce_postgres::test_support::with_test_pool;

use super::rules::Channel;
use super::*;

/// A call's query, as Slack was asked it.
type Asked = Vec<(String, String)>;

/// Slack as a test has it: each method's answer, and every call made.
#[derive(Default)]
struct FakeSlack {
    answers: StdMutex<HashMap<String, Result<Value, Failed>>>,
    calls: StdMutex<Vec<(String, Asked)>>,
    /// Every post: the token it was made with, its method and its body.
    posts: StdMutex<Vec<(String, String, Value)>>,
}

impl FakeSlack {
    fn says(&self, method: &str, answer: Result<Value, Failed>) {
        self.answers
            .lock()
            .unwrap()
            .insert(method.to_string(), answer);
    }

    fn posted(&self, method: &str) -> Vec<(String, Value)> {
        self.posts
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, m, _)| m == method)
            .map(|(token, _, body)| (token.clone(), body.clone()))
            .collect()
    }

    fn called(&self, method: &str) -> Vec<Asked> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, q)| q.clone())
            .collect()
    }
}

#[async_trait]
impl SlackApi for FakeSlack {
    async fn call(
        &self,
        token: &str,
        method: &str,
        query: &[(&str, String)],
    ) -> Result<Value, Failed> {
        assert!(token.starts_with("xoxp-"), "read as the person");
        self.calls.lock().unwrap().push((
            method.to_string(),
            query
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        ));
        self.answers
            .lock()
            .unwrap()
            .get(method)
            .cloned()
            .unwrap_or(Err(Failed::Said("unknown_method".into())))
    }

    async fn post(&self, token: &str, method: &str, body: &Value) -> Result<Value, Failed> {
        self.posts
            .lock()
            .unwrap()
            .push((token.to_string(), method.to_string(), body.clone()));
        self.answers
            .lock()
            .unwrap()
            .get(method)
            .cloned()
            .unwrap_or(Err(Failed::Said("unknown_method".into())))
    }
}

const ME: &str = "U0ME";

fn acme() -> Workspace {
    workspace("T1", "Acme", ME)
}

fn rules(dms: bool, mentions: bool) -> Reading {
    Reading {
        dms,
        mentions,
        channels: vec![Channel {
            id: "C0OPS".into(),
            name: "ops".into(),
        }],
    }
}

fn matched(channel: (&str, &str), user: &str, ts: &str, text: &str) -> Value {
    json!({
        "channel": { "id": channel.0, "name": channel.1, "is_im": channel.0.starts_with('D') },
        "user": user, "username": user.to_lowercase(), "text": text, "ts": ts,
    })
}

async fn with_reader<F, Fut>(test: F)
where
    F: FnOnce(Arc<FakeSlack>, Arc<PgSlackRules>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    with_test_pool(PgSlackRules::build_pool, |pool| async move {
        let store = Arc::new(PgSlackRules::with_pool(pool).await.unwrap());
        test(Arc::new(FakeSlack::default()), store).await;
    })
    .await;
}

fn search(query: &str) -> Search {
    Search {
        query: query.into(),
        count: 20,
        cursor: None,
        newest_first: true,
        cards: true,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_gives_only_what_agents_may_read_fenced_with_cards() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store.clone());
        let ws = acme();
        store.keep_reading("ann", "T1", &rules(true, true)).await.unwrap();
        slack.says(
            "search.messages",
            Ok(json!({ "ok": true, "messages": { "matches": [
                matched(("D0SAM", ""), "U0SAM", "1700000001.000100", "the release is <@U0ME>'s call"),
                matched(("C0OPS", "ops"), "U0SAM", "1700000002.000100", "ship it friday"),
                matched(("C0HR", "hr"), "U0SAM", "1700000003.000100", "<@U0ME> can you look?"),
                matched(("C0HR", "hr"), "U0SAM", "1700000004.000100", "salaries are out"),
                matched(("C0HR", "hr"), ME, "1700000005.000100", "thanks, on it"),
            ]}, "response_metadata": { "next_cursor": "c2" } })),
        );
        slack.says(
            "users.info",
            Ok(json!({ "ok": true, "user": { "id": "U0SAM", "name": "sam", "profile": { "display_name": "Sam R" } } })),
        );
        let page = reader.search("ann", &ws, &search("release")).await.unwrap();
        assert_eq!(page.left_out, 1, "the channel nobody chose, not mentioning them");
        assert_eq!(page.next_cursor.as_deref(), Some("c2"));
        let found: Vec<(&str, bool)> = page
            .messages
            .iter()
            .map(|m| (m.ts.as_str(), m.withheld))
            .collect();
        assert_eq!(
            found,
            [
                ("1700000001.000100", false),
                ("1700000002.000100", false),
                ("1700000003.000100", false),
                ("1700000005.000100", true),
            ]
        );
        let dm = &page.messages[0];
        assert!(dm.dm && dm.channel_name.is_none());
        assert_eq!(dm.user_name, "Sam R");
        assert!(dm.text.contains("the release is @Sam R's call"), "{}", dm.text);
        assert_ne!(dm.text, "the release is @Sam R's call", "fenced as outside content");
        assert_eq!(
            dm.permalink.as_deref(),
            Some("https://acme.slack.com/archives/D0SAM/p1700000001000100")
        );
        let own = &page.messages[3];
        assert!(
            own.text.is_empty() && own.card.is_none() && own.permalink.is_none() && own.channel_name.is_none(),
            "only that they wrote there"
        );

        let card = page.messages[1].card.clone().unwrap();
        assert!(card.starts_with("::slack[Sam R in #ops]{id="), "{card}");
        let id: uuid::Uuid = card
            .trim_end_matches('}')
            .rsplit("id=")
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let quote = store.quote("ann", id).await.unwrap().unwrap();
        assert_eq!(
            (quote.author.as_str(), quote.body.as_str(), quote.channel_name.as_deref()),
            ("Sam R", "ship it friday", Some("ops"))
        );
        assert_eq!(store.quote("bo", id).await.unwrap(), None, "only theirs");

        let query = &slack.called("search.messages")[0];
        assert!(query.contains(&("sort".into(), "timestamp".into())));
        assert!(query.contains(&("cursor".into(), "*".into())));
        reader.search("ann", &ws, &search("release")).await.unwrap();
        assert_eq!(
            slack.called("users.info").len(),
            2,
            "each name, the author's and the one mentioned, is asked once"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_read_before_the_person_chose() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store);
        slack.says(
            "search.messages",
            Ok(json!({ "ok": true, "messages": { "matches": [
                matched(("D0SAM", ""), "U0SAM", "1700000001.000100", "hi"),
                matched(("C0OPS", "ops"), "U0SAM", "1700000002.000100", "<@U0ME> hi"),
            ]}})),
        );
        let page = reader.search("ann", &acme(), &search("hi")).await.unwrap();
        assert!(page.messages.is_empty());
        assert_eq!(page.left_out, 2);
    })
    .await;
}

fn conversation(channel: &str, thread: Option<&str>) -> Conversation {
    Conversation {
        channel: channel.into(),
        thread: thread.map(str::to_string),
        limit: 30,
        oldest: None,
        latest: None,
        cursor: None,
        cards: false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_is_read_only_where_agents_may_read_it() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store.clone());
        let ws = acme();
        store.keep_reading("ann", "T1", &rules(false, true)).await.unwrap();
        slack.says(
            "conversations.history",
            Ok(json!({ "ok": true, "messages": [
                { "user": "U0SAM", "text": "deploy at 5", "ts": "1700000010.000100", "reply_count": 2, "thread_ts": "1700000010.000100" },
            ]})),
        );
        slack.says(
            "conversations.replies",
            Ok(json!({ "ok": true, "messages": [
                { "user": "U0SAM", "text": "deploy at 5", "ts": "1700000010.000100" },
                { "user": ME, "text": "ok", "ts": "1700000011.000100", "thread_ts": "1700000010.000100" },
            ]})),
        );
        slack.says("users.info", Err(Failed::Said("user_not_found".into())));

        let page = reader
            .conversation("ann", &ws, &conversation("#ops", None))
            .await
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].replies, 2);
        assert_eq!(page.messages[0].channel_name.as_deref(), Some("ops"));
        assert!(page.messages[0].card.is_none(), "no card unless asked");
        assert_eq!(slack.called("conversations.history")[0][0], ("channel".into(), "C0OPS".into()));

        let thread = reader
            .conversation("ann", &ws, &conversation("C0OPS", Some("1700000010.000100")))
            .await
            .unwrap();
        assert_eq!(
            thread.messages[1].permalink.as_deref(),
            Some("https://acme.slack.com/archives/C0OPS/p1700000011000100?thread_ts=1700000010.000100&cid=C0OPS")
        );

        let why = reader
            .conversation("ann", &ws, &conversation("C0HR", None))
            .await
            .unwrap_err();
        assert!(why.contains("isn't one of the channels you let agents read in Acme"), "{why}");
        let why = reader
            .conversation("ann", &ws, &conversation("#hr", None))
            .await
            .unwrap_err();
        assert!(why.contains("#hr isn't one of the channels"), "{why}");
        let why = reader
            .conversation("ann", &ws, &conversation("D0SAM", None))
            .await
            .unwrap_err();
        assert!(why.contains("direct messages in Acme"), "{why}");
        assert!(reader
            .conversation("ann", &ws, &conversation("not a channel", None))
            .await
            .is_err());
        assert_eq!(slack.called("conversations.history").len(), 1, "a refused read never calls Slack");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_dm_is_read_as_a_direct_message() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store.clone());
        let ws = acme();
        store
            .keep_reading("ann", "T1", &rules(true, false))
            .await
            .unwrap();
        slack.says(
            "conversations.info",
            Ok(json!({ "ok": true, "channel": { "id": "G0TRIO", "is_mpim": true } })),
        );
        slack.says(
            "conversations.history",
            Ok(json!({ "ok": true, "messages": [] })),
        );
        let page = reader
            .conversation("ann", &ws, &conversation("G0TRIO", None))
            .await
            .unwrap();
        assert!(page.messages.is_empty());
        slack.says(
            "conversations.info",
            Ok(json!({ "ok": true, "channel": { "id": "C0HR", "is_mpim": false } })),
        );
        assert!(reader
            .conversation("ann", &ws, &conversation("C0HR", None))
            .await
            .is_err());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limit_slack_set_holds_on_every_replica_for_that_method() {
    with_reader(|slack, store| async move {
        let one = Reader::new(slack.clone(), store.clone());
        let other = Reader::new(slack.clone(), store.clone());
        let ws = acme();
        store
            .keep_reading("ann", "T1", &rules(true, true))
            .await
            .unwrap();
        slack.says(
            "search.messages",
            Err(Failed::Limited(Duration::from_secs(120))),
        );
        let why = one.search("ann", &ws, &search("x")).await.unwrap_err();
        assert!(why.contains("slow down in Acme"), "{why}");
        slack.says(
            "search.messages",
            Ok(json!({ "ok": true, "messages": { "matches": [] } })),
        );
        let why = other.search("ann", &ws, &search("x")).await.unwrap_err();
        assert!(why.contains("slow down"), "{why}");
        assert_eq!(
            slack.called("search.messages").len(),
            1,
            "nobody calls it while it waits"
        );
        slack.says(
            "conversations.history",
            Ok(json!({ "ok": true, "messages": [] })),
        );
        other
            .conversation("ann", &ws, &conversation("#ops", None))
            .await
            .unwrap();
        let elsewhere = workspace("T2", "Harbor", ME);
        store
            .keep_reading("ann", "T2", &rules(true, true))
            .await
            .unwrap();
        other.search("ann", &elsewhere, &search("x")).await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_channels_offered_are_the_persons_own() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store);
        slack.says(
            "users.conversations",
            Ok(json!({ "ok": true, "channels": [
                { "id": "C0OPS", "name": "ops", "is_private": false },
                { "id": "G0SEC", "name": "secret", "is_private": true },
                { "id": "D0SAM" },
            ], "response_metadata": { "next_cursor": "" } })),
        );
        let (channels, next) = reader.channels(&acme(), None).await.unwrap();
        assert_eq!(
            channels,
            [
                Joined {
                    id: "C0OPS".into(),
                    name: "ops".into(),
                    private: false
                },
                Joined {
                    id: "G0SEC".into(),
                    name: "secret".into(),
                    private: true
                },
            ]
        );
        assert_eq!(next, None);
    })
    .await;
}

#[test]
fn a_card_names_whom_and_where_with_nothing_that_breaks_it() {
    let id = uuid::Uuid::nil();
    assert_eq!(
        card(id, "Sam [ops]", "#ops"),
        format!("::slack[Sam ops in #ops]{{id={id}}}")
    );
    let ws = Workspace {
        url: None,
        ..acme()
    };
    assert_eq!(
        permalink(&ws, "C1", "1.2", None),
        "https://slack.com/app_redirect?team=T1&channel=C1"
    );
    let unsafe_url = Workspace {
        url: Some("javascript:alert(1)".into()),
        ..acme()
    };
    assert!(permalink(&unsafe_url, "C1", "1.2", None).starts_with("https://slack.com/"));
}

use super::bots::{Bot, Bots};
use super::post::Asked as Ask;
use super::sending::{Draft, DraftState, Rule, SendRule, Voice, HELD_MAX};
use workforce_common::channels::OutboundMessage;

/// The agents' bots as a test has them: each agent's, and every post.
#[derive(Default)]
struct FakeBots {
    bots: HashMap<String, Vec<Bot>>,
    posts: StdMutex<Vec<(String, String, OutboundMessage)>>,
}

impl FakeBots {
    fn with(agent: &str, workspace: &str, team: &str) -> Self {
        Self {
            bots: HashMap::from([(
                agent.to_string(),
                vec![Bot {
                    workspace: workspace.into(),
                    team: Some(team.into()),
                    name: "Lattice".into(),
                }],
            )]),
            posts: StdMutex::default(),
        }
    }
}

#[async_trait]
impl Bots for FakeBots {
    async fn of(&self, agent: &str) -> Vec<Bot> {
        self.bots.get(agent).cloned().unwrap_or_default()
    }

    async fn post(
        &self,
        agent: &str,
        workspace: &str,
        message: &OutboundMessage,
    ) -> Result<String, Failed> {
        self.posts
            .lock()
            .unwrap()
            .push((agent.into(), workspace.into(), message.clone()));
        Ok("1700000009.000100".into())
    }
}

fn asked(voice: Voice, channel: Option<&str>, to: Option<&str>, text: &str) -> Ask {
    Ask {
        voice,
        workspace: None,
        channel: channel.map(str::to_string),
        to: to.map(str::to_string),
        thread_ts: None,
        text: text.into(),
        boss: None,
    }
}

fn posted_ok(slack: &FakeSlack) {
    slack.says(
        "chat.postMessage",
        Ok(json!({ "ok": true, "ts": "1700000010.000100" })),
    );
    slack.says(
        "chat.getPermalink",
        Ok(json!({ "ok": true, "permalink": "https://acme.slack.com/archives/C0OPS/p1700000010000100" })),
    );
}

async fn held(reader: &Reader, bots: &dyn Bots, asked: Ask) -> Draft {
    reader
        .drafted(
            bots,
            "ann",
            "lattice",
            vec![acme()],
            asked,
            true,
            Some("Ann"),
        )
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_waits_for_the_person_and_is_sent_once_with_their_token_marked_as_from_desk() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store.clone());
        store
            .keep_reading("ann", "T1", &rules(false, false))
            .await
            .unwrap();
        let bots = FakeBots::default();
        let boss = uuid::Uuid::new_v4();
        let draft = held(
            &reader,
            &bots,
            Ask {
                thread_ts: Some("1700000001.000100".into()),
                boss: Some(boss),
                ..asked(
                    Voice::Person,
                    Some("#OPS"),
                    None,
                    " Notes are ready <!here> ",
                )
            },
        )
        .await;
        assert_eq!(draft.state, DraftState::Held);
        assert_eq!(
            (
                draft.target.as_str(),
                draft.target_name.as_str(),
                draft.channel.as_deref()
            ),
            ("C0OPS", "#ops", Some("C0OPS"))
        );
        assert_eq!(draft.text, "Notes are ready @here");
        assert!(
            slack.posted("chat.postMessage").is_empty(),
            "nothing posts unasked"
        );
        let kept = store.draft("ann", draft.id).await.unwrap().unwrap();
        assert_eq!(
            (kept.text, kept.state, kept.quote, kept.boss),
            (draft.text.clone(), DraftState::Held, None, Some(boss))
        );

        let first = store.claim("ann", draft.id, None).await.unwrap().unwrap();
        assert_eq!(
            store.claim("ann", draft.id, None).await.unwrap(),
            None,
            "claimed once"
        );
        posted_ok(&slack);
        let sent = reader.send(&bots, &[acme()], first, Some("Ann")).await;
        assert_eq!(sent.state, DraftState::Sent);
        assert_eq!(sent.sent_ts.as_deref(), Some("1700000010.000100"));
        assert!(sent
            .permalink
            .unwrap()
            .starts_with("https://acme.slack.com/"));
        let posts = slack.posted("chat.postMessage");
        assert_eq!(posts.len(), 1);
        let (token, body) = &posts[0];
        assert_eq!(token, "xoxp-T1", "the person's own token");
        assert_eq!(body["channel"], "C0OPS");
        assert_eq!(body["thread_ts"], "1700000001.000100");
        assert_eq!(body["unfurl_links"], false);
        assert!(body["text"]
            .as_str()
            .unwrap()
            .ends_with("_Desk, on Ann's behalf_"));
        let blocks = body["blocks"].as_array().unwrap();
        assert_eq!(
            blocks.last().unwrap()["elements"][0]["text"],
            "Desk, on Ann's behalf"
        );
        assert_eq!(
            store.claim("ann", draft.id, None).await.unwrap(),
            None,
            "sent once"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_send_rule_posts_at_once_only_in_a_clean_turn_and_never_refuses() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store.clone());
        store
            .keep_reading("ann", "T1", &rules(false, false))
            .await
            .unwrap();
        posted_ok(&slack);
        let bots = FakeBots::with("lattice", "acme-bot", "T1");
        let rule = |voice, rule| SendRule {
            team: "T1".into(),
            target: "C0OPS".into(),
            target_name: "#ops".into(),
            voice,
            rule,
        };
        store
            .keep_rule("ann", &rule(Voice::Person, Rule::Send))
            .await
            .unwrap();
        let ask = || asked(Voice::Person, Some("C0OPS"), None, "shipped");
        let steered = reader
            .drafted(
                &bots,
                "ann",
                "lattice",
                vec![acme()],
                ask(),
                false,
                Some("Ann"),
            )
            .await
            .unwrap();
        assert_eq!(
            steered.state,
            DraftState::Held,
            "outside content steered the turn"
        );
        assert!(slack.posted("chat.postMessage").is_empty());
        let clean = held(&reader, &bots, ask()).await;
        assert_eq!(clean.state, DraftState::Sent);
        assert_eq!(slack.posted("chat.postMessage").len(), 1);
        let as_agent = held(
            &reader,
            &bots,
            asked(Voice::Agent, Some("C0OPS"), None, "shipped"),
        )
        .await;
        assert_eq!(
            as_agent.state,
            DraftState::Held,
            "the person's rule is for their own voice"
        );
        assert!(bots.posts.lock().unwrap().is_empty());

        store
            .keep_rule("ann", &rule(Voice::Person, Rule::Never))
            .await
            .unwrap();
        let why = reader
            .drafted(&bots, "ann", "lattice", vec![acme()], ask(), true, None)
            .await
            .unwrap_err();
        assert!(
            why.contains("doesn't let agents post to #ops in Acme"),
            "{why}"
        );
        store
            .keep_rule("ann", &rule(Voice::Person, Rule::Ask))
            .await
            .unwrap();
        assert_eq!(
            store
                .rule("ann", "T1", "C0OPS", Voice::Person)
                .await
                .unwrap(),
            Rule::Ask
        );
        assert_eq!(store.rules("ann").await.unwrap(), Vec::<SendRule>::new());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edited_draft_goes_as_written_a_refusal_holds_it_and_an_unsure_send_never_goes_again() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store.clone());
        let bots = FakeBots::default();
        let draft = held(
            &reader,
            &bots,
            asked(Voice::Person, Some("C0OPS"), None, "draft"),
        )
        .await;
        slack.says(
            "chat.postMessage",
            Err(Failed::Said("not_in_channel".into())),
        );
        let claimed = store
            .claim("ann", draft.id, Some("My own words <!here>"))
            .await
            .unwrap()
            .unwrap();
        let refused = reader.send(&bots, &[acme()], claimed, None).await;
        assert_eq!(refused.state, DraftState::Held);
        assert!(refused.why.as_deref().unwrap().contains("You aren't in"));
        assert_eq!(
            refused.text, "My own words <!here>",
            "the person's edit stands"
        );
        let (_, body) = &slack.posted("chat.postMessage")[0];
        assert!(body["text"]
            .as_str()
            .unwrap()
            .starts_with("My own words <!here>"));
        assert!(body["text"]
            .as_str()
            .unwrap()
            .ends_with("_Desk, on behalf of the person it works for_"));

        slack.says("chat.postMessage", Err(Failed::Unreachable));
        let again = store.claim("ann", draft.id, None).await.unwrap().unwrap();
        assert_eq!(again.why, None, "a new try clears the last why");
        let unsure = reader.send(&bots, &[acme()], again, None).await;
        assert_eq!(unsure.state, DraftState::Unsure);
        assert!(unsure.why.as_deref().unwrap().contains("Check Slack"));
        assert_eq!(store.claim("ann", draft.id, None).await.unwrap(), None);

        let stalled = held(
            &reader,
            &bots,
            asked(Voice::Person, Some("C0OPS"), None, "slow"),
        )
        .await;
        store.claim("ann", stalled.id, None).await.unwrap().unwrap();
        store
            .pool
            .get()
            .await
            .unwrap()
            .execute(
                "UPDATE drafts SET updated_at = now() - interval '5 minutes' WHERE id = $1",
                &[&stalled.id],
            )
            .await
            .unwrap();
        assert_eq!(
            store.draft("ann", stalled.id).await.unwrap().unwrap().state,
            DraftState::Unsure,
            "a send that outlived its time can't be told"
        );
        assert_eq!(
            store
                .settle(
                    stalled.id,
                    DraftState::Sent,
                    None,
                    Some(("1.2", "https://x"))
                )
                .await
                .unwrap(),
            None,
            "nor does it write late"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_message_opens_for_a_person_and_an_agent_posts_as_itself_with_its_own_bot() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store.clone());
        slack.says(
            "users.info",
            Ok(json!({ "ok": true, "user": { "id": "U0SAM", "name": "sam", "profile": { "display_name": "Sam" } } })),
        );
        slack.says("conversations.open", Ok(json!({ "ok": true, "channel": { "id": "D0SAM" } })));
        posted_ok(&slack);
        let bots = FakeBots::with("lattice", "acme-bot", "T1");
        let dm = held(&reader, &bots, asked(Voice::Person, None, Some("U0SAM"), "hello")).await;
        assert_eq!((dm.target_name.as_str(), dm.channel.as_deref(), dm.direct), ("Sam", None, true));
        let claimed = store.claim("ann", dm.id, None).await.unwrap().unwrap();
        let sent = reader.send(&bots, &[acme()], claimed, Some("Ann")).await;
        assert_eq!(sent.state, DraftState::Sent);
        assert_eq!(sent.channel.as_deref(), Some("D0SAM"));
        assert_eq!(slack.posted("conversations.open")[0].1["users"], "U0SAM");
        assert_eq!(slack.posted("chat.postMessage")[0].1["channel"], "D0SAM");

        let mine = held(&reader, &bots, asked(Voice::Agent, Some("C0OPS"), None, "deployed")).await;
        assert_eq!(mine.bot.as_deref(), Some("acme-bot"));
        let claimed = store.claim("ann", mine.id, None).await.unwrap().unwrap();
        let posted = reader.send(&bots, &[acme()], claimed, Some("Ann")).await;
        assert_eq!(posted.state, DraftState::Sent);
        let posts = bots.posts.lock().unwrap().clone();
        let (agent, workspace, message) = &posts[0];
        assert_eq!((agent.as_str(), workspace.as_str(), message.channel.as_str()), ("lattice", "acme-bot", "C0OPS"));
        let blocks = message.blocks.as_ref().unwrap();
        assert_eq!(blocks.last().unwrap()["elements"][0]["text"], "For Ann, from Desk");
        assert_eq!(slack.posted("chat.postMessage").len(), 1, "never with the person's token");

        let why = reader
            .drafted(&bots, "ann", "lattice", vec![acme()], asked(Voice::Agent, Some("D0SAM"), None, "x"), true, None)
            .await
            .unwrap_err();
        assert!(why.contains("give `to`"), "{why}");
        let why = reader
            .drafted(&bots, "ann", "allan", vec![acme()], asked(Voice::Agent, Some("C0OPS"), None, "x"), true, None)
            .await
            .unwrap_err();
        assert!(why.contains("no Slack bot of your own"), "{why}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_is_its_persons_alone_bounded_and_forgotten_with_them() {
    with_reader(|slack, store| async move {
        let reader = Reader::new(slack.clone(), store.clone());
        let bots = FakeBots::default();
        let draft = held(
            &reader,
            &bots,
            asked(Voice::Person, Some("C0OPS"), None, "x"),
        )
        .await;
        assert_eq!(store.draft("bo", draft.id).await.unwrap(), None);
        assert_eq!(
            store
                .waiting_drafts("ann")
                .await
                .unwrap()
                .iter()
                .map(|d| d.id)
                .collect::<Vec<_>>(),
            vec![draft.id]
        );
        assert!(store.waiting_drafts("bo").await.unwrap().is_empty());
        assert_eq!(store.claim("bo", draft.id, None).await.unwrap(), None);
        assert_eq!(store.discard("bo", draft.id).await.unwrap(), None);
        let gone = store.discard("ann", draft.id).await.unwrap().unwrap();
        assert_eq!(gone.state, DraftState::Discarded);
        assert_eq!(store.claim("ann", draft.id, None).await.unwrap(), None);
        let back = store.restore("ann", draft.id).await.unwrap().unwrap();
        assert_eq!(back.state, DraftState::Held);

        let cannot = Workspace {
            sends: false,
            ..acme()
        };
        let why = reader
            .drafted(
                &bots,
                "ann",
                "lattice",
                vec![cannot],
                asked(Voice::Person, Some("C0OPS"), None, "x"),
                true,
                None,
            )
            .await
            .unwrap_err();
        assert!(why.contains("Let Desk send"), "{why}");
        let why = reader
            .drafted(
                &bots,
                "ann",
                "lattice",
                vec![acme()],
                asked(Voice::Person, None, None, "x"),
                true,
                None,
            )
            .await
            .unwrap_err();
        assert!(why.contains("Say where"), "{why}");

        for _ in 1..HELD_MAX {
            held(
                &reader,
                &bots,
                asked(Voice::Person, Some("C0OPS"), None, "x"),
            )
            .await;
        }
        let why = reader
            .drafted(
                &bots,
                "ann",
                "lattice",
                vec![acme()],
                asked(Voice::Person, Some("C0OPS"), None, "x"),
                true,
                None,
            )
            .await
            .unwrap_err();
        assert!(why.contains("waiting on the person already"), "{why}");

        store
            .keep_rule(
                "ann",
                &SendRule {
                    team: "T1".into(),
                    target: "C0OPS".into(),
                    target_name: "#ops".into(),
                    voice: Voice::Person,
                    rule: Rule::Send,
                },
            )
            .await
            .unwrap();
        assert_eq!(store.holders().await.unwrap()["ann"], HELD_MAX as usize + 1);
        assert_eq!(
            store.forget_team("ann", "T1").await.unwrap(),
            HELD_MAX as u64 + 1
        );
        assert_eq!(store.draft("ann", draft.id).await.unwrap(), None);
        assert!(store.rules("ann").await.unwrap().is_empty());
    })
    .await;
}
