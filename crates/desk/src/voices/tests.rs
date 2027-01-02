use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::{to_bytes, Body as Sent};
use axum::http::Request;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tower::ServiceExt;
use workforce_postgres::test_support::with_test_pool;

use super::*;
use crate::phone_store::testing::paired;
use crate::speech::Hear;
use crate::store::build_pool;
use crate::testing::{allow_all, desk_on, Bearer, Captured};

mod learners;

const PERSON: &str = "person-1";
const HUB: &str = "https://hub.example.com";
const FISH: &str = "802e3bc2b27e49c2995d23ef70e6ac89";
const MINE: &str = "0123456789abcdef0123456789abcdef";

/// Speaks each text as its bytes and hears [`learners::WORDS`] in any sound,
/// unless it fails; with `holds`, only once let go on.
#[derive(Default)]
struct Provider {
    heard: Mutex<Vec<Speak>>,
    looked: Mutex<Vec<String>>,
    listened: Mutex<Vec<Hear>>,
    /// Whether there is an OpenAI key for voices beside Fish Audio's, and
    /// whether there is one agents think with.
    openai: bool,
    thinks: bool,
    fails: Mutex<Option<SpeakError>>,
    holds: Option<Notify>,
    /// How many are being spoken or heard now.
    speaking: Arc<AtomicUsize>,
}

/// One being spoken, until it is or is given up.
struct Speaking(Arc<AtomicUsize>);

impl Speaking {
    fn one_of(all: &Arc<AtomicUsize>) -> Self {
        all.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(all))
    }
}

impl Drop for Speaking {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl Speech for Provider {
    async fn speak(&self, request: &Speak) -> Result<Audio, SpeakError> {
        let _speaking = Speaking::one_of(&self.speaking);
        self.heard.lock().push(request.clone());
        if let Some(holds) = &self.holds {
            holds.notified().await;
        }
        match self.fails.lock().clone() {
            Some(why) => Err(why),
            None => Ok(Audio {
                bytes: request.text.clone().into_bytes(),
                media_type: "audio/mpeg".into(),
            }),
        }
    }

    fn has_key(&self, provider: SpeechProvider) -> bool {
        provider == SpeechProvider::FishAudio
            || ((self.openai || self.thinks) && provider == SpeechProvider::OpenAi)
    }

    fn hears(&self) -> bool {
        self.openai
    }

    async fn hear(&self, sound: Hear) -> Result<String, SpeakError> {
        let _speaking = Speaking::one_of(&self.speaking);
        self.listened.lock().push(sound);
        if let Some(holds) = &self.holds {
            holds.notified().await;
        }
        match self.fails.lock().clone() {
            Some(why) => Err(why),
            None => Ok(learners::WORDS.into()),
        }
    }

    async fn look_up(&self, _: SpeechProvider, id: &str) -> Lookup {
        self.looked.lock().push(id.into());
        match id {
            MINE => Lookup::Found {
                name: "Narrator".into(),
                description: Some("Deep and slow".into()),
            },
            _ => Lookup::NotFound,
        }
    }
}

struct Home {
    desk: Desk,
    phone: Phone,
    provider: Arc<Provider>,
    app: Router,
    _dir: tempfile::TempDir,
}

fn served(desk: &Desk, phone: &Phone, provider: &Arc<Provider>) -> Router {
    let speech = Arc::clone(provider) as Arc<dyn Speech>;
    router(desk.clone(), Arc::new(phone.clone()), speech)
}

async fn home(pool: workforce_postgres::PostgresPool, provider: Provider) -> Home {
    let dir = tempfile::tempdir().unwrap();
    let desk = desk_on(pool, dir.path()).await;
    let id = paired(desk.store(), PERSON, false).await.id;
    let phone = Phone::connect(desk.clone(), id, Arc::new(|_| Ok(true)))
        .await
        .unwrap();
    let provider = Arc::new(provider);
    let app = served(&desk, &phone, &provider);
    Home {
        desk,
        phone,
        provider,
        app,
        _dir: dir,
    }
}

impl Home {
    async fn sets(&self, key: &str, value: Value) {
        self.desk.put_state(key, value).await.unwrap();
    }

    /// Desk handed over a default voice and nothing else.
    async fn moved(&self) {
        self.sets(
            DEFAULT,
            json!({ "provider": "fish_audio", "model": "s2.1-pro", "voice": FISH }),
        )
        .await;
        self.sets(MOVED, json!(true)).await;
    }

