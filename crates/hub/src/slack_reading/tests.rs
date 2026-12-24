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
}

impl FakeSlack {
    fn says(&self, method: &str, answer: Result<Value, Failed>) {
        self.answers
            .lock()
            .unwrap()
            .insert(method.to_string(), answer);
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
