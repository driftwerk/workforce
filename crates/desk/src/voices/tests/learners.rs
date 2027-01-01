//! Someone learning a language, heard from a phone.

use axum::body::Bytes;

use super::*;
use crate::speech::Language;
use crate::voices::hearing::{Sound, BODY_LIMIT, BYTES_A_MS, HEARD, LONGEST};

/// What the stand-in for OpenAI hears in any sound.
pub(super) const WORDS: &str = "Eu não vou hoje.";

const HEAR: &str = "/api/desk/voices/hear?place=https%3A%2F%2Fhub.example.com&agent=nova";
const NOVA: &str = "voice.hearing.https://hub.example.com/nova";

fn chunk(name: &[u8; 4], holds: &[u8]) -> Vec<u8> {
    let size = (holds.len() as u32).to_le_bytes();
    let pad = vec![0; holds.len() % 2];
    [&name[..], &size[..], holds, &pad[..]].concat()
}

fn format(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
    let frame = channels * bits / 8;
    let says = [
        &tag.to_le_bytes()[..],
        &channels.to_le_bytes()[..],
        &rate.to_le_bytes()[..],
        &(rate * u32::from(frame)).to_le_bytes()[..],
        &frame.to_le_bytes()[..],
        &bits.to_le_bytes()[..],
    ];
    chunk(b"fmt ", &says.concat())
}

fn wav_of(chunks: &[Vec<u8>]) -> Vec<u8> {
    let chunks = chunks.concat();
    let size = (4 + chunks.len() as u32).to_le_bytes();
    [&b"RIFF"[..], &size[..], &b"WAVE"[..], &chunks[..]].concat()
}

fn samples(ms: usize) -> Vec<u8> {
    (0..ms * BYTES_A_MS).map(|n| (n % 251) as u8).collect()
}

fn said(samples: &[u8]) -> Vec<u8> {
    wav_of(&[format(1, 1, 16_000, 16), chunk(b"data", samples)])
}

/// `wav`, where its last chunk of `holds` bytes claims to be `size` long.
fn claiming(mut wav: Vec<u8>, holds: usize, size: u32) -> Vec<u8> {
    let at = wav.len() - holds - 4;
    wav[at..at + 4].copy_from_slice(&size.to_le_bytes());
    wav
}