    async fn sql(&self, change: &str) {
        let client = self.desk.store().pool().get().await.unwrap();
        client.batch_execute(change).await.unwrap();
    }

    async fn ask(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        ask(&self.app, method, path, body).await
    }

    async fn says(&self, agent: &str, text: &str) -> (StatusCode, Value) {
        let said = json!({ "place": HUB, "agent": agent, "text": text });
        self.ask("POST", "/api/desk/voices/say", said).await
    }
}

/// The answer's JSON, or its bytes as a string where it is sound.
async fn ask(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Sent::from(body.to_string()))
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    let is_sound = answer
        .headers()
        .get("content-type")
        .is_some_and(|of| of == "audio/mpeg");
    let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    let said = match is_sound {
        true => json!(String::from_utf8(bytes.to_vec()).unwrap()),
        false => serde_json::from_slice(&bytes).unwrap_or_default(),
    };
    (status, said)
}

fn code(answer: &(StatusCode, Value)) -> (u16, &str) {
    (answer.0.as_u16(), answer.1["code"].as_str().unwrap_or(""))
}

fn cases<T: serde::de::DeserializeOwned>(file: &str) -> Vec<T> {
    serde_json::from_str(file).unwrap()
}

#[test]
fn an_address_is_kept_under_the_place_the_shared_cases_say() {
    #[derive(Deserialize)]
    struct Case {
        address: String,
        place: Option<String>,
    }
    for Case { address, place } in cases(include_str!("place_cases.json")) {
        assert_eq!(place_of(&address), place, "{address:?}");
        if let Some(place) = place {
            let at = AgentAt {
                place,
                agent: "nova/2".into(),
            };
            assert_eq!(AgentAt::of_key(AGENTS, &at.key()), Some(at));
        }
    }
}

#[test]
fn the_voice_that_speaks_is_the_one_the_shared_cases_say() {
    #[derive(Deserialize)]
    struct Case {
        name: String,
        own: Option<Choice>,
        default: Voice,
        speaks: Speaks,
    }
    #[derive(Deserialize)]
    struct Speaks {
        #[serde(flatten)]
        voice: Voice,
        #[serde(default = "own_pace")]
        speed: f64,
    }
    for case in cases::<Case>(include_str!("voice_for_cases.json")) {
        assert_eq!(
            voice_for(case.own.as_ref(), &case.default),
            (&case.speaks.voice, case.speaks.speed),
            "{}",
            case.name
        );
    }
}

#[test]
fn an_agents_key_says_where_it_is() {
    let of = |key: &str| AgentAt::of_key(AGENTS, key).map(|at| (at.place, at.agent));
    assert_eq!(
        of("voice.agent.computer/nova"),
        Some(("computer".into(), "nova".into()))
    );
    assert_eq!(
        of("voice.agent.https://hub.example.com:8443/nova"),
        Some(("https://hub.example.com:8443".into(), "nova".into()))
    );
    for not_one in [
        "voice.agent.nova",
        "voice.agent.computer/",
        "voice.agent.laptop/nova",
        "voice.agent.https://hub.example.com",
        "voice.agent.https://Hub.Example.com/nova",
        "voice.agent.ftp://hub.example.com/nova",
        "voice.agent.computer/https://hub.example.com/nova",
        "voice.default",
    ] {
        assert_eq!(of(not_one), None, "{not_one}");
    }
}

