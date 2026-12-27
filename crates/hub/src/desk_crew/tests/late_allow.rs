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
//! - All of it from `crew.decide` in her own conversation at home, through
//!   the relay, to devbox: two hubs, nothing said for either.

use workforce_desk::crew::By;
use workforce_desk::grant::BossRef;
use workforce_desk::hold_store::{Hold, Until};
use workforce_desk::model::Decision;

use super::super::relayed_decide::{DECIDED, TAKE};
use super::super::served::{ServedCall, ServedStatus};
use super::decides_at_once::behavior;
use super::relayed_decide::{ask, counted, grant, pending, post, relayed, waits_on_person, SARAH};
use super::served::native;
use super::ships::{checks_say, head_of, pull_request};
use super::*;

/// devbox, Sarah's session on `acme/web`'s #7 running there.
struct Devbox {
    /// The agent whose sessions it runs: `sarah`, or a home's own `desk`.
    agent: &'static str,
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

/// devbox's grant for `agent`, at `level`.
fn granted(agent: &str, revision: i64, level: &str, folder: &Path) -> Value {
    let mut g = grant(revision, level, folder);
    g["boss"] = json!(format!("local:{agent}"));
    g
}

impl Devbox {
    async fn start(dir: &Path, pool: workforce_postgres::PostgresPool) -> Self {
        Self::of("sarah", dir, pool).await
    }

