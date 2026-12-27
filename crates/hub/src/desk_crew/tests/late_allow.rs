//! A devbox session asks to merge its own pull request, Sarah at Act fully
//! at home running it (VEL-132, 27 Dec: such a merge stayed pending with no
//! decision call waiting on it, Sarah's allow was refused, and she was told
//! nothing).
//!
//! - A merge whose checks passed goes to her home, whose answer says which
//!   jobs her sessions hold: allowed, never left waiting on a list nobody
//!   asked for.
//! - Her own allow answers the call that waits, by the jobs it carries.
//! - With no call waiting, her allow is done too, and refused by what would
//!   refuse a decision call: a failed check, a hold, a job another session
//!   holds, Act fully not in force.
//! - She is told of each request no call is deciding, and why.

use workforce_desk::grant::BossRef;
use workforce_desk::hold_store::{Hold, Until};
use workforce_desk::model::Decision;

use super::super::relayed_decide::{DECIDED, TAKE};
use super::super::served::{ServedCall, ServedStatus};
use super::act_fully::git;
use super::decides_at_once::behavior;
use super::relayed_decide::{ask, counted, grant, pending, post, relayed, waits_on_person, SARAH};
use super::served::native;
use super::ships::{checks_say, head_of, pull_request};
use super::*;

/// devbox, Sarah's session on `acme/web`'s #7 running there.
struct Devbox {
    base: PathBuf,
    crew: Arc<CrewHub>,
    d: Desk,
    app: axum::Router,
    token: String,
    session: uuid::Uuid,
    url: String,
    head: String,
    /// What it left for Sarah's home, each once.
    notes: parking_lot::Mutex<Vec<Value>>,
    _llm: wiremock::MockServer,
}

