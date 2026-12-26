//! The files a phone's messages carry (`desk_phones::files`).

use workforce_agent::artifacts::ArtifactId;
use workforce_common::session::SessionAttachment;
use workforce_desk::phone_file_store::{Came, Piece};

use super::*;
use crate::desk_attachments::tests::store;

const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0,
    0, 4, 0, 0, 0, 3, 8, 6, 0, 0, 0,
];
const HALF: usize = 10;

async fn call(app: &Router, method: &str, path: &str, body: &[u8]) -> (StatusCode, Bytes) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::from(body.to_vec()))
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    (
        status,
        to_bytes(answer.into_body(), usize::MAX).await.unwrap(),
    )
}

fn file_at(id: impl std::fmt::Display) -> String {
    format!("/api/desk/dm/scout/files/{id}")
}

async fn piece(app: &Router, id: Uuid, at: usize, bytes: &[u8]) -> (StatusCode, Value) {
    let path = format!(
        "{}?name=..%2FDog.png&size={}&at={at}",
        file_at(id),
        PNG.len()
    );
    let (status, said) = call(app, "PUT", &path, bytes).await;
    (status, serde_json::from_slice(&said).unwrap_or_default())
}

/// A picture given whole: its id, and its artifact's.
async fn given(app: &Router) -> (Uuid, String) {
    let id = Uuid::new_v4();
    let (status, said) = piece(app, id, 0, PNG).await;
    assert_eq!(status, StatusCode::OK, "{said}");
    (
        id,
        said["file"]["artifact_id"].as_str().unwrap().to_string(),
    )
}

fn is_stored(artifact: &str) -> bool {
    let id = ArtifactId::parse(artifact).unwrap();
    store().metadata("scout", &id).unwrap().is_some()
}

async fn until_gone(artifact: &str) {
    eventually("the file let go of", async || {
        (!is_stored(artifact)).then_some(())
    })
    .await;
}