#[test]
fn an_agent_is_one_only_if_its_key_reads_back_as_it() {
    let is_one = |place: &str, agent: &str| {
        let at = AgentAt {
            place: place.into(),
            agent: agent.into(),
        };
        at.is_one()
    };
    assert!(is_one("computer", "nova"));
    assert!(is_one("computer", "team/nova"));
    assert!(is_one(HUB, "https://hub.example.com/nova"));
    assert!(is_one(HUB, &"é".repeat(AGENT_CHARS)));
    assert!(!is_one(HUB, &"é".repeat(AGENT_CHARS + 1)));
    assert!(!is_one("computer", "https://hub.example.com/nova"));
    assert!(!is_one("computer", "a://b"));
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_never_answers_is_given_up_after_20_seconds() {
    let asked = tokio::time::Instant::now();
    let answered = in_time(PROVIDER_WITHIN, std::future::pending::<()>()).await;
    assert_eq!(answered.unwrap_err().told().1, "unavailable");
    assert_eq!(asked.elapsed().as_secs(), 20);
}

#[test]
fn every_provider_offered_can_be_asked_to_speak() {
    for offered in CATALOGUE.iter() {
        let provider = SpeechProvider::parse(&offered.id).unwrap();
        assert_eq!(provider.label(), offered.name);
        assert!(offered.voices.iter().all(|v| plausible_id(&v.id)));
        assert!(!offered.models.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_desk_keeps_is_shown_and_what_cant_be_read_is_unset() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        let (status, shown) = home.ask("GET", "/api/desk/voices", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(shown["movedOver"], false);
        assert_eq!(
            (&shown["default"], &shown["agents"], &shown["custom"]),
            (&Value::Null, &json!([]), &json!([]))
        );

        home.moved().await;
        let mine = json!({ "provider": "fish_audio", "voice": MINE });
        for (key, value) in [
            (
                "voice.agent.computer/nova",
                json!({ "voice": mine, "speed": 1.24 }),
            ),
            (
                "voice.agent.https://hub.example.com/nova",
                json!({ "voice": null }),
            ),
            ("voice.agent.computer/odd", json!({ "voice": 7 })),
            ("voice.agent.computer/bare", json!(null)),
            ("voice.custom.fish_audio.aa", json!({ "name": "Narrator" })),
            ("voice.custom.fish_audio.bb", json!({ "removed": true })),
            ("voice.custom.fish_audio.cc", json!("x")),
        ] {
            home.sets(key, value).await;
        }
        let (_, shown) = home.ask("GET", "/api/desk/voices", Value::Null).await;
        assert_eq!(shown["movedOver"], true);
        assert_eq!(shown["default"]["voice"], FISH);
        assert_eq!(
            shown["agents"],
            json!([
                { "place": "computer", "agent": "nova", "voice": mine, "speed": 1.25 },
                { "place": HUB, "agent": "nova", "voice": null, "speed": 1.0 },
            ])
        );
        assert_eq!(
            shown["custom"],
            json!([{ "provider": "fish_audio", "id": "aa", "name": "Narrator" }])
        );
        let keys: Vec<_> = shown["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["id"].as_str().unwrap(), p["hasKey"] == true))
            .collect();
        assert_eq!(
            keys,
            [
                ("fish_audio", true),
                ("elevenlabs", false),
                ("openai", false)
            ]
        );
        let free = &shown["providers"][0]["models"][0];
        assert_eq!(
            (&free["id"], &free["ownSpeedOnly"]),
            (&json!("s2.1-pro-free"), &json!(true))
        );
        assert_eq!(shown["providers"][0]["takesIds"], true);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_chooses_for_one_agent_among_what_is_there_to_choose() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        let agent = "/api/desk/voices/agent";
        let sets = |voice: Value| json!({ "place": HUB, "agent": "nova", "voice": voice, "speed": 1.22 });
        assert_eq!(
            code(&home.ask("PUT", agent, sets(Value::Null)).await),
            (409, "not_moved")
        );
        home.moved().await;

        let sarah = json!({ "provider": "elevenlabs", "model": "eleven_flash_v2_5", "voice": "EXAVITQu4vr4xnSDxMaL" });
        let (status, kept) = home.ask("PUT", agent, sets(sarah.clone())).await;
        assert_eq!(status, StatusCode::OK, "{kept}");
        assert_eq!(
            kept,
            json!({ "place": HUB, "agent": "nova", "voice": sarah, "speed": 1.2 })
        );
        let row = home
            .desk
            .state("voice.agent.https://hub.example.com/nova")
            .await
            .unwrap();
        assert_eq!(row.value, json!({ "voice": sarah, "speed": 1.2 }));

        for voice in [
            json!({ "provider": "fish_audio", "model": "s3-prO", "voice": FISH }),
            json!({ "provider": "fish_audio", "model": "s2.1-pro", "voice": MINE }),
            json!({ "provider": "fish_audio", "model": "s2.1-pro" }),
            json!({ "provider": "soniox", "voice": "Maya" }),
            json!({ "provider": "gpt-live", "voice": "marin" }),
            json!({ "provider": "kokoro", "voice": "../x" }),
        ] {
            let refused = home.ask("PUT", agent, sets(voice.clone())).await;
            assert_eq!(code(&refused), (400, "voice_unknown"), "{voice}");
        }
        for body in [
            json!({ "place": HUB, "agent": "nova" }),
            json!({ "place": "https://Hub.example.com/", "agent": "nova", "voice": null }),
            json!({ "place": HUB, "agent": "", "voice": null }),
        ] {
            let refused = home.ask("PUT", agent, body.clone()).await;
            assert_eq!(code(&refused), (400, "invalid"), "{body}");
        }
        for voice in [
            json!({ "provider": "kokoro", "voice": "af_heart" }),
            Value::Null,
        ] {
            let (status, kept) = home.ask("PUT", agent, sets(voice.clone())).await;
            assert_eq!((status, &kept["voice"]), (StatusCode::OK, &voice));
        }

        let fallback = "/api/desk/voices/default";
        let nova = json!({ "provider": "openai", "voice": "nova" });
        assert_eq!(
            home.ask("PUT", fallback, nova.clone()).await,
            (StatusCode::OK, nova)
        );
        let odd = json!({ "provider": "openai", "voice": "hal" });
        assert_eq!(
            code(&home.ask("PUT", fallback, odd).await),
            (400, "voice_unknown")
        );
    })
    .await;
}

/// An agent of another workspace isn't known here, so any may be named: only
/// so many.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_brings_what_is_kept_to_so_many_agents_and_no_more() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        home.moved().await;
        let slower = async |agent: &str| {
            let body = json!({ "place": HUB, "agent": agent, "voice": null, "speed": 0.8 });
            home.ask("PUT", "/api/desk/voices/agent", body).await
        };
        home.sql(&format!(
            "INSERT INTO state (key, value, updated_at) \
             SELECT 'voice.agent.{HUB}/a' || n, '{{\"voice\": null}}'::jsonb, now() \
             FROM generate_series(1, {}) AS n",
            AGENTS_MAX - 1
        ))
        .await;
        assert_eq!(slower("nova").await.0, StatusCode::OK);
        assert_eq!(code(&slower("one-more").await), (409, "too_many"));
        for kept in ["nova", "a1"] {
            assert_eq!(slower(kept).await.0, StatusCode::OK, "{kept}");
        }
    })
    .await;
}