impl Devbox {
    async fn start(dir: &Path, pool: workforce_postgres::PostgresPool) -> Self {
        let base = std::fs::canonicalize(dir).unwrap();
        pull_request(&base);
        let web = base.join("web");
        let head = head_of(&web);
        let mut options = options(&base, installed_cli(&base), not_installed(&base));
        let tools = super::standing::gh_answering(&base, &[]);
        options
            .env
            .insert("PATH".into(), format!("{}:/usr/bin:/bin", tools.display()));
        let d = desk_on(pool, options, workforce_desk::Floor::default()).await;
        // devbox runs no agents of its own that oversee.
        let (_any, crew, d, llm) =
            overseeing_on(&base, d, "ok", "[oversight]\nenabled = false\n", &[], FAST).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        std::fs::create_dir_all(base.join("anchor")).unwrap();
        let anchor = new_session(&d, &base, "anchor").await;
        let item = workforce_desk::session_item(anchor.id);
        d.change_layout(|l| l.create("acme", "Acme", std::slice::from_ref(&item), None))
            .await
            .unwrap();
        let (code, out) = native(&d, "PUT", "/api/desk/grants/acme", grant(1, "act", &web)).await;
        assert_eq!(code, StatusCode::OK, "{out}");
        let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
        let token = crew.state.auth_token.clone();
        // Sarah starts it at Act, then holds the grant at Act fully.
        let r = crew
            .serve_crew(
                ServedCall {
                    tool: "crew.start_session".into(),
                    input: json!({"folder": web.to_string_lossy(), "goal": "Ship the fix",
                                  "engine": "claude", "reason": "Next up."}),
                    boss: BossRef::Local {
                        agent: "sarah".into(),
                    },
                    link_id: Some("home-relay".into()),
                    call_id: Some(uuid::Uuid::new_v4().to_string()),
                    ceiling: None,
                    outside: None,
                },
                "acme",
            )
            .await;
        assert_eq!(r.status, ServedStatus::Ok, "{:?}", r.body);
        let (code, out) = native(&d, "PUT", "/api/desk/grants/acme", grant(2, "full", &web)).await;
        assert_eq!(code, StatusCode::OK, "{out}");
        crew.read_spent_today(&crew.overseers()).await;
        let session = eventually("Sarah's session", async || {
            d.charges()
                .into_iter()
                .find(|c| c.boss == SARAH)
                .map(|c| c.session)
        })
        .await;
        let url = hook_url(&base, session).await;
        checks_say(&base, &head, "completed", r#""success""#);
        let b = Self {
            base,
            crew,
            d,
            app,
            token,
            session,
            url,
            head,
            notes: Default::default(),
            _llm: llm,
        };
        b.take(true).await;
        assert!(b.d.boss_unbound(SARAH), "Act fully is in force");
        b
    }

    fn merge(&self) -> String {
        format!("gh pr merge 7 --squash --match-head-commit {}", self.head)
    }

    /// Sarah's call, with her switches as her home sends them.
    async fn post(&self, tool: &str, input: Value) -> Value {
        let mut call = relayed(tool, input, "local:sarah", "full");
        call["act"] = grant(2, "full", &self.base)["act"].clone();
        post(&self.app, &self.token, call).await
    }

    /// One take of Sarah's home: what it hands back.
    async fn take(&self, in_force: bool) -> Vec<Value> {
        let taken: Vec<Value> = self.notes.lock().iter().map(|n| n["id"].clone()).collect();
        let out = self
            .post(
                TAKE,
                counted(json!({"inForce": in_force, "notesTaken": taken,
                               "sentAt": chrono::Utc::now().timestamp_millis()})),
            )
            .await;
        let list = |k: &str| out["body"][k].as_array().cloned().unwrap_or_default();
        let mut notes = self.notes.lock();
        for n in list("notes") {
            if !notes.iter().any(|m| m["id"] == n["id"]) {
                notes.push(n);
            }
        }
        list("decisions")
    }

    /// Takes until a decision is handed back.
    async fn handed(&self) -> Value {
        eventually("handed to her home", async || {
            self.take(true).await.into_iter().next()
        })
        .await
    }

    /// Takes until something is left about request `approval`.
    async fn left(&self, approval: uuid::Uuid) -> Value {
        eventually("what was left of it", async || {
            self.take(true).await;
            self.notes
                .lock()
                .iter()
                .find(|n| n["of"]["approval"] == json!(approval))
                .cloned()
        })
        .await
    }

    async fn decided(&self, id: &Value, text: &str, jobs: Option<Value>) {
        let mut input = json!({"decideId": id, "text": text});
        if let Some(j) = jobs {
            input["heldJobs"] = j;
        }
        let out = self.post(DECIDED, input).await;
        assert_eq!(out["status"], "ok", "{out}");
    }

    /// Sarah's own allow of `approval`, said in a turn of hers at home.
    async fn allow(&self, approval: uuid::Uuid, jobs: Value) -> Value {
        self.post(
            "crew.approve",
            json!({"session_id": self.session, "approval_id": approval,
                   "reason": "Its checks passed.", "held_jobs": jobs}),
        )
        .await
    }

    /// The merge asked, and left to the person by her home's ASK: pending,
    /// with no decision call waiting on it.
    async fn left_asking(&self) -> (tokio::task::JoinHandle<Value>, uuid::Uuid) {
        let asked = ask(&self.url, &self.merge());
        let a = pending(&self.d, self.session, &self.merge()).await;
        let given = self.handed().await;
        self.decided(&given["decideId"], "ASK: may it merge #7?", Some(json!([])))
            .await;
        waits_on_person(&self.d, self.session).await;
        (asked, a)
    }

    fn still_waits(&self, approval: uuid::Uuid) -> bool {
        self.d
            .view(self.session)
            .unwrap()
            .pending
            .is_some_and(|p| p.id == approval)
    }
}

async fn answered(asked: tokio::task::JoinHandle<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(20), asked)
        .await
        .expect("answered")
        .unwrap()
}

/// A job that can't be undone, held by another of Sarah's sessions in
/// `acme/web`, as her home says it.
fn held_elsewhere() -> Value {
    json!([held(uuid::Uuid::new_v4(), Some("acme/web/release/4"))])
}