impl Hub {
    /// The files on the person's messages in their DM with Scout, by the
    /// message's words.
    fn files(&self) -> Vec<(String, Vec<SessionAttachment>)> {
        let scout = self.phones.state.registry.get("scout").unwrap();
        let dm = scout.sessions.find(DESK_CHANNEL, &self.person).unwrap();
        dm.map(|dm| dm.messages)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.role == MessageRole::User)
            .map(|m| (m.content, m.attachments.unwrap_or_default()))
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_given_in_pieces_to_two_copies_of_the_hub_is_whole_once_and_read_back() {
    with_test_pool(build_pool, |pool| async move {
        store();
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let id = Uuid::new_v4();
        let first = Piece {
            name: "Dog.png",
            size: PNG.len() as i64,
            at: 0,
            bytes: &PNG[..HALF],
        };
        let other = hub.other.store();
        let came = other.phone_file_piece("scout", (phone, id), first).await;
        assert_eq!(came.unwrap(), Came::Has(HALF as i64));

        let had = json!({ "had": HALF });
        assert_eq!(piece(&app, id, 0, PNG).await, (StatusCode::OK, had));
        let whole = piece(&app, id, HALF, &PNG[HALF..]).await;
        assert_eq!(whole.0, StatusCode::OK, "{}", whole.1);
        let file = &whole.1["file"];
        assert_eq!(file["filename"], "Dog.png");
        assert_eq!(file["media_type"], "image/png");
        assert_eq!((&file["width"], &file["height"]), (&json!(4), &json!(3)));
        assert_eq!(piece(&app, id, HALF, &PNG[HALF..]).await, whole, "again");

        let artifact = file["artifact_id"].as_str().unwrap();
        let read = call(&app, "GET", &file_at(artifact), b"").await;
        assert_eq!(read, (StatusCode::OK, Bytes::from_static(PNG)));
        let none = call(&app, "GET", &file_at(Uuid::new_v4()), b"").await;
        assert_eq!(none.0, StatusCode::NOT_FOUND);

        for (query, status) in [
            ("name=a&size=0&at=0", StatusCode::BAD_REQUEST),
            ("name=a&size=9000000000&at=0", StatusCode::PAYLOAD_TOO_LARGE),
            ("name=a&size=1&at=0", StatusCode::CONFLICT),
        ] {
            let path = format!("{}?{query}", file_at(Uuid::new_v4()));
            assert_eq!(call(&app, "PUT", &path, PNG).await.0, status, "{query}");
        }

        assert!(is_stored(artifact));
        let gone = call(&app, "DELETE", &file_at(id), b"").await;
        assert_eq!(gone.0, StatusCode::NO_CONTENT);
        until_gone(artifact).await;
    })
    .await;
}

/// Whether the agent's DM runs in turns or as one conversation, a message is
/// kept once with its files, words or none.
async fn is_said_with_its_files(oversight: &'static str) {
    with_test_pool(build_pool, move |pool| async move {
        store();
        let dir = tempfile::tempdir().unwrap();
        let conversing = oversight == CONVERSING;
        let hub = match conversing {
            true => hub_conversing(pool, dir.path()).await,
            false => hub_overseen(pool, dir.path(), oversight).await,
        };
        if conversing {
            hub.conversation().await;
        }
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let (picture, artifact) = given(&app).await;
        let body = json!({ "id": Uuid::new_v4(), "text": "", "files": [picture] });
        for _ in 0..2 {
            let said = ask(&app, "POST", SAY, body.clone()).await;
            assert_eq!(said, (StatusCode::OK, json!({ "kept": true })));
        }
        let carried = SessionAttachment::from_artifact("Dog.png", "image/png", &artifact);
        assert_eq!(hub.files(), [(String::new(), vec![carried.clone()])]);
        assert!(is_stored(&artifact));

        let path = "/api/desk/conversations/scout";
        let (_, read) = ask(&app, "GET", path, Value::Null).await;
        let shown = read["messages"].as_array().unwrap().iter();
        let shown: Vec<_> = shown.filter(|m| m["from"] == "user").collect();
        assert_eq!(shown[0]["attachments"][0]["artifact_id"], json!(artifact));

        let unknown = json!({ "id": Uuid::new_v4(), "text": "And", "files": [Uuid::new_v4()] });
        let (status, said) = ask(&app, "POST", SAY, unknown).await;
        assert_eq!(status, StatusCode::CONFLICT, "{said}");
        assert_eq!(hub.files().len(), 1, "it wasn't said without its file");
        let again = json!({ "id": Uuid::new_v4(), "text": "And", "files": [picture, picture] });
        let said = ask(&app, "POST", SAY, again).await;
        assert_eq!(said, (StatusCode::OK, json!({ "kept": true })));
        assert_eq!(hub.files()[1], ("And".to_string(), vec![carried]));

        let (status, _) = call(&app, "DELETE", &file_at(picture), b"").await;
        assert_eq!(status, StatusCode::CONFLICT, "its agent has it");
        let removed = hub.other.store().phone_remove(&hub.person, phone);
        assert!(removed.await.unwrap());
        crate::desk_phones::files::tidied(hub.other.store()).await;
        assert!(is_stored(&artifact), "its message keeps it");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_whose_dm_runs_in_turns_is_said_a_message_with_its_files() {
    is_said_with_its_files("[oversight]\nenabled = true\n").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversing_boss_is_said_a_message_with_its_files() {
    is_said_with_its_files(CONVERSING).await;
}

/// The running turn takes in words alone, so a message with files waits for
/// its own; taken back before that, its files go.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_with_files_waits_for_a_turn_of_its_own_and_takes_them_along_when_stopped() {
    with_test_pool(build_pool, |pool| async move {
        store();
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let scout = hub.phones.state.registry.get("scout").unwrap();
        let dm = scout
            .sessions
            .get_or_create(DESK_CHANNEL, &hub.person, "scout")
            .unwrap();
        let (_turn, mut inbox) = hold_session(&scout, &dm.id).await;
        let (picture, artifact) = given(&app).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Look", "files": [picture] });
        let (status, said) = ask(&app, "POST", SAY, body).await;
        assert_eq!(
            (status, said),
            (StatusCode::ACCEPTED, json!({ "kept": false }))
        );
        assert!(inbox.rx.try_recv().is_err());
        assert!(is_stored(&artifact));

        let (status, said) = ask(&app, "POST", &stop_of(id), json!({})).await;
        assert_eq!((status, &said["stopped"]), (StatusCode::OK, &json!(true)));
        until_gone(&artifact).await;
    })
    .await;
}

/// The last piece sent several times at once is one file, and a file that
/// came otherwise than it was sent is asked for from its start.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_put_together_once_and_only_as_it_was_sent() {
    with_test_pool(build_pool, |pool| async move {
        store();
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let id = Uuid::new_v4();
        assert_eq!(piece(&app, id, 0, &PNG[..HALF]).await.0, StatusCode::OK);
        let last = || piece(&app, id, HALF, &PNG[HALF..]);
        let all = futures::future::join_all((0..8).map(|_| last())).await;
        let (_, whole) = last().await;
        assert!(whole["file"]["artifact_id"].is_string(), "{whole}");
        for (status, said) in all {
            match status {
                StatusCode::OK => assert_eq!(said, whole),
                status => assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE),
            }
        }

        let hash = |bytes: &[u8]| hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes));
        let id = Uuid::new_v4();
        for (sent, status) in [
            (hash(b"another"), StatusCode::SERVICE_UNAVAILABLE),
            (hash(PNG), StatusCode::OK),
        ] {
            let had = piece(&app, id, 0, b"").await;
            assert_eq!(had, (StatusCode::OK, json!({ "had": 0 })));
            let (at, size) = (file_at(id), PNG.len());
            let path = format!("{at}?name=Dog.png&size={size}&at=0&sha256={sent}");
            assert_eq!(call(&app, "PUT", &path, PNG).await.0, status);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_on_no_message_goes_with_its_phone() {
    with_test_pool(build_pool, |pool| async move {
        store();
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let (_, artifact) = given(&app).await;
        let stop = CancellationToken::new();
        crate::desk_phones::files::start(hub.phones.desk.clone(), stop.clone());
        let removed = hub.phones.desk.store().phone_remove(&hub.person, phone);
        assert!(removed.await.unwrap());
        until_gone(&artifact).await;
        stop.cancel();
    })
    .await;
}