async fn hears(app: &Router, path: &str, wav: impl Into<Sent>) -> (StatusCode, Value) {
    let request = Request::post(path)
        .header("content-type", "audio/wav")
        .body(wav.into())
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn with_key() -> Provider {
    Provider {
        openai: true,
        ..Provider::default()
    }
}

impl Home {
    async fn learns(&self, language: &str) {
        let kept = json!({ "more": true, "learning": language });
        self.sets(NOVA, kept).await;
    }

    async fn hears(&self, wav: Vec<u8>) -> (StatusCode, Value) {
        hears(&self.app, HEAR, wav).await
    }

    /// How much of its day the phone has been heard for.
    async fn heard_ms(&self) -> i64 {
        let client = self.desk.store().pool().get().await.unwrap();
        let counted = "SELECT COALESCE(sum(ms), 0)::bigint FROM phone_hearing";
        client.query_one(counted, &[]).await.unwrap().get(0)
    }
}

#[test]
fn the_samples_of_a_wav_are_sent_on_and_nothing_else_it_holds() {
    let spoken = samples(100);
    let ours = || format(1, 1, 16_000, 16);
    let data = || chunk(b"data", &spoken);
    let plain = said(&spoken);
    let longer = |mut wav: Vec<u8>| {
        wav[16] = 18;
        wav.insert(36, 0);
        wav.insert(36, 0);
        wav
    };
    let mut odd = spoken.clone();
    odd.push(7);
    for (what, wav) in [
        ("plain", plain.clone()),
        (
            "more before and after",
            wav_of(&[
                chunk(b"LIST", b"odd"),
                ours(),
                chunk(b"FLLR", &[0; 64]),
                data(),
                chunk(b"LIST", b"where it was recorded"),
            ]),
        ),
        ("a longer format", longer(plain.clone())),
        ("half a sample more", said(&odd)),
        (
            "a length not known yet",
            claiming(plain.clone(), spoken.len(), u32::MAX),
        ),
        ("a length of its own", {
            let mut wav = plain.clone();
            wav[4..8].copy_from_slice(&[0; 4]);
            wav
        }),
    ] {
        let sound = Sound::in_wav(&wav).unwrap_or_else(|why| panic!("{what}: {why:?}"));
        assert!(sound.wav() == plain, "{what}");
        assert_eq!(sound.ms(), 100, "{what}");
    }

    for (what, wav) in [
        ("nothing", vec![]),
        ("a name alone", b"RIFF".to_vec()),
        ("something else", b"ID3 this is no WAV at all".to_vec()),
        ("two channels", wav_of(&[format(1, 2, 16_000, 16), data()])),
        ("another rate", wav_of(&[format(1, 1, 44_100, 16), data()])),
        ("8 bits", wav_of(&[format(1, 1, 16_000, 8), data()])),
        ("not plain", wav_of(&[format(3, 1, 16_000, 16), data()])),
        ("half a format", wav_of(&[chunk(b"fmt ", &[1, 0]), data()])),
        ("no format yet", wav_of(&[data(), ours()])),
        ("no samples", wav_of(&[ours()])),
        ("too short", said(&spoken[2..])),
        ("none claimed", claiming(plain.clone(), spoken.len(), 0)),
    ] {
        let refused = Sound::in_wav(&wav).map_err(|why| why.told().1);
        assert_eq!(refused, Err("bad_sound"), "{what}");
    }
    let most = samples(60_000);
    assert_eq!(most.len(), LONGEST);
    assert!(Sound::in_wav(&said(&most)).is_ok());
    let more = said(&[most, vec![0; 2]].concat());
    let refused = Sound::in_wav(&more).map_err(|why| why.told().1);
    assert!(refused == Err("too_long"));
}

#[test]
fn a_sound_is_shown_by_its_length_alone() {
    let wav = said(&samples(100));
    let sound = Sound::in_wav(&wav).unwrap();
    assert_eq!(format!("{sound:?}"), "Sound(100 ms)");
}

#[test]
fn a_longer_sound_is_waited_for_longer() {
    for (ms, seconds) in [(100, 4), (4_900, 4), (5_000, 5), (30_000, 10), (60_000, 15)] {
        let wav = said(&samples(ms));
        let within = Sound::in_wav(&wav).unwrap().answered_within();
        assert_eq!(within, Duration::from_secs(seconds), "{ms}");
    }
}

#[test]
fn a_language_is_kept_under_the_code_desk_gives_it() {
    for (code, name) in [
        ("pt-BR", "Brazilian Portuguese"),
        ("pt-PT", "European Portuguese"),
        ("es", "Spanish"),
        ("fr", "French"),
        ("it", "Italian"),
        ("de", "German"),
        ("nl", "Dutch"),
        ("ja", "Japanese"),
        ("zh", "Mandarin Chinese"),
        ("ko", "Korean"),
    ] {
        let language: Language = serde_json::from_value(json!(code)).unwrap();
        assert_eq!(language.name(), name);
        assert_eq!(serde_json::to_value(language).unwrap(), code);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_shown_what_each_agent_is_heard_in() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, with_key()).await;
        let (_, shown) = home.ask("GET", "/api/desk/voices", Value::Null).await;
        assert_eq!(
            (&shown["hearing"], &shown["hears"]),
            (&json!([]), &json!(true))
        );
        home.learns("pt-BR").await;
        for (agent, kept) in [
            ("a", json!({ "more": true, "learning": null })),
            ("b", json!({ "more": false, "learning": "es" })),
            ("c", json!({ "more": true, "learning": "tlh", "since": 7 })),
            ("d", json!({ "more": true })),
            ("e", json!({})),
            ("f", json!(true)),
            ("g", json!({ "more": "yes" })),
            ("h", Value::Null),
        ] {
            let key = format!("voice.hearing.computer/{agent}");
            home.sets(&key, kept).await;
        }
        let more = json!({ "more": true, "learning": null });
        home.sets("voice.hearing.nowhere/nova", more).await;

        let (status, shown) = home.ask("GET", "/api/desk/voices", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(shown["movedOver"], false, "they don't wait for the voices");
        let at = |agent: &str, more: bool| {
            json!({ "place": "computer", "agent": agent, "more": more, "learning": null })
        };
        assert_eq!(
            shown["hearing"],
            json!([
                at("a", true),
                at("b", false),
                at("c", true),
                at("d", true),
                at("e", false),
                { "place": HUB, "agent": "nova", "more": true, "learning": "pt-BR" },
            ])
        );
        assert_eq!(shown["agents"], json!([]));

        for thinks in [false, true] {
            let keyless = Arc::new(Provider {
                thinks,
                ..Provider::default()
            });
            let app = served(&home.desk, &home.phone, &keyless);
            let (_, shown) = ask(&app, "GET", "/api/desk/voices", Value::Null).await;
            assert_eq!(shown["hears"], false, "a key to think with: {thinks}");
            assert_eq!(shown["providers"][2]["hasKey"], thinks, "as it speaks");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_learner_is_heard_in_the_language_the_hub_keeps_whatever_the_phone_says() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, with_key()).await;
        home.learns("pt-BR").await;
        let spoken = samples(1_500);
        let tagged = wav_of(&[
            chunk(b"LIST", b"recorded at home"),
            format(1, 1, 16_000, 16),
            chunk(b"data", &spoken),
        ]);
        let path = format!("{HEAR}&learning=es&language=es");
        assert_eq!(
            hears(&home.app, &path, tagged).await,
            (StatusCode::OK, json!({ "text": WORDS }))
        );
        let listened = home.provider.listened.lock().clone();
        assert_eq!(listened.len(), 1);
        assert_eq!(listened[0].learning, Language::BrazilianPortuguese);
        assert!(listened[0].wav == said(&spoken));
        assert_eq!(home.heard_ms().await, 1_500);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_may_not_be_heard_is_refused_before_it_is_sent_or_counted() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, with_key()).await;
        let sound = || said(&samples(100));
        let not_learning = (409, "not_learning");
        assert_eq!(code(&home.hears(sound()).await), not_learning);
        for kept in [
            json!({ "more": true, "learning": null }),
            json!({ "more": false, "learning": "pt-BR" }),
            json!({ "learning": "pt-BR" }),
            json!({ "more": true, "learning": "tlh" }),
            json!("pt-BR"),
        ] {
            home.sets(NOVA, kept.clone()).await;
            let refused = home.hears(sound()).await;
            assert_eq!(code(&refused), not_learning, "{kept}");
        }

        home.learns("pt-BR").await;
        let elsewhere = "/api/desk/voices/hear?place=computer&agent=nova";
        let refused = hears(&home.app, elsewhere, sound()).await;
        assert_eq!(code(&refused), not_learning, "one of that id elsewhere");
        for path in [
            "/api/desk/voices/hear",
            "/api/desk/voices/hear?place=computer",
            "/api/desk/voices/hear?place=laptop&agent=nova",
            "/api/desk/voices/hear?place=computer&agent=",
        ] {
            let refused = hears(&home.app, path, sound()).await;
            assert_eq!(code(&refused), (400, "invalid"), "{path}");
        }
        for (wav, told) in [
            (b"not a sound".to_vec(), (400, "bad_sound")),
            (said(&samples(99)), (400, "bad_sound")),
            (said(&samples(60_001)), (413, "too_long")),
            (vec![0; BODY_LIMIT + 1], (413, "too_long")),
        ] {
            assert_eq!(code(&home.hears(wav).await), told);
        }

        for thinks in [false, true] {
            let keyless = Arc::new(Provider {
                thinks,
                ..Provider::default()
            });
            let app = served(&home.desk, &home.phone, &keyless);
            let refused = hears(&app, HEAR, sound()).await;
            assert_eq!(code(&refused), (409, "no_key"), "{thinks}");
            assert!(refused.1["error"].as_str().unwrap().contains("OpenAI"));
            assert!(keyless.listened.lock().is_empty());
        }

        assert!(home.provider.listened.lock().is_empty());
        assert_eq!(home.heard_ms().await, 0);

        // The other routes take no more than they did: only its size is wrong
        // with the longer of these.
        home.moved().await;
        let padded = |by: usize| format!("Hi.{}", " ".repeat(by));
        let spoken = home.says("nova", &padded(1_000)).await;
        assert_eq!(spoken, (StatusCode::OK, json!("Hi.")));
        let refused = home.says("nova", &padded(crate::voices::BODY_LIMIT)).await;
        assert_eq!(code(&refused), (400, "invalid"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sound_is_read_only_from_a_phone_and_a_broken_one_is_no_sound() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, with_key()).await;
        let unread = || {
            Sent::from_stream(futures::stream::poll_fn(
                |_| -> std::task::Poll<Option<std::io::Result<Bytes>>> {
                    panic!("the sound was read")
                },
            ))
        };
        assert_eq!(
            code(&hears(&home.app, HEAR, unread()).await),
            (409, "not_learning")
        );
        home.learns("pt-BR").await;
        let speech = || Arc::clone(&home.provider) as Arc<dyn Speech>;
        let desks = router(home.desk.clone(), allow_all(), speech());
        let strangers = router(home.desk.clone(), Arc::new(Bearer), speech());
        let refused = hears(&desks, HEAR, unread()).await;
        assert_eq!(code(&refused), (403, "phones_only"));
        let (status, _) = hears(&strangers, HEAR, unread()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let begun = Ok(Bytes::from(said(&samples(100))));
        let broken = Err(std::io::Error::other("it broke off"));
        let broken = Sent::from_stream(futures::stream::iter([begun, broken]));
        assert_eq!(
            code(&hears(&home.app, HEAR, broken).await),
            (400, "bad_sound")
        );
        assert!(home.provider.listened.lock().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn why_openai_doesnt_hear_a_learner_is_told_apart_and_never_in_its_words() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, with_key()).await;
        home.learns("fr").await;
        let upstream = |why| SpeakError::Upstream {
            why,
            said: "the provider's words".into(),
        };
        for (fails, told) in [
            (SpeakError::NoKey(SpeechProvider::OpenAi), (409, "no_key")),
            (upstream(Unspoken::NoAccess), (409, "no_access")),
            (upstream(Unspoken::NoCredit), (409, "no_credit")),
            (upstream(Unspoken::Busy), (429, "busy")),
            (upstream(Unspoken::Unavailable), (502, "unavailable")),
        ] {
            *home.provider.fails.lock() = Some(fails);
            let refused = home.hears(said(&samples(100))).await;
            assert_eq!(code(&refused), told);
            let error = refused.1["error"].as_str().unwrap();
            assert!(!error.contains("the provider's words"), "{error}");
            assert!(!error.contains("voice"), "it is about hearing: {error}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_learner_openai_never_answers_is_given_up_in_time() {
    with_test_pool(build_pool, |pool| async move {
        let held = Provider {
            holds: Some(Notify::new()),
            ..with_key()
        };
        let home = home(pool, held).await;
        home.learns("pt-BR").await;
        let began = std::time::Instant::now();
        let refused = home.hears(said(&samples(100))).await;
        assert_eq!(code(&refused), (502, "unavailable"));
        assert!(began.elapsed() >= Duration::from_secs(4));
        assert_eq!(home.provider.listened.lock().len(), 1);
        assert_eq!(home.provider.speaking.load(Ordering::SeqCst), 0);
        assert!(home.desk.voiced().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_learner_is_given_up_once_their_phone_is_removed() {
    with_test_pool(build_pool, |pool| async move {
        let held = Provider {
            holds: Some(Notify::new()),
            ..with_key()
        };
        let home = home(pool, held).await;
        home.learns("pt-BR").await;
        let app = home.app.clone();
        // Long enough that it isn't given up for being late.
        let hearing = tokio::spawn(async move { hears(&app, HEAR, said(&samples(60_000))).await });
        let speaking = async |many: usize| {
            for _ in 0..500 {
                if home.provider.speaking.load(Ordering::SeqCst) == many {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never {many} at once");
        };
        speaking(1).await;
        let store = home.desk.store();
        assert!(store.phone_remove(PERSON, home.phone.id()).await.unwrap());
        let ended = tokio::time::timeout(Duration::from_secs(10), hearing).await;
        assert_eq!(code(&ended.unwrap().unwrap()), (403, "phone_removed"));
        speaking(0).await;
        let refused = home.hears(said(&samples(100))).await;
        assert_eq!(code(&refused), (403, "phone_removed"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_day_of_hearing_is_counted_in_every_copy_of_the_hub_apart_from_speech() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, with_key()).await;
        home.moved().await;
        home.learns("pt-BR").await;
        let (store, other) = (home.desk.store(), home.desk.store().afresh());
        let id = home.phone.id();
        let most = usize::try_from(HEARD.most).unwrap();
        assert_eq!(most, 2 * 60 * 60 * 1000);
        assert!(other.phone_hears(id, most - 1_000).await.unwrap());
        let (here, there) = tokio::join!(store.phone_hears(id, 900), other.phone_hears(id, 900));
        assert_ne!(here.unwrap(), there.unwrap(), "room for one of the two");

        let sound = || said(&samples(100));
        assert_eq!(home.hears(sound()).await.0, StatusCode::OK, "to the end");
        assert_eq!(code(&home.hears(sound()).await), (429, "daily_limit"));
        assert_eq!(home.provider.listened.lock().len(), 1, "counted first");
        assert_eq!(home.says("nova", "Hi.").await.0, StatusCode::OK);
        let another = paired(store, PERSON, false).await.id;
        assert!(other.phone_hears(another, 1).await.unwrap(), "each its own");

        home.sql("UPDATE phone_hearing SET day = day - 1").await;
        let spoken = usize::try_from(DAY_BYTES).unwrap() - "Hi.".len();
        assert!(store.phone_speaks(id, spoken).await.unwrap());
        assert_eq!(code(&home.says("nova", "Hi.").await), (429, "daily_limit"));
        assert_eq!(home.hears(sound()).await.0, StatusCode::OK, "a new day");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_heard_while_it_cant_be_counted() {
    with_test_pool(build_pool, |pool| async move {
        let home = home(pool, with_key()).await;
        home.learns("pt-BR").await;
        home.sql("ALTER TABLE phone_hearing RENAME TO phone_hearing_gone")
            .await;
        let refused = home.hears(said(&samples(100))).await;
        assert_eq!(code(&refused), (502, "unavailable"));
        assert!(home.provider.listened.lock().is_empty());
    })
    .await;
}

#[tokio::test]
async fn nothing_a_learner_says_and_nothing_openai_says_is_logged() {
    with_test_pool(build_pool, |pool| async move {
        let (log, _logging) = Captured::on_this_thread();
        let home = home(pool, with_key()).await;
        home.learns("pt-BR").await;
        let sound = || said(&samples(100));
        assert_eq!(home.hears(sound()).await.0, StatusCode::OK);
        *home.provider.fails.lock() = Some(SpeakError::Upstream {
            why: Unspoken::NoCredit,
            said: "the provider's words".into(),
        });
        assert_eq!(code(&home.hears(sound()).await), (409, "no_credit"));
        let logged = log.text();
        for told in [
            "a learner was heard",
            "a learner wasn't heard",
            "sound_ms=100",
            "no_credit",
        ] {
            assert!(logged.contains(told), "{told}: {logged}");
        }
        for never in [WORDS, "the provider's words", "RIFF", "WAVE"] {
            assert!(!logged.contains(never), "{never}");
        }
    })
    .await;
}