/// A job that can't be undone, `key` its own, held by `session`.
fn held(session: uuid::Uuid, key: Option<&str>) -> Value {
    let text = format!("Do {} now.", key.unwrap_or("release 4"));
    let mut a = workforce_desk::assignment::Assignment::new("desk", session, &text);
    a.job_key = key.map(str::to_string);
    a.job = key.map(str::to_string);
    a.irreversible = true;
    a.claims = true;
    a.state = workforce_desk::assignment::AssignmentState::Open;
    json!(a.compared())
}

/// The first merge since devbox's hub started, no directive of the person's
/// kept there: her home hasn't said yet which jobs her sessions hold. It is
/// asked, and its answer brings them.
#[tokio::test(flavor = "multi_thread")]
async fn a_devbox_sessions_green_merge_is_decided_by_its_home_and_never_left_waiting() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        assert_eq!(b.crew.relayed_held(SARAH, "acme"), None);
        let asked = ask(&b.url, &b.merge());
        pending(&b.d, b.session, &b.merge()).await;
        let given = b.handed().await;
        let prompt = given["prompt"].as_str().unwrap();
        assert!(
            prompt.contains(workforce_desk::plan::MERGE_CHECKED),
            "{prompt}"
        );
        b.decided(
            &given["decideId"],
            "ALLOW: its checks passed",
            Some(json!([])),
        )
        .await;
        assert_eq!(behavior(&answered(asked).await), "allow");

        // A red one is still refused at once, her home never asked.
        checks_say(&b.base, &b.head, "completed", r#""failure""#);
        let red = answered(ask(&b.url, &b.merge())).await;
        assert_eq!(behavior(&red), "deny", "{red}");
        assert_eq!(b.take(true).await, Vec::<Value>::new());
    })
    .await;
}

/// While its decision call waits, Sarah's own allow is its answer, judged by
/// the jobs that allow carries: allowed with none, the person's beside one.
#[tokio::test(flavor = "multi_thread")]
async fn her_own_allow_answers_the_waiting_call_by_the_jobs_it_carries() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let asked = ask(&b.url, &b.merge());
        let a = pending(&b.d, b.session, &b.merge()).await;
        b.handed().await;
        let out = b.allow(a, json!([])).await;
        assert_eq!(out["status"], "ok", "{out}");
        assert_eq!(behavior(&answered(asked).await), "allow");

        let asked = ask(&b.url, &b.merge());
        let a = pending(&b.d, b.session, &b.merge()).await;
        b.handed().await;
        let out = b.allow(a, held_elsewhere()).await;
        assert_eq!(out["status"], "ok", "{out}");
        let left = b.left(a).await;
        assert!(
            left["why"].as_str().unwrap().contains("run it twice"),
            "{left}"
        );
        assert!(b.still_waits(a) && !asked.is_finished());
        b.d.decide(b.session, a, Decision::Deny, None).unwrap();
        answered(asked).await;
    })
    .await;
}

/// With no decision call waiting, Sarah's allow is done, once nothing that
/// holds a decision call refuses it, and she is told of the wait and why.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_no_call_waits_on_is_hers_to_allow_and_held_to_the_same_checks() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let (asked, a) = b.left_asking().await;
        let left = b.left(a).await;
        assert_eq!(left["kind"], "waits", "{left}");
        assert_eq!(left["of"]["session"], json!(b.session));
        assert!(
            left["why"].as_str().unwrap().contains("may it merge #7?"),
            "{left}"
        );

        let refused = async |why: &str, jobs: Value| {
            let out = b.allow(a, jobs).await;
            assert_ne!(out["status"], "ok", "{why}: {out}");
            assert!(out.to_string().contains(why), "{why}: {out}");
            assert!(b.still_waits(a) && !asked.is_finished(), "{why}");
        };
        // A check that failed since.
        checks_say(&b.base, &b.head, "completed", r#""failure""#);
        refused("Checks failed", json!([])).await;
        checks_say(&b.base, &b.head, "completed", r#""success""#);
        // Beside a job another session holds, or the jobs not said.
        refused("run it twice", held_elsewhere()).await;
        refused("didn't say which jobs", Value::Null).await;
        // Its session held on one of the person's directives.
        let directive =
            b.d.store()
                .directive_own(
                    workforce_desk::rooms::YOU,
                    workforce_desk::preference::MAIN,
                    "Merge nothing on Friday",
                )
                .await
                .unwrap()
                .unwrap();
        b.d.store()
            .hold_put(&Hold {
                session: b.session,
                boss: SARAH.into(),
                owner: workforce_desk::rooms::YOU.into(),
                directive_id: directive.id,
                until: Until::DirectiveWithdrawn,
                question: uuid::Uuid::new_v4(),
            })
            .await
            .unwrap();
        refused("held", json!([])).await;
        b.d.store().hold_end(b.session).await.unwrap();
        // Another request's id.
        let out = b.allow(uuid::Uuid::new_v4(), json!([])).await;
        assert_ne!(out["status"], "ok", "{out}");
        assert!(b.still_waits(a) && !asked.is_finished());

        b.take(true).await;
        let out = b.allow(a, json!([])).await;
        assert_eq!(out["status"], "ok", "{out}");
        assert_eq!(behavior(&answered(asked).await), "allow");
        // Done once.
        let out = b.allow(a, json!([])).await;
        assert_ne!(out["status"], "ok", "{out}");
    })
    .await;
}