/// An id picked before Desk kept custom voices: only what is set may go on
/// with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_voice_that_is_set_goes_on_though_nobody_added_it() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        home.moved().await;
        let old = json!({ "provider": "fish_audio", "model": "s2-pro", "voice": MINE });
        home.sets(
            "voice.agent.https://hub.example.com/nova",
            json!({ "voice": old, "speed": 1 }),
        )
        .await;
        assert_eq!(
            home.says("nova", "Hello.").await,
            (StatusCode::OK, json!("Hello."))
        );
        assert_eq!(
            home.provider.heard.lock()[0],
            Speak {
                provider: SpeechProvider::FishAudio,
                model: Some("s2-pro".into()),
                voice: Some(MINE.into()),
                text: "Hello.".into(),
                speed: None,
                live: true,
            }
        );
        let slower = |agent: &str, model: &str| {
            json!({ "place": HUB, "agent": agent, "speed": 0.8,
                "voice": { "provider": "fish_audio", "model": model, "voice": MINE } })
        };
        for (agent, model, status) in [
            ("nova", "s2-pro", 200),
            ("nova", "s2.1-pro", 200),
            ("nova", "s9", 400),
            ("other", "s2.1-pro", 400),
        ] {
            let body = slower(agent, model);
            let (said, why) = home.ask("PUT", "/api/desk/voices/agent", body).await;
            assert_eq!(said.as_u16(), status, "{agent} {model}: {why}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_id_is_added_once_its_provider_knows_it_and_removed_for_good() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        let custom = "/api/desk/voices/custom";
        let by_id =
            |id: &str, name: &str| json!({ "provider": "fish_audio", "id": id, "name": name });
        assert_eq!(
            code(&home.ask("POST", custom, by_id(MINE, "")).await),
            (409, "not_moved")
        );
        home.moved().await;

        let gone = json!({ "state": "not-found" });
        for id in ["unknown", "../model", ""] {
            assert_eq!(
                home.ask("POST", custom, by_id(id, "Mine")).await,
                (StatusCode::OK, gone.clone()),
                "{id}"
            );
        }
        assert_eq!(
            *home.provider.looked.lock(),
            ["unknown"],
            "what isn't an id is never sent"
        );
        let openai = json!({ "provider": "openai", "id": "nova" });
        assert_eq!(
            code(&home.ask("POST", "/api/desk/voices/lookup", openai).await),
            (400, "invalid")
        );
        let found =
            |name: &str| json!({ "state": "found", "name": name, "description": "Deep and slow" });
        assert_eq!(
            home.ask("POST", "/api/desk/voices/lookup", by_id(MINE, ""))
                .await,
            (StatusCode::OK, found("Narrator"))
        );
        let listed =
            async || home.ask("GET", "/api/desk/voices", Value::Null).await.1["custom"].clone();
        assert_eq!(listed().await, json!([]), "a look-up keeps nothing");
        for (name, kept) in [(" ", "Narrator"), ("My voice", "My voice")] {
            assert_eq!(
                home.ask("POST", custom, by_id(MINE, name)).await,
                (StatusCode::OK, found(kept))
            );
            assert_eq!(listed().await[0]["name"], kept);
        }

        let uses = json!({ "place": HUB, "agent": "nova",
            "voice": { "provider": "fish_audio", "voice": MINE } });
        let (status, _) = home.ask("PUT", "/api/desk/voices/agent", uses).await;
        assert_eq!(status, StatusCode::OK);
        for _ in 0..2 {
            let (status, _) = home
                .ask("POST", "/api/desk/voices/custom/remove", by_id(MINE, ""))
                .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        assert_eq!(listed().await, json!([]));
        let key = custom_key(SpeechProvider::FishAudio, MINE);
        let row = home.desk.state(&key).await.unwrap();
        assert_eq!(row.value, json!({ "removed": true }));
        assert_eq!(home.says("nova", "Still me.").await.0, StatusCode::OK);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sentence_is_spoken_in_the_agents_voice_or_refused_with_why() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        assert_eq!(code(&home.says("nova", "Hi.").await), (409, "not_moved"));
        home.sets(MOVED, json!(true)).await;
        assert_eq!(
            code(&home.says("nova", "Hi.").await),
            (409, "not_moved"),
            "no default"
        );
        home.moved().await;
        home.sets(
            "voice.agent.https://hub.example.com/slow",
            json!({ "voice": null, "speed": 0.75 }),
        )
        .await;
        home.sets(
            "voice.agent.https://hub.example.com/here",
            json!({ "voice": { "provider": "kokoro" } }),
        )
        .await;
        home.sets(
            "voice.agent.https://hub.example.com/none",
            json!({ "voice": { "provider": "elevenlabs" } }),
        )
        .await;

        assert_eq!(
            home.says("slow", " Hi. ").await,
            (StatusCode::OK, json!("Hi."))
        );
        assert_eq!(home.provider.heard.lock()[0].speed, Some(0.75));
        assert_eq!(code(&home.says("here", "Hi.").await), (409, "on_phone"));
        assert_eq!(code(&home.says("none", "Hi.").await), (409, "voice_gone"));
        for text in [String::new(), " \n".into(), "é".repeat(SAY_CHARS + 1)] {
            assert_eq!(code(&home.says("slow", &text).await), (400, "invalid"));
        }
        for (default, why) in [
            (json!({ "provider": "soniox", "voice": "Maya" }), "on_phone"),
            (
                json!({ "provider": "gpt-live", "voice": "marin" }),
                "on_phone",
            ),
            (json!({ "provider": "openai", "voice": "nova" }), "no_key"),
        ] {
            home.sets(DEFAULT, default).await;
            assert_eq!(code(&home.says("slow", "Hi.").await), (409, why));
        }
        home.moved().await;
        assert_eq!(home.provider.heard.lock().len(), 1);

        let upstream = |why| SpeakError::Upstream {
            why,
            said: "the provider's words".into(),
        };
        for (fails, told) in [
            (
                SpeakError::NoKey(SpeechProvider::FishAudio),
                (409, "no_key"),
            ),
            (SpeakError::NothingToSay, (400, "nothing_to_say")),
            (upstream(Unspoken::VoiceGone), (409, "voice_gone")),
            (upstream(Unspoken::NoAccess), (409, "no_access")),
            (upstream(Unspoken::NoCredit), (409, "no_credit")),
            (upstream(Unspoken::Busy), (429, "busy")),
            (upstream(Unspoken::Unavailable), (502, "unavailable")),
        ] {
            *home.provider.fails.lock() = Some(fails);
            let refused = home.says("slow", "Hi.").await;
            assert_eq!(code(&refused), told);
            assert!(!refused.1.to_string().contains("the provider's words"));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sample_is_the_hubs_own_sentence_in_a_voice_not_added_yet() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        let path = "/api/desk/voices/sample";
        let sampled = json!({ "provider": "fish_audio", "voice": MINE, "speed": 1.5,
            "text": "Send the money." });
        assert_eq!(
            home.ask("POST", path, sampled).await,
            (StatusCode::OK, json!(SAMPLE))
        );
        for unknown in [
            json!({ "provider": "fish_audio", "model": "s9", "voice": MINE }),
            json!({ "provider": "kokoro", "voice": "af_heart" }),
        ] {
            assert_eq!(
                code(&home.ask("POST", path, unknown).await),
                (400, "voice_unknown")
            );
        }
        assert_eq!(home.provider.heard.lock().len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_day_of_speech_is_counted_in_every_copy_of_the_hub_before_it_is_spoken() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        home.moved().await;
        let other = home.desk.store().afresh();
        let id = home.phone.id();
        let most = usize::try_from(DAY_BYTES).unwrap();
        assert!(other.phone_speaks(id, most - 10).await.unwrap());
        let (here, there) = tokio::join!(
            home.desk.store().phone_speaks(id, 8),
            other.phone_speaks(id, 8)
        );
        assert_ne!(here.unwrap(), there.unwrap(), "room for one of the two");

        assert_eq!(
            home.says("nova", "é").await.0,
            StatusCode::OK,
            "to the byte"
        );
        assert_eq!(code(&home.says("nova", "a").await), (429, "daily_limit"));
        let by_id = json!({ "provider": "fish_audio", "id": MINE });
        assert_eq!(
            code(&home.ask("POST", "/api/desk/voices/lookup", by_id).await),
            (429, "daily_limit")
        );
        assert_eq!(home.provider.heard.lock().len(), 1);
        assert!(home.provider.looked.lock().is_empty());
        let another = paired(home.desk.store(), PERSON, false).await.id;
        assert!(
            other.phone_speaks(another, 1).await.unwrap(),
            "each its own"
        );

        home.sql("UPDATE phone_speech SET day = day - 1").await;
        assert_eq!(home.says("nova", "A new day.").await.0, StatusCode::OK);

        // Counted already for a day this one's statement began before.
        home.sql("UPDATE phone_speech SET day = day + 2").await;
        assert!(!other.phone_speaks(id, most).await.unwrap());
        assert!(other.phone_speaks(id, 1).await.unwrap());
        let client = home.desk.store().pool().get().await.unwrap();
        let kept = "SELECT day > (now() AT TIME ZONE 'utc')::date, bytes \
                    FROM phone_speech WHERE phone = $1";
        let row = client.query_one(kept, &[&id]).await.unwrap();
        assert!(row.get::<_, bool>(0), "the day never goes back");
        let spoken = i64::try_from("A new day.".len() + 1).unwrap();
        assert_eq!(row.get::<_, i64>(1), spoken);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sample_is_counted_too() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        let spoken = usize::try_from(DAY_BYTES).unwrap() - SAMPLE.len();
        let store = home.desk.store();
        assert!(store.phone_speaks(home.phone.id(), spoken).await.unwrap());
        let sampled = async || {
            let voice = json!({ "provider": "fish_audio", "voice": MINE });
            home.ask("POST", "/api/desk/voices/sample", voice).await
        };
        assert_eq!(sampled().await.0, StatusCode::OK);
        assert_eq!(code(&sampled().await), (429, "daily_limit"));
        assert_eq!(home.provider.heard.lock().len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_spoken_while_it_cant_be_counted_or_the_phone_cant_be_read() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        home.moved().await;
        home.sql("ALTER TABLE phone_speech RENAME TO phone_speech_gone")
            .await;
        assert_eq!(code(&home.says("nova", "Hi.").await), (502, "unavailable"));
        home.sql("ALTER TABLE desk_phones RENAME TO desk_phones_gone")
            .await;
        assert_eq!(
            code(&home.says("nova", "Hi.").await),
            (503, "phone_unavailable")
        );
        assert!(home.provider.heard.lock().is_empty());
    })
    .await;
}

/// Reads who holds the hub, for 3 s each time while it is `slow`.
fn slowly(slow: &Arc<AtomicBool>) -> crate::phone::HoldsHub {
    let slow = Arc::clone(slow);
    Arc::new(move |_| {
        if slow.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(3));
        }
        Ok(true)
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sentence_is_spoken_though_the_phone_is_read_too_slowly_for_a_while() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        home.moved().await;
        let slow = Arc::new(AtomicBool::new(false));
        let phone = Phone::connect(home.desk.clone(), home.phone.id(), slowly(&slow));
        let app = served(&home.desk, &phone.await.unwrap(), &home.provider);
        let says = async || {
            let say = json!({ "place": HUB, "agent": "nova", "text": "Hi." });
            ask(&app, "POST", "/api/desk/voices/say", say).await
        };

        slow.store(true, Ordering::SeqCst);
        assert_eq!(says().await, (StatusCode::OK, json!("Hi.")));
        let voice = json!({ "provider": "fish_audio", "voice": FISH });
        let chosen = json!({ "place": HUB, "agent": "nova", "voice": voice, "speed": 1.0 });
        for (method, path, body) in [
            ("PUT", "/api/desk/voices/agent", chosen),
            ("POST", "/api/desk/voices/sample", voice),
        ] {
            let refused = ask(&app, method, path, body).await;
            assert_eq!(code(&refused), (503, "phone_unavailable"), "{path}");
        }

        // Read last longer ago than that may count.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(code(&says().await), (503, "phone_unavailable"));
        assert_eq!(home.provider.heard.lock().len(), 1);

        // Its link, out by now, is let in again once it is read.
        slow.store(false, Ordering::SeqCst);
        let again = async {
            while says().await.0 != StatusCode::OK {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let again = tokio::time::timeout(Duration::from_secs(15), again).await;
        again.expect("spoken again");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_spoken_to_a_phone_changed_here_since_it_was_read() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        home.moved().await;
        assert_eq!(home.says("nova", "Hi.").await.0, StatusCode::OK);
        // No phone can be read, though one can be removed.
        let store = home.desk.store();
        let mut client = store.pool().get().await.unwrap();
        let held = client.transaction().await.unwrap();
        held.batch_execute("LOCK TABLE desk_phone_switches IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        assert!(store.phone_remove(PERSON, home.phone.id()).await.unwrap());
        assert_eq!(
            code(&home.says("nova", "Hi.").await),
            (503, "phone_unavailable")
        );
        held.rollback().await.unwrap();
        assert_eq!(
            code(&home.says("nova", "Hi.").await),
            (403, "phone_removed")
        );
        assert_eq!(home.provider.heard.lock().len(), 1);
    })
    .await;
}

#[tokio::test]
async fn how_long_a_sentence_took_is_logged_and_whether_the_phone_gave_it_up() {
    with_test_pool(build_pool, |pool| async move {
        let (log, _logging) = Captured::on_this_thread();
        let held = Provider {
            holds: Some(Notify::new()),
            ..Provider::default()
        };
        let home = home(pool, held).await;
        home.moved().await;
        let say = json!({ "place": HUB, "agent": "nova", "text": "Purple giraffes." });
        let says = || {
            let (app, say) = (home.app.clone(), say.clone());
            tokio::spawn(async move { ask(&app, "POST", "/api/desk/voices/say", say).await })
        };
        let begun = async || {
            let begins = async {
                while home.provider.speaking.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let begins = tokio::time::timeout(Duration::from_secs(15), begins).await;
            begins.expect("its provider is asked");
        };
        let logged = || {
            let text = log.text();
            let lines = text
                .lines()
                .filter(|l| l.contains("a sentence for a phone"));
            lines.map(str::to_owned).collect::<Vec<_>>()
        };
        let said = says();
        begun().await;
        home.provider.holds.as_ref().unwrap().notify_one();
        assert_eq!(said.await.unwrap().0, StatusCode::OK);
        let given_up = says();
        begun().await;
        given_up.abort();
        assert!(given_up.await.unwrap_err().is_cancelled());

        let lines = logged();
        assert_eq!(lines.len(), 2, "one each: {lines:?}");
        for (line, ended) in [
            (&lines[0], "gave_up=false status=200"),
            (&lines[1], "gave_up=true"),
        ] {
            let parts = ["standing_ms=", "voices_ms=", "counted_ms=", "provider_ms="];
            let all = [ended, "bytes=16", "provider=\"fish_audio\""];
            for part in parts.into_iter().chain(all) {
                assert!(line.contains(part), "{part} in {line}");
            }
            for never in ["giraffes", FISH, "nova"] {
                assert!(!line.contains(never), "{never}");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn nothing_said_and_nothing_a_provider_says_is_logged() {
    with_test_pool(build_pool, |pool| async move {
        let (log, _logging) = Captured::on_this_thread();
        let home = home(pool, Provider::default()).await;
        home.moved().await;
        assert_eq!(
            home.says("nova", "Purple giraffes.").await.0,
            StatusCode::OK
        );
        *home.provider.fails.lock() = Some(SpeakError::Upstream {
            why: Unspoken::NoCredit,
            said: "the provider's words".into(),
        });
        let refused = home.says("nova", "Purple giraffes.").await;
        assert_eq!(code(&refused), (409, "no_credit"));
        let by_id = json!({ "provider": "fish_audio", "id": MINE });
        home.ask("POST", "/api/desk/voices/lookup", by_id).await;
        let logged = log.text();
        assert!(logged.contains("no_credit"), "{logged}");
        for never in ["giraffes", "the provider's words", MINE] {
            assert!(!logged.contains(never), "{never}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_are_spoken_at_once_over_all_of_a_phones_links_and_a_dropped_one_leaves_room() {
    with_test_pool(build_pool, |pool| async move {
        let held = Provider {
            holds: Some(Notify::new()),
            ..Provider::default()
        };
        let home = home(pool, held).await;
        home.moved().await;
        let connect = async |id: Uuid| {
            let phone = Phone::connect(home.desk.clone(), id, Arc::new(|_| Ok(true)));
            served(&home.desk, &phone.await.unwrap(), &home.provider)
        };
        let again = connect(home.phone.id()).await;
        let another = connect(paired(home.desk.store(), PERSON, false).await.id).await;
        let say = json!({ "place": HUB, "agent": "nova", "text": "Hi." });
        let said = |app: &Router| {
            let (app, say) = (app.clone(), say.clone());
            tokio::spawn(async move { ask(&app, "POST", "/api/desk/voices/say", say).await })
        };
        let speaking = async |many: usize| {
            for _ in 0..500 {
                if home.provider.speaking.load(Ordering::SeqCst) == many {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never {many} at once");
        };
        let (first, second) = (said(&home.app), said(&again));
        speaking(2).await;
        for app in [&home.app, &again] {
            let refused = ask(app, "POST", "/api/desk/voices/say", say.clone()).await;
            assert_eq!(code(&refused), (429, "busy"));
        }
        let others = said(&another);
        speaking(3).await;
        others.abort();
        speaking(2).await;

        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        speaking(1).await;
        let third = said(&again);
        speaking(2).await;

        let store = home.desk.store();
        assert!(store.phone_remove(PERSON, home.phone.id()).await.unwrap());
        for ends in [second, third] {
            let ended = tokio::time::timeout(Duration::from_secs(10), ends).await;
            assert_eq!(code(&ended.unwrap().unwrap()), (403, "phone_removed"));
        }
        speaking(0).await;
        assert!(home.desk.voiced().is_empty());
        assert_eq!(
            code(&home.says("nova", "Hi.").await),
            (403, "phone_removed")
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_phone_is_served_and_desk_itself_looks_voices_up() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, Provider::default()).await;
        home.moved().await;
        let speech = || Arc::clone(&home.provider) as Arc<dyn Speech>;
        let desks = router(home.desk.clone(), allow_all(), speech());
        let strangers = router(home.desk.clone(), Arc::new(Bearer), speech());
        let by_id = json!({ "provider": "fish_audio", "id": MINE, "name": "x" });
        for (method, path) in [
            ("GET", "/api/desk/voices"),
            ("PUT", "/api/desk/voices/agent"),
            ("PUT", "/api/desk/voices/default"),
            ("POST", "/api/desk/voices/custom"),
            ("POST", "/api/desk/voices/custom/remove"),
            ("POST", "/api/desk/voices/sample"),
            ("POST", "/api/desk/voices/say"),
            ("POST", "/api/desk/voices/hear?place=computer&agent=nova"),
        ] {
            let refused = ask(&desks, method, path, by_id.clone()).await;
            assert_eq!(code(&refused), (403, "phones_only"), "{method} {path}");
            let (status, _) = ask(&strangers, method, path, by_id.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        }
        let look_up = "/api/desk/voices/lookup";
        let (status, found) = ask(&desks, "POST", look_up, by_id.clone()).await;
        assert_eq!((status, &found["state"]), (StatusCode::OK, &json!("found")));
        let (status, _) = ask(&strangers, "POST", look_up, by_id).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(home.provider.heard.lock().is_empty());
    })
    .await;
}