    /// [`Self::start`], its session one that `agent` runs.
    async fn of(agent: &'static str, dir: &Path, pool: workforce_postgres::PostgresPool) -> Self {
        let party = format!("home/{agent}");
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
        let grants = "/api/desk/grants/acme";
        let (code, out) = native(&d, "PUT", grants, granted(agent, 1, "act", &web)).await;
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
                        agent: agent.into(),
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
        let (code, out) = native(&d, "PUT", grants, granted(agent, 2, "full", &web)).await;
        assert_eq!(code, StatusCode::OK, "{out}");
        crew.read_spent_today(&crew.overseers()).await;
        let session = eventually("Sarah's session", async || {
            d.charges()
                .into_iter()
                .find(|c| c.boss == party)
                .map(|c| c.session)
        })
        .await;
        let url = hook_url(&base, session).await;
        checks_say(&base, &head, "completed", r#""success""#);
        let b = Self {
            agent,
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
        assert!(b.d.boss_unbound(&party), "Act fully is in force");
        b
    }

    fn merge(&self) -> String {
        format!("gh pr merge 7 --squash --match-head-commit {}", self.head)
    }

    /// Sarah's call, with her switches as her home sends them.
    async fn post(&self, tool: &str, input: Value) -> Value {
        let mut call = relayed(tool, input, &format!("local:{}", self.agent), "full");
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
        // One that doesn't say the jobs is refused, never said to be taken,
        // and uses up nothing: the call still waits, for the next.
        let out = b.allow(a, Value::Null).await;
        assert_eq!(out["status"], "refused", "{out}");
        assert!(out.to_string().contains("didn't say which jobs"), "{out}");
        assert!(b.still_waits(a) && !asked.is_finished());
        assert!(b.d.view(b.session).unwrap().waits_on_you.is_none());
        let out = b.allow(a, json!([])).await;
        assert_eq!(out["status"], "ok", "{out}");
        assert!(out.to_string().contains("Taken as your decision"), "{out}");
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
        // One that still runs.
        checks_say(&b.base, &b.head, "in_progress", "null");
        refused("Not allowed", json!([])).await;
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

        // Two at once: one is done, the other told so.
        b.take(true).await;
        let (one, two) = tokio::join!(b.allow(a, json!([])), b.allow(a, json!([])));
        let done = [&one, &two].iter().filter(|o| o["status"] == "ok").count();
        assert_eq!(done, 1, "{one} {two}");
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
        b.left(a).await;
        assert!(b.d.release_dialog(b.session, a));
        // She is told, once more, that what she was told no longer does.
        let now = eventually("told only its terminal asks it", async || {
            b.take(true).await;
            b.notes
                .lock()
                .iter()
                .find(|n| n["of"]["terminal"] == true)
                .cloned()
        })
        .await;
        assert_eq!(now["of"]["approval"], json!(a));
        assert_eq!(now["of"]["told"], true, "the person was told it waits");
        // Expired while her allow was being done: past every check of it.
        let by = By::manager(SARAH, "Sarah", "Its checks passed.");
        let approve = super::super::actions::Action::Approve {
            session: b.session,
            approval: a,
        };
        let late = b.crew.perform(&approve, by).await.unwrap_err();
        assert!(late.contains("interrupt its session"), "{late}");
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

/// Act fully no longer in force for her: her allow of a merge is no way
/// round that, and the request stays as it was.
#[tokio::test(flavor = "multi_thread")]
async fn once_act_fully_lapses_her_allow_is_refused_and_the_request_waits() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let (asked, a) = b.left_asking().await;
        b.take(false).await;
        eventually("lapsed", async || (!b.d.boss_unbound(SARAH)).then_some(())).await;
        let out = b.allow(a, held_elsewhere()).await;
        assert_ne!(out["status"], "ok", "{out}");
        assert!(b.still_waits(a) && !asked.is_finished());
        b.d.decide(b.session, a, Decision::Deny, None).unwrap();
        answered(asked).await;
    })
    .await;
}

/// What Desk's native side does between a home and devbox: each call the
/// home queued is posted to devbox as it was made, and its answer brought
/// back. The home's own decisions ([`DECIDED`]) are kept back, so a call
/// waits for as long as the test has it wait.
struct Link {
    /// The decisions devbox handed the home, by their ids.
    handed: Arc<parking_lot::Mutex<Vec<Value>>>,
    /// The allows the home sent.
    allows: Arc<parking_lot::Mutex<Vec<Value>>>,
    /// A take said, and heard, that Act fully is in force.
    full: Arc<std::sync::atomic::AtomicBool>,
    poller: tokio::task::JoinHandle<()>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.poller.abort();
    }
}

impl Link {
    fn between(home: &Arc<CrewHub>, b: &Devbox) -> Self {
        let handed: Arc<parking_lot::Mutex<Vec<Value>>> = Arc::default();
        let allows: Arc<parking_lot::Mutex<Vec<Value>>> = Arc::default();
        let full: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let (home, app, token) = (Arc::clone(home), b.app.clone(), b.token.clone());
        let kept = (Arc::clone(&handed), Arc::clone(&allows), Arc::clone(&full));
        let poller = tokio::spawn(async move {
            loop {
                for c in home.relay_take(Duration::from_millis(100)).await {
                    if c.tool == DECIDED {
                        continue;
                    }
                    if c.tool == "crew.approve" {
                        kept.1.lock().push(c.input.clone());
                    }
                    let (home, app, token) = (Arc::clone(&home), app.clone(), token.clone());
                    let (handed, full) = (Arc::clone(&kept.0), Arc::clone(&kept.2));
                    tokio::spawn(async move {
                        let mut body = json!(c);
                        let o = body.as_object_mut().unwrap();
                        o.remove("machine");
                        o.remove("leftMs");
                        let out = post(&app, &token, body).await;
                        if c.tool == TAKE {
                            handed.lock().extend(
                                out["body"]["decisions"]
                                    .as_array()
                                    .cloned()
                                    .unwrap_or_default(),
                            );
                            if out["body"]["full"] == true {
                                full.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                        }
                        home.relay_answer(
                            c.id,
                            super::super::relay::RelayAnswer {
                                status: serde_json::from_value(out["status"].clone()).unwrap(),
                                body: out["body"].clone(),
                            },
                        );
                    });
                }
            }
        });
        Self {
            handed,
            allows,
            full,
            poller,
        }
    }

    /// The decision devbox handed the home for request `approval`.
    async fn decision(&self, approval: uuid::Uuid) -> Value {
        eventually("handed to its home", async || {
            self.handed
                .lock()
                .iter()
                .find(|d| d["asking"]["approval"] == json!(approval))
                .cloned()
        })
        .await
    }
}

/// From `crew.decide` in the boss's own conversation at home, through the
/// relay, to its session's merge on devbox, with a decision call waiting on
/// it and with none. What the allow carries is what the home itself sends.
#[tokio::test(flavor = "multi_thread")]
async fn crew_decide_at_home_allows_a_devbox_sessions_merge_with_a_call_waiting_and_without() {
    super::conversing::with_stores(|home_pool, store| async move {
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let (home_dir, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let b = Devbox::of("desk", dir.path(), pool).await;
            let (boss, _) = super::conversing_machines::acme_boss_running(
                home_dir.path(),
                home_pool,
                store,
                ("full", ""),
                b.session,
            )
            .await;
            let link = Link::between(&boss.crew, &b);
            boss.crew.read_spent_today(&boss.crew.overseers()).await;
            eventually("Act fully in force, by the home's own takes", async || {
                link.full
                    .load(std::sync::atomic::Ordering::SeqCst)
                    .then_some(())
            })
            .await;
            let session = format!("devbox/{}", b.session);
            let allow = async |approval: uuid::Uuid| {
                boss.call(
                    "crew.decide",
                    json!({"session_id": session, "approval_id": approval.to_string(),
                           "decision": "allow", "reason": "Its checks passed."}),
                )
                .await
            };

            // Its decision call waits: the allow is that call's answer.
            let asked = ask(&b.url, &b.merge());
            let a = pending(&b.d, b.session, &b.merge()).await;
            link.decision(a).await;
            let out = allow(a).await;
            assert!(out.is_ok(), "{out:?}");
            assert_eq!(link.allows.lock()[0]["held_jobs"], json!([]));
            assert_eq!(behavior(&answered(asked).await), "allow");

            // Its call left it to the person: none waits, and it is allowed.
            let left = async || {
                let asked = ask(&b.url, &b.merge());
                let a = pending(&b.d, b.session, &b.merge()).await;
                let d = link.decision(a).await;
                b.decided(&d["decideId"], "ASK: may it merge #7?", Some(json!([])))
                    .await;
                waits_on_person(&b.d, b.session).await;
                (asked, a)
            };
            let (asked, a) = left().await;
            let out = allow(a).await;
            assert!(out.is_ok(), "{out:?}");
            assert_eq!(behavior(&answered(asked).await), "allow");

            // Beside a release another of its sessions holds at home, kept
            // there as any order's is: refused, in words, and it waits.
            let mut job = workforce_desk::assignment::Assignment::new(
                "desk",
                uuid::Uuid::new_v4(),
                "Dispatch release 4 now.",
            );
            job.job_key = Some("acme/web/release/4".into());
            job.irreversible = true;
            job.claims = true;
            boss.d.store().assignment_reserve(&job, None).await.unwrap();
            let (asked, a) = left().await;
            let why = allow(a).await.unwrap_err();
            assert!(why.contains("run it twice"), "{why}");
            assert!(b.still_waits(a) && !asked.is_finished());
            b.d.decide(b.session, a, Decision::Deny, None).unwrap();
            answered(asked).await;

            // More jobs than the call carries: refused, never said to be
            // taken, and its decision call still waits for its answer.
            let more =
                super::relayed_decide::holding(&boss.d, "desk", 500, "Dispatch release 6 now.", 12)
                    .await;
            assert!(super::relayed_decide::too_many(&more));
            let asked = ask(&b.url, &b.merge());
            let a = pending(&b.d, b.session, &b.merge()).await;
            let d = link.decision(a).await;
            let why = allow(a).await.unwrap_err();
            assert!(why.contains("too many jobs"), "{why}");
            assert!(link
                .allows
                .lock()
                .last()
                .unwrap()
                .get("held_jobs")
                .is_none());
            assert!(b.still_waits(a) && !asked.is_finished());
            b.decided(&d["decideId"], "ALLOW: its checks passed", Some(json!([])))
                .await;
            assert_eq!(behavior(&answered(asked).await), "allow");
        })
        .await;
    })
    .await;
}