/// Held in Desk too long, its request goes to its terminal's own dialog,
/// where her allow can't reach it (#413, 27 Dec): she is told what clears
/// it, and that does.
#[tokio::test(flavor = "multi_thread")]
async fn one_that_went_to_its_terminal_is_refused_with_what_clears_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let (_asked, a) = b.left_asking().await;
        assert!(b.d.release_dialog(b.session, a));
        let out = b.allow(a, json!([])).await;
        assert_ne!(out["status"], "ok", "{out}");
        assert!(out.to_string().contains("interrupt its session"), "{out}");
        assert!(b.still_waits(a));
        eventually("cleared by her interrupt", async || {
            b.take(true).await;
            b.post(
                "crew.interrupt",
                json!({"session_id": b.session, "reason": "To ask again."}),
            )
            .await;
            (!b.still_waits(a)).then_some(())
        })
        .await;
    })
    .await;
}

/// Her home's model failing on it: she is told it failed, and how, while it
/// still waits, and can allow it herself before it is decided again.
#[tokio::test(flavor = "multi_thread")]
async fn she_is_told_her_decision_call_failed_and_why_while_the_request_waits() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let asked = ask(&b.url, &b.merge());
        let a = pending(&b.d, b.session, &b.merge()).await;
        for _ in 0..2 {
            let given = b.handed().await;
            b.post(
                DECIDED,
                json!({"decideId": given["decideId"], "error": "its model failed",
                       "code": "model_failed", "heldJobs": []}),
            )
            .await;
        }
        let left = b.left(a).await;
        assert_eq!(left["kind"], "slow", "{left}");
        assert!(
            left["of"]["failed"]
                .as_str()
                .unwrap()
                .contains("its model failed"),
            "{left}"
        );
        assert!(b.still_waits(a));
        let out = b.allow(a, json!([])).await;
        assert_eq!(out["status"], "ok", "{out}");
        assert_eq!(behavior(&answered(asked).await), "allow");
    })
    .await;
}

/// Beside the merge of another pull request, her session's own green merge
/// is no conflict (VEL-16's #413, 27 Dec, others queued to merge). Beside
/// anything else it stays the person's, as does one that isn't its own,
/// isn't pinned, does more than merge, or whose checks can't be read.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_beside_another_pull_requests_is_no_conflict_and_beside_anything_else_is() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let web = b.base.join("web");
        let other = uuid::Uuid::new_v4();
        let merge = b.merge();
        let asked = ask(&b.url, &merge);
        pending(&b.d, b.session, &merge).await;
        let request = b.d.view(b.session).unwrap().pending.unwrap();
        let given = b.handed().await;
        b.decided(
            &given["decideId"],
            "ALLOW: its checks passed",
            Some(json!([])),
        )
        .await;
        assert_eq!(behavior(&answered(asked).await), "allow");
        let to_run = |command: &str| {
            let mut p = request.clone();
            p.detail = command.into();
            p.request.as_mut().unwrap().input["command"] = json!(command);
            p
        };
        let conflict = async |command: &str, jobs: &[Value]| {
            let jobs: Vec<workforce_desk::assignment::Assignment> =
                serde_json::from_value(json!(jobs)).unwrap();
            b.crew
                .request_conflict(SARAH, b.session, &to_run(command), Some(&jobs))
                .await
        };
        let another = held(other, Some("acme/web/merge/8"));
        assert_eq!(conflict(&merge, std::slice::from_ref(&another)).await, None);

        for key in [
            Some("acme/web/merge/7"),
            Some("acme/web/merge/next"),
            Some("acme/web/release/4"),
            Some("acme/web/deploy/4"),
            Some("acme/web/migration/4"),
            Some("acme/web/publish/4"),
            Some("acme/web/dispatch/4"),
            Some("acme/web/rollback/4"),
            Some("unreadable"),
            None,
        ] {
            let said = conflict(&merge, &[another.clone(), held(other, key)]).await;
            assert!(
                said.as_ref().is_some_and(|w| w.contains("run it twice")),
                "{key:?}: {said:?}"
            );
        }

        let beside = std::slice::from_ref(&another);
        let because = async |command: &str, jobs: &[Value], why: &str| {
            let said = conflict(command, jobs).await;
            assert!(
                said.as_ref().is_some_and(|w| w.contains(why)),
                "{command}: {why}: {said:?}"
            );
        };
        because("gh pr merge 7 --squash", beside, "isn't pinned").await;
        because(
            &format!("{merge} && gh workflow run release.yml"),
            beside,
            "nothing else",
        )
        .await;
        checks_say(&b.base, &b.head, "completed", r#""failure""#);
        because(&merge, beside, "Checks failed").await;
        checks_say(&b.base, &b.head, "in_progress", "null");
        because(&merge, beside, "still running").await;
        std::fs::remove_file(
            b.base
                .join("github")
                .join(format!("repos_acme_web_commits_{}_status", b.head)),
        )
        .unwrap();
        because(&merge, beside, "couldn't read the checks").await;
        checks_say(&b.base, &b.head, "completed", r#""success""#);

        // Its folder on another commit: its own only by the job it was
        // given, never by a `cd` to a folder that has it checked out.
        git(&web, &["commit", "-q", "--allow-empty", "-m", "More"]);
        because(&merge, beside, "this session's own").await;
        let theirs = b.base.join("web-theirs");
        git(
            &web,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "theirs",
                &theirs.to_string_lossy(),
                &b.head,
            ],
        );
        because(
            &format!("cd {} && {merge}", theirs.display()),
            beside,
            "this session's own",
        )
        .await;
        let given = held(b.session, Some("acme/web/merge/7"));
        let jobs = [another.clone(), given];
        assert_eq!(conflict(&merge, &jobs).await, None);
        let wrong = held(b.session, Some("acme/web/merge/9"));
        because(&merge, &[another.clone(), wrong], "this session's own").await;

        // No list said is never no conflict.
        let said = b
            .crew
            .request_conflict(SARAH, b.session, &to_run(&merge), None)
            .await;
        assert!(said.is_some_and(|w| w.contains("didn't say which jobs")));

        // As her home answers it, both merges among its jobs.
        let asked = ask(&b.url, &merge);
        pending(&b.d, b.session, &merge).await;
        let given = b.handed().await;
        b.decided(
            &given["decideId"],
            "ALLOW: its checks passed",
            Some(json!(jobs)),
        )
        .await;
        assert_eq!(behavior(&answered(asked).await), "allow");

        // And as she allows it herself with no call waiting: told why not
        // without its job, done with it.
        let (asked, a) = b.left_asking().await;
        let out = b.allow(a, json!([another])).await;
        assert_ne!(out["status"], "ok", "{out}");
        assert!(out.to_string().contains("give it the job"), "{out}");
        assert!(b.still_waits(a) && !asked.is_finished());
        let out = b.allow(a, json!(jobs)).await;
        assert_eq!(out["status"], "ok", "{out}");
        assert_eq!(behavior(&answered(asked).await), "allow");
    })
    .await;
}
