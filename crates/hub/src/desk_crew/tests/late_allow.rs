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

use super::super::relayed_decide::{DECIDED, FRESH, TAKE};
use super::super::served::{ServedCall, ServedStatus};
use super::act_fully::git;
use super::decides_at_once::behavior;
use super::relayed_decide::{
    ask, counted, grant, pending, post, pre, relayed, waits_on_person, SARAH,
};
use super::served::native;
use super::ships::{checks_say, head_of, no_check_applies, pull_request};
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

    /// `command` asked, and left to the person by her home's ASK.
    async fn left_by_her_call(
        &self,
        command: &str,
    ) -> (tokio::task::JoinHandle<Value>, uuid::Uuid) {
        let asked = ask(&self.url, command);
        let a = eventually(command, async || {
            self.d.view(self.session).unwrap().pending.map(|p| p.id)
        })
        .await;
        let given = self.handed().await;
        self.decided(&given["decideId"], "ASK: may it merge #7?", Some(json!([])))
            .await;
        self.left(a).await;
        (asked, a)
    }

    /// Its merge as it was asked, and allowed: a request to compare others
    /// like it from ([`Self::conflict`]).
    async fn request(&self) -> workforce_desk::model::PendingApproval {
        let merge = self.merge();
        let asked = ask(&self.url, &merge);
        pending(&self.d, self.session, &merge).await;
        let request = self.d.view(self.session).unwrap().pending.unwrap();
        let given = self.handed().await;
        self.decided(
            &given["decideId"],
            "ALLOW: its checks passed",
            Some(json!([])),
        )
        .await;
        assert_eq!(behavior(&answered(asked).await), "allow");
        request
    }

    /// What `command`, asked as `request` was, conflicts with (R5), her
    /// home's sessions holding `jobs`.
    async fn conflict(
        &self,
        request: &workforce_desk::model::PendingApproval,
        command: &str,
        jobs: &[Value],
    ) -> Option<String> {
        let mut p = request.clone();
        p.detail = command.into();
        p.request.as_mut().unwrap().input["command"] = json!(command);
        let jobs: Vec<workforce_desk::assignment::Assignment> =
            serde_json::from_value(json!(jobs)).unwrap();
        self.crew
            .request_conflict(SARAH, self.session, &p, Some(&jobs))
            .await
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

/// A job that can't be undone, `key` its own, held by `session`: a merge's
/// order asks for that merge alone.
fn held(session: uuid::Uuid, key: Option<&str>) -> Value {
    let text = match key.and_then(|k| k.split_once("/merge/")) {
        Some((_, n)) => format!("Merge #{n} now."),
        None => format!("Do {} now.", key.unwrap_or("release 4")),
    };
    ordered(session, key, &text)
}

/// [`held`], its order saying `text`.
fn ordered(session: uuid::Uuid, key: Option<&str>, text: &str) -> Value {
    json!(order(session, key, text).compared())
}

fn order(
    session: uuid::Uuid,
    key: Option<&str>,
    text: &str,
) -> workforce_desk::assignment::Assignment {
    let mut a = workforce_desk::assignment::Assignment::new("desk", session, text);
    a.job_key = key.map(str::to_string);
    a.job = key.map(str::to_string);
    a.irreversible = true;
    a.claims = true;
    a.state = workforce_desk::assignment::AssignmentState::Open;
    a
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
        // Only the wording: passed checks don't make it a plain ALLOW, as the
        // person may ask for more. No rule of theirs is kept here: her home
        // adds its own to what her call is given.
        let rule = "a rule of the person's asks for a review";
        assert!(prompt.contains(rule), "{prompt}");
        assert!(
            prompt.contains("a review you recorded on yours isn't known here"),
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

/// VEL-94: so is one Desk reads no target in (its URL, GitHub's REST merge),
/// as her rules are kept at home; a command that only mentions a merge is
/// allowed at once, as any other is.
#[tokio::test(flavor = "multi_thread")]
async fn a_devbox_sessions_green_merge_is_asked_of_its_home_however_it_is_written() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        std::fs::write(
            b.base.join("github/repos_acme_web_pulls_7"),
            json!({"number": 7, "state": "open", "head": {"sha": b.head}}).to_string(),
        )
        .unwrap();
        for merge in [
            "gh pr merge https://github.com/acme/web/pull/7 --squash",
            "gh api -X PUT repos/acme/web/pulls/7/merge",
        ] {
            let asked = ask(&b.url, merge);
            let given = tokio::select! {
                given = b.handed() => given,
                _ = async { while !asked.is_finished() { tokio::time::sleep(Duration::from_millis(20)).await } } => {
                    panic!("answered with its home never asked: {merge}")
                }
            };
            let prompt = given["prompt"].as_str().unwrap();
            assert!(prompt.contains("Desk's own facts of this merge"), "{prompt}");
            b.decided(
                &given["decideId"],
                "DENY: nobody looked at it\nINSTEAD: wait",
                Some(json!([])),
            )
            .await;
            assert_eq!(behavior(&answered(asked).await), "deny", "{merge}");
        }
        let commit = "git commit -m 'Fix the gh pr merge gate'";
        assert_eq!(behavior(&answered(ask(&b.url, commit)).await), "allow");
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

/// Sarah's late allow of #7's merge, asked while its checks passed, once
/// they say `status` and `conclusion`: refused however the merge is written
/// or wherever it runs, and done once they pass again.
async fn late_allow_reads_the_checks_again(status: &str, conclusion: &str) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        // So each is asked of her, not allowed as a plain request is.
        super::decides_at_once::directed(&b.d).await;
        // None is pinned to a commit: GitHub says #7's head, without which
        // its checks couldn't be read at all.
        std::fs::write(
            b.base.join("github/repos_acme_web_pulls_7"),
            json!({"head": {"sha": b.head}}).to_string(),
        )
        .unwrap();
        let web = b.base.join("web");
        let mut allowed = Vec::new();
        for command in [
            format!("cd {} && gh pr merge 7 --squash", web.display()),
            "gh pr merge 7 --squash | tail -3".to_string(),
            "GH_TOKEN=x gh pr merge 7 --squash".to_string(),
            "cd ~/web && gh pr merge 7 --squash".to_string(),
            // From a detached HEAD.
            format!(
                "cd {} && gh pr merge 7 --squash",
                b.base.join("web-review").display()
            ),
        ] {
            checks_say(&b.base, &b.head, "completed", r#""success""#);
            let asked = ask(&b.url, &command);
            let a = eventually(&command, async || {
                b.d.view(b.session).unwrap().pending.map(|p| p.id)
            })
            .await;
            let given = b.handed().await;
            b.decided(&given["decideId"], "ASK: may it merge #7?", Some(json!([])))
                .await;
            b.left(a).await;

            checks_say(&b.base, &b.head, status, conclusion);
            let out = b.allow(a, json!([])).await;
            assert!(
                !out.to_string().contains("Taken as your decision"),
                "{command}: no call waits on it: {out}"
            );
            if out["status"] == "ok" {
                allowed.push(command);
                answered(asked).await;
                continue;
            }
            assert!(
                out.to_string()
                    .contains(workforce_desk::plan::MERGE_INSTEAD),
                "{command}: refused by its checks: {out}"
            );
            assert!(b.still_waits(a) && !asked.is_finished(), "{command}");
            checks_say(&b.base, &b.head, "completed", r#""success""#);
            let out = b.allow(a, json!([])).await;
            assert_eq!(out["status"], "ok", "{command}: {out}");
            assert_eq!(behavior(&answered(asked).await), "allow", "{command}");
        }
        assert_eq!(allowed, Vec::<String>::new(), "allowed at {status}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_allow_of_a_compound_merge_is_refused_once_a_check_failed() {
    late_allow_reads_the_checks_again("completed", r#""failure""#).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_allow_of_a_compound_merge_is_refused_while_a_check_runs() {
    late_allow_reads_the_checks_again("in_progress", "null").await;
}

/// A merge Desk can't tell the pull request of isn't hers to allow late,
/// whatever its checks say: it waits, and she is told how it is to be asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_allow_of_a_merge_desk_cant_tell_is_refused() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        super::decides_at_once::directed(&b.d).await;
        checks_say(&b.base, &b.head, "completed", r#""failure""#);
        let mut allowed = Vec::new();
        for command in [
            "N=7; gh pr merge $N --squash",
            "gh pr merge 7 --squash --body \"$(date)\"",
            "(gh pr merge 7 --squash)",
            "gh pr merge 7 --squash &",
            "gh pr merge 7 --squash --body-file - <<E\nok\nE",
            "if true; then gh pr merge 7 --squash; fi",
            "gh api -X PUT 'repos/acme/web/pulls/7/merge?merge_method=squash'",
            "gh api graphql -f query='mutation { enqueuePullRequest(input: {}) { clientMutationId } }'",
            "gh api graphql -F query=@merge.graphql",
            "gh api graphql --input merge.json",
            "gh api graphql -f query=\"$(cat merge.graphql)\"",
        ] {
            let (asked, a) = b.left_by_her_call(command).await;
            let out = b.allow(a, json!([])).await;
            if out["status"] == "ok" {
                allowed.push(command);
                answered(asked).await;
                continue;
            }
            assert!(
                out.to_string().contains("which pull request it merges"),
                "{command}: {out}"
            );
            assert!(b.still_waits(a) && !asked.is_finished(), "{command}");
            b.d.decide(b.session, a, Decision::Deny, None).unwrap();
            answered(asked).await;
        }
        assert_eq!(allowed, Vec::<&str>::new());
    })
    .await;
}

/// A merge whose checks Desk can't read isn't hers to allow: late, it waits,
/// and she is told they couldn't be read and to try again, which does once
/// they can; by her decision call or in a turn of hers, its session is told.
#[tokio::test(flavor = "multi_thread")]
async fn an_allow_of_a_merge_whose_checks_cant_be_read_is_refused() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        super::decides_at_once::directed(&b.d).await;
        let passed = || checks_say(&b.base, &b.head, "completed", r#""success""#);
        let github = b.base.join("github");
        let unread = |what: &str| {
            std::fs::remove_file(github.join(format!("repos_acme_web_commits_{}_{what}", b.head)))
                .unwrap()
        };
        let refused = |out: &Value| {
            let said = out.to_string();
            said.contains("Desk couldn't read") && said.contains("try again in a minute")
        };
        let mut allowed = Vec::new();
        for what in ["check-runs?per_page=100", "status"] {
            passed();
            let (asked, a) = b.left_by_her_call(&b.merge()).await;
            unread(what);
            let out = b.allow(a, json!([])).await;
            if out["status"] == "ok" {
                allowed.push(format!("late, no {what}"));
                answered(asked).await;
                continue;
            }
            assert!(refused(&out), "{what}: {out}");
            assert!(b.still_waits(a) && !asked.is_finished(), "{what}");
            passed();
            let out = b.allow(a, json!([])).await;
            assert_eq!(out["status"], "ok", "{what}: {out}");
            assert_eq!(behavior(&answered(asked).await), "allow", "{what}");
        }

        // Not pinned: GitHub doesn't say its head.
        let (asked, a) = b.left_by_her_call("gh pr merge 7 --squash | tail -3").await;
        let out = b.allow(a, json!([])).await;
        if out["status"] == "ok" {
            allowed.push("late, no head".into());
        } else {
            assert!(refused(&out), "{out}");
            assert!(b.still_waits(a) && !asked.is_finished());
            b.d.decide(b.session, a, Decision::Deny, None).unwrap();
        }
        answered(asked).await;

        for in_turn in [false, true] {
            passed();
            let asked = ask(&b.url, &b.merge());
            let a = pending(&b.d, b.session, &b.merge()).await;
            let given = b.handed().await;
            unread("status");
            if in_turn {
                let out = b.allow(a, json!([])).await;
                assert_eq!(out["status"], "ok", "{out}");
            } else {
                let id = &given["decideId"];
                b.decided(id, "ALLOW: its checks passed", Some(json!([])))
                    .await;
            }
            let out = answered(asked).await;
            if behavior(&out) == "allow" {
                allowed.push(format!("answered, in turn {in_turn}"));
                continue;
            }
            assert_eq!(behavior(&out), "deny", "{out}");
            assert!(refused(&out), "{out}");
            assert!(
                out.to_string().contains(workforce_desk::plan::MERGE_AGAIN),
                "its session is told when it may merge, whole: {out}"
            );
        }
        assert_eq!(allowed, Vec::<String>::new());
    })
    .await;
}

/// DW-1222: a merge no check applies to is her home's to decide, told so,
/// and her allow of it runs, by her decision call or late; one Desk can no
/// longer tell that of doesn't, either way.
#[tokio::test(flavor = "multi_thread")]
async fn an_allow_of_a_merge_no_check_applies_to_runs_only_while_desk_can_tell() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let none = || no_check_applies(&b.base, &b.head);
        let untold = || {
            std::fs::remove_file(b.base.join("github/repos_acme_web_branches_main")).unwrap();
        };
        let cant_tell = "Desk can't tell whether any applies";

        for told in [true, false] {
            none();
            let asked = ask(&b.url, &b.merge());
            pending(&b.d, b.session, &b.merge()).await;
            let given = b.handed().await;
            let prompt = given["prompt"].as_str().unwrap();
            assert!(
                prompt.contains("no check applies to what acme/web#7 changes")
                    && !prompt.contains(workforce_desk::plan::MERGE_CHECKED),
                "{prompt}"
            );
            if !told {
                untold();
            }
            let id = &given["decideId"];
            b.decided(id, "ALLOW: only a runbook", Some(json!([])))
                .await;
            let out = answered(asked).await;
            match told {
                true => assert_eq!(behavior(&out), "allow", "{out}"),
                false => {
                    assert_eq!(behavior(&out), "deny", "{out}");
                    assert!(out.to_string().contains(cant_tell), "{out}");
                }
            }
        }

        none();
        let (asked, a) = b.left_asking().await;
        untold();
        let out = b.allow(a, json!([])).await;
        assert_ne!(out["status"], "ok", "{out}");
        assert!(out.to_string().contains(cant_tell), "{out}");
        assert!(b.still_waits(a) && !asked.is_finished());
        none();
        let out = b.allow(a, json!([])).await;
        assert_eq!(out["status"], "ok", "{out}");
        assert_eq!(behavior(&answered(asked).await), "allow");
    })
    .await;
}

/// A merge that isn't written out goes back to its session at once, told
/// how to write it, and is never left to the person by that; late, her
/// boss is told to hand it back. One that is, is allowed, whatever its body
/// says.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_not_written_out_goes_back_to_its_session_told_how() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        super::decides_at_once::directed(&b.d).await;
        checks_say(&b.base, &b.head, "completed", r#""success""#);
        let merge = b.merge();
        let mut allowed = Vec::new();
        let others = [
            format!("{merge} --auto"),
            format!("{merge} --admin"),
            format!("{merge} --body {{x,--auto}}"),
            format!(
                "SHA={}; gh pr merge 7 --squash --match-head-commit \"$SHA\"",
                b.head
            ),
        ];
        for command in &others {
            let asked = ask(&b.url, command);
            let a = eventually(command, async || {
                b.d.view(b.session).unwrap().pending.map(|p| p.id)
            })
            .await;
            let given = b.handed().await;
            let id = &given["decideId"];
            b.decided(id, "ALLOW: its checks passed", Some(json!([])))
                .await;
            let out = answered(asked).await;
            if behavior(&out) == "allow" {
                allowed.push(format!("answered: {command}"));
                continue;
            }
            assert_eq!(behavior(&out), "deny", "{command}: {out}");
            assert!(out.to_string().contains("written out"), "{command}: {out}");
            b.take(true).await;
            assert!(
                !b.notes
                    .lock()
                    .iter()
                    .any(|n| n["of"]["approval"] == json!(a)),
                "{command}: left to the person"
            );
        }
        for command in &others {
            let (asked, a) = b.left_by_her_call(command).await;
            let out = b.allow(a, json!([])).await;
            if out["status"] == "ok" {
                allowed.push(format!("late: {command}"));
                answered(asked).await;
                continue;
            }
            let said = out.to_string();
            assert!(
                said.contains("written out") && said.contains("Deny the request"),
                "{command}: {out}"
            );
            let back = json!({"session_id": b.session, "approval_id": a,
                              "reason": "Run it again with each value written out."});
            let out = b.post("crew.deny", back).await;
            assert_eq!(out["status"], "ok", "{command}: {out}");
            let out = answered(asked).await;
            assert_eq!(behavior(&out), "deny", "{command}: {out}");
            assert!(out.to_string().contains("written out"), "{command}: {out}");
        }
        assert_eq!(allowed, Vec::<String>::new());

        for command in [
            merge.clone(),
            format!("{merge} --delete-branch"),
            format!("{merge} --body \"Merged without --auto, {{by, hand}}\""),
        ] {
            let asked = ask(&b.url, &command);
            pending(&b.d, b.session, &command).await;
            let given = b.handed().await;
            let id = &given["decideId"];
            b.decided(id, "ALLOW: its checks passed", Some(json!([])))
                .await;
            assert_eq!(behavior(&answered(asked).await), "allow", "{command}");
        }
    })
    .await;
}

/// A merge Desk can't tell, allowed by her decision call: refused, and its
/// session is told how to ask it and, whole, when it may merge at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_merge_desk_cant_tell_isnt_told_just_to_merge() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        super::decides_at_once::directed(&b.d).await;
        checks_say(&b.base, &b.head, "completed", r#""success""#);
        let asked = ask(&b.url, "N=7; gh pr merge $N --squash");
        let given = b.handed().await;
        b.decided(
            &given["decideId"],
            "ALLOW: its checks passed",
            Some(json!([])),
        )
        .await;
        let out = answered(asked).await;
        assert_eq!(behavior(&out), "deny", "{out}");
        assert!(
            out.to_string()
                .contains(workforce_desk::plan::MERGE_PLAINLY),
            "{out}"
        );
    })
    .await;
}

/// The checks Desk would read are another pull request's than the one the
/// merge runs on, or another head's (a push before it), or can't be read as
/// it names it: refused, though `origin`'s #7 has passed. Named by its
/// repository, it is hers to allow.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_allow_of_a_merge_in_a_repository_desk_cant_tell_is_refused() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        super::decides_at_once::directed(&b.d).await;
        std::fs::write(
            b.base.join("github/repos_acme_web_pulls_7"),
            json!({"head": {"sha": b.head}}).to_string(),
        )
        .unwrap();
        let web = b.base.join("web");
        let upstream = ["remote", "add", "upstream", "git@github.com:o/other.git"];
        let default = ["config", "remote.origin.gh-resolved", "o/other"];
        let mut allowed = Vec::new();
        for (command, set, unset) in [
            ("GH_REPO=o/other gh pr merge 7 --squash", None, None),
            ("git push && gh pr merge 7 --squash", None, None),
            (
                "gh api -X PUT 'repos/{owner}/{repo}/pulls/7/merge'",
                None,
                None,
            ),
            ("gh api -X PUT repos/:owner/:repo/pulls/7/merge", None, None),
            (
                "gh api -X PUT https://api.github.com/repos/acme/web/pulls/7/merge",
                None,
                None,
            ),
            (
                "gh pr merge 7 --squash",
                Some(&upstream[..]),
                Some(&["remote", "remove", "upstream"][..]),
            ),
            (
                "gh pr merge 7 --squash",
                Some(&default[..]),
                Some(&["config", "--unset", "remote.origin.gh-resolved"][..]),
            ),
        ] {
            // As it is asked: its remotes may be changed since.
            let (asked, a) = b.left_by_her_call(command).await;
            if let Some(set) = set {
                super::act_fully::git(&web, set);
            }
            let out = b.allow(a, json!([])).await;
            if let Some(unset) = unset {
                super::act_fully::git(&web, unset);
            }
            if out["status"] == "ok" {
                allowed.push((command, set));
                answered(asked).await;
                continue;
            }
            assert!(
                out.to_string().contains("which pull request it merges"),
                "{command}: {out}"
            );
            assert!(b.still_waits(a) && !asked.is_finished(), "{command}");
            b.d.decide(b.session, a, Decision::Deny, None).unwrap();
            answered(asked).await;
        }
        assert_eq!(allowed, Vec::new());

        super::act_fully::git(&web, &upstream);
        let (asked, a) = b
            .left_by_her_call("gh pr merge 7 --squash -R acme/web")
            .await;
        let out = b.allow(a, json!([])).await;
        assert_eq!(out["status"], "ok", "{out}");
        assert_eq!(behavior(&answered(asked).await), "allow");
    })
    .await;
}

/// Her allow, by her decision call or in a turn of hers while it waits, is
/// done only while the merge's checks still pass: read again as it is done.
#[tokio::test(flavor = "multi_thread")]
async fn an_answered_call_reads_a_merges_checks_again_before_it_is_done() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        super::decides_at_once::directed(&b.d).await;
        let mut allowed = Vec::new();
        for command in [b.merge(), format!("{} | tail -3", b.merge())] {
            for in_turn in [false, true] {
                for (status, conclusion) in [("completed", r#""failure""#), ("in_progress", "null")]
                {
                    checks_say(&b.base, &b.head, "completed", r#""success""#);
                    let asked = ask(&b.url, &command);
                    let a = eventually(&command, async || {
                        b.d.view(b.session).unwrap().pending.map(|p| p.id)
                    })
                    .await;
                    let given = b.handed().await;
                    checks_say(&b.base, &b.head, status, conclusion);
                    if in_turn {
                        let out = b.allow(a, json!([])).await;
                        assert_eq!(out["status"], "ok", "{out}");
                        // She is told who hears of it when it is denied.
                        let said = out["body"]["said"].as_str().unwrap_or_default();
                        assert!(
                            said.contains(
                                "only its session is told why: neither you nor the person is"
                            ),
                            "{out}"
                        );
                    } else {
                        let id = &given["decideId"];
                        b.decided(id, "ALLOW: its checks passed", Some(json!([])))
                            .await;
                    }
                    let out = answered(asked).await;
                    if behavior(&out) == "allow" {
                        allowed.push(format!("{command} ({status}, in turn {in_turn})"));
                        continue;
                    }
                    assert_eq!(behavior(&out), "deny", "{command}: {out}");
                    assert!(
                        out.to_string()
                            .contains(workforce_desk::plan::MERGE_INSTEAD),
                        "{command}: {out}"
                    );
                }
            }
        }
        assert_eq!(allowed, Vec::<String>::new());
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
        assert_eq!(now["of"]["told"], false, "the person is told so too");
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
        let request = b.request().await;
        let conflict =
            async |command: &str, jobs: &[Value]| b.conflict(&request, command, jobs).await;
        let another = held(other, Some("acme/web/merge/8"));
        assert_eq!(conflict(&merge, std::slice::from_ref(&another)).await, None);
        // As #348 was asked, and as her home answers it: that other merge
        // still held open there.
        let named = format!(
            "gh pr merge 7 --repo acme/web --merge --match-head-commit {}",
            b.head
        );
        assert_eq!(conflict(&named, std::slice::from_ref(&another)).await, None);
        let asked = ask(&b.url, &named);
        pending(&b.d, b.session, &named).await;
        let given = b.handed().await;
        b.decided(
            &given["decideId"],
            "ALLOW: its checks passed",
            Some(json!([another])),
        )
        .await;
        assert_eq!(behavior(&answered(asked).await), "allow");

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
            .request_conflict(SARAH, b.session, &request, None)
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

/// The other job let by is an order for its merge and no more: whatever its
/// key says, one that asks for anything else that can't be undone, or
/// whose home doesn't say, is a conflict. Its whole text is read, at home,
/// though little of it is sent, and of one held here too.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_beside_an_order_for_more_than_another_merge_stays_the_persons() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let request = b.request().await;
        let merge = b.merge();
        let other = uuid::Uuid::new_v4();
        let eight = Some("acme/web/merge/8");
        let watch = "Watch it through. ".repeat(400);

        let whole = format!("Merge #8. {watch}");
        let alone = ordered(other, eight, &whole);
        assert_eq!(
            b.conflict(&request, &merge, std::slice::from_ref(&alone))
                .await,
            None
        );

        // As a boss keys one it calls r4, or v4: a merge keyed 4.
        let four = |key: &str| {
            let job = workforce_desk::assignment::Job::new("merge", "acme/web", key).unwrap();
            assert_eq!(job.as_key(), "acme/web/merge/4", "{key}");
            job.as_key()
        };
        let (r4, v4) = (four("r4"), four("v4"));
        let mut let_by = Vec::new();
        for (key, text) in [
            (eight, "Merge #8, then dispatch release 4.".to_string()),
            (eight, format!("Merge #8. {watch} Then dispatch release 4.")),
            // Moved to it with `replaces`, the key inherited.
            (eight, "Dispatch release 4 now.".into()),
            (eight, "Merge #9 now.".into()),
            (eight, "Merge #8 and #9.".into()),
            (eight, "Ticket VEL-9 is yours to work on.".into()),
            (Some(r4.as_str()), "Merge r4 now.".into()),
            (Some(v4.as_str()), "Merge v4 now.".into()),
            (Some(r4.as_str()), "Dispatch release 4 now.".into()),
        ] {
            let job = ordered(other, key, &text);
            if b.conflict(&request, &merge, &[job]).await.is_none() {
                let_by.push((key.unwrap().to_string(), text));
            }
        }
        // From a home that doesn't say, or says it of another.
        for says in [None, Some(9)] {
            let mut job = alone.clone();
            match says {
                None => drop(job.as_object_mut().unwrap().remove("mergesOnly")),
                Some(n) => job["mergesOnly"] = json!(n),
            }
            if b.conflict(&request, &merge, &[job]).await.is_none() {
                let_by.push(("home".into(), format!("{says:?}")));
            }
        }
        // Held on devbox itself: read there from its whole text.
        let keep = async |n: i64, text: &str| {
            let key = format!("acme/web/merge/{n}");
            let mut a = order(uuid::Uuid::new_v4(), Some(&key), text);
            a.boss = "another".into();
            a.state = workforce_desk::assignment::AssignmentState::Sending;
            b.d.store().assignment_reserve(&a, None).await.unwrap();
        };
        keep(8, &whole).await;
        assert_eq!(b.conflict(&request, &merge, &[]).await, None);
        keep(9, &format!("Merge #9. {watch} Then dispatch release 4.")).await;
        if b.conflict(&request, &merge, &[]).await.is_none() {
            let_by.push(("here".into(), "more".into()));
        }
        assert_eq!(let_by, Vec::<(String, String)>::new());
    })
    .await;
}

/// The session's merge is let by only where Desk reads the checks of the
/// pull request `gh` merges, with nothing written beside it, and as its own
/// by the branch it has checked out, a merge it was given and no longer
/// waits for, or the one it was started for.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_beside_anothers_is_let_by_only_where_it_is_read_and_is_its_own() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let request = b.request().await;
        let merge = b.merge();
        let web = b.base.join("web");
        let another = held(uuid::Uuid::new_v4(), Some("acme/web/merge/8"));
        let beside = std::slice::from_ref(&another);
        let mut let_by = Vec::new();
        let mut because = async |what: &str, command: &str, jobs: &[Value], why: &str| match b
            .conflict(&request, command, jobs)
            .await
        {
            None => let_by.push(what.to_string()),
            Some(said) => assert!(said.contains(why), "{what}: {why}: {said}"),
        };

        // Where `gh` merges in another repository than the one read.
        let in_web = format!("{merge} --repo acme/web");
        git(
            &web,
            &["remote", "add", "upstream", "git@github.com:o/other.git"],
        );
        because("upstream", &merge, beside, "another repository").await;
        assert_eq!(b.conflict(&request, &in_web, beside).await, None);
        git(&web, &["remote", "remove", "upstream"]);
        let elsewhere = format!("{merge} --repo ghe.example/acme/web");
        because("another host", &elsewhere, beside, "isn't on GitHub.com").await;
        // Another repository's #7, its checks passed too: no merge beside
        // one in acme/web.
        for what in ["check-runs?per_page=100", "status"] {
            let at = |repo: &str| {
                b.base
                    .join("github")
                    .join(format!("repos_{repo}_commits_{}_{what}", b.head))
            };
            std::fs::copy(at("acme_web"), at("o_other")).unwrap();
        }
        let other = format!("{merge} --repo o/other");
        because("another repository", &other, beside, "run it twice").await;

        for redirect in ["> merged.txt", ">> ~/.zshrc", "2>&1", "< answers"] {
            let command = format!("{merge} {redirect}");
            because(redirect, &command, beside, "nothing else").await;
        }
        for more in ["--auto", "--admin", "--body {x,--auto}"] {
            let command = format!("{merge} {more}");
            because(more, &command, beside, "written out").await;
        }
        let short = format!(
            "gh pr merge 7 --squash --match-head-commit {}",
            &b.head[..7]
        );
        because("a short pin", &short, beside, "isn't pinned").await;

        // No branch checked out, though it is at that commit.
        git(&web, &["checkout", "-q", "--detach"]);
        because("detached", &merge, beside, "this session's own").await;
        git(&web, &["checkout", "-q", "dw-761"]);
        assert_eq!(b.conflict(&request, &merge, beside).await, None);

        // On another commit: its own by the merge it was given, not one
        // still held for its old holder.
        git(&web, &["commit", "-q", "--allow-empty", "-m", "More"]);
        let mut given = held(b.session, Some("acme/web/merge/7"));
        given["state"] = json!("held");
        let waits = [another.clone(), given.clone()];
        because("a held job", &merge, &waits, "this session's own").await;
        given["state"] = json!("open");
        let has = [another.clone(), given];
        assert_eq!(b.conflict(&request, &merge, &has).await, None);

        // Or by the pull request it was started for, and no other.
        let started = async |number: i64| {
            let pr = workforce_desk::plan::PrRef {
                owner: "acme".into(),
                repo: "web".into(),
                number,
            };
            b.d.store()
                .session_pull_link(b.session, SARAH, &pr)
                .await
                .unwrap();
        };
        started(9).await;
        because("started for #9", &merge, beside, "this session's own").await;
        started(7).await;
        assert_eq!(b.conflict(&request, &merge, beside).await, None);
        assert_eq!(let_by, Vec::<String>::new());
    })
    .await;
}

/// A question she leaves to the person, and a plan she approves, are no
/// request she could bring back to Desk: nothing tells her to interrupt the
/// session, which would close the dialog the person is about to answer, nor
/// tells the person a plan she approved waits on them.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_left_to_the_person_and_a_plan_she_approved_are_not_hers_to_clear() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        // A sweep tells Desk which sessions' dialogs their boss answers.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let raised = async |tool: &str, call: &str, input: Value, answer: &str| {
            let url = b.url.clone();
            let body = json!({"hook_event_name": "PreToolUse", "tool_name": tool,
                              "tool_use_id": call, "tool_input": input});
            let start = tokio::spawn(async move { hook(&url, body).await });
            let d = b.handed().await;
            b.decided(&d["decideId"], answer, Some(json!([]))).await;
            assert_eq!(
                answered(start).await,
                json!({}),
                "{tool}: its start goes on"
            );
            let p = b.d.view(b.session).unwrap().pending.expect("still shown");
            assert!(!p.answerable, "{p:?}");
            // A few sweeps look at it.
            for _ in 0..12 {
                b.take(true).await;
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            let notes = b.notes.lock().clone();
            assert!(
                !notes.iter().any(|n| n["of"]["approval"] == json!(p.id)
                    || n.to_string().contains("only its session's terminal")),
                "{tool}: {notes:?}"
            );
            let done = json!({"hook_event_name": "PostToolUse", "tool_name": tool,
                              "tool_use_id": call});
            hook(&b.url, done).await;
        };
        raised(
            "AskUserQuestion",
            "toolu_q",
            json!({"questions": [{"question": "Which customer first?", "header": "First",
                "multiSelect": false,
                "options": [{"label": "Acme", "description": "A."},
                            {"label": "Globex", "description": "G."}]}]}),
            "ASK: which customer gets the first invite?",
        )
        .await;
        raised(
            "ExitPlanMode",
            "toolu_p",
            json!({"plan": "# Plan: migrate on staging\n\n1. Write the migration."}),
            "APPROVE: staging goes first",
        )
        .await;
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
        // No job held anywhere: only the lapse refuses it.
        let out = b.allow(a, json!([])).await;
        assert_ne!(out["status"], "ok", "{out}");
        assert!(b.still_waits(a) && !asked.is_finished());
        b.d.decide(b.session, a, Decision::Deny, None).unwrap();
        answered(asked).await;
    })
    .await;
}

impl Devbox {
    /// Her home isn't heard from for longer than its word holds.
    async fn lapse(&self) {
        tokio::time::sleep(FRESH + Duration::from_millis(200)).await;
        assert!(!self.d.boss_unbound(SARAH), "its word lapsed");
    }

    /// Request `approval` waits to be asked of Sarah again, its decision
    /// call having failed `times`: not allowed, and not the person's.
    async fn asked_again(&self, approval: uuid::Uuid, times: u32) {
        eventually("to be asked again", async || {
            let failed = self.crew.undecided.lock().get(&approval).copied();
            (failed? == times).then_some(())
        })
        .await;
        // Past a sweep, which would leave it to the person.
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        assert!(self.still_waits(approval));
        assert!(!self.left_to_person(approval).await);
    }

    /// Whether `approval` was recorded as left to the person.
    async fn left_to_person(&self, approval: uuid::Uuid) -> bool {
        let since = chrono::DateTime::UNIX_EPOCH;
        let kept = self.d.store().decisions_since(SARAH, since, 50).await;
        let of = Some(approval.to_string());
        kept.unwrap().iter().any(|r| r.need_ref == of)
    }
}

/// Her home's word lapses while a request waits on it, and comes back: what
/// was decided meanwhile isn't done, by her call or in her turn, and the
/// request is asked of her again, never left to the person.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_whose_homes_word_lapsed_is_asked_of_its_boss_again_once_it_is_back() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let asked = ask(&b.url, &b.merge());
        let a = pending(&b.d, b.session, &b.merge()).await;
        let first = b.handed().await;

        // Her allow, in a turn of hers and then by her call, comes while
        // her home isn't heard from.
        b.lapse().await;
        let out = b.allow(a, json!([])).await;
        assert_eq!(out["status"], "refused", "{out}");
        assert!(out.to_string().contains("try again in a moment"), "{out}");
        b.decided(
            &first["decideId"],
            "ALLOW: its checks passed",
            Some(json!([])),
        )
        .await;
        b.asked_again(a, 0).await;
        assert!(!asked.is_finished(), "nothing was allowed");

        // Heard again: asked of her anew, and done as she decides it.
        let again = b.handed().await;
        assert_ne!(again["decideId"], first["decideId"]);
        assert_eq!(again["asking"]["approval"], json!(a), "{again}");
        b.decided(
            &again["decideId"],
            "ALLOW: its checks passed",
            Some(json!([])),
        )
        .await;
        assert_eq!(behavior(&answered(asked).await), "allow");
    })
    .await;
}

/// The same, but Act fully turned out to be off at home: once it says so,
/// the request is the person's.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_whose_homes_word_lapsed_is_the_persons_once_act_fully_is_off() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let asked = ask(&b.url, &b.merge());
        let a = pending(&b.d, b.session, &b.merge()).await;
        let given = b.handed().await;
        b.lapse().await;
        b.decided(
            &given["decideId"],
            "ALLOW: its checks passed",
            Some(json!([])),
        )
        .await;
        b.asked_again(a, 0).await;

        b.take(false).await;
        waits_on_person(&b.d, b.session).await;
        eventually("left to the person", async || {
            b.left_to_person(a).await.then_some(())
        })
        .await;
        assert!(b.still_waits(a) && !asked.is_finished());
        b.d.decide(b.session, a, Decision::Deny, None).unwrap();
        answered(asked).await;
    })
    .await;
}

/// Her home's word lapsing time after time uses up none of the tries a
/// request's failing decision calls have: one failure after five lapses is
/// tried again as a first one is.
#[tokio::test(flavor = "multi_thread")]
async fn lapses_of_her_homes_word_use_up_none_of_a_requests_tries() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let asked = ask(&b.url, &b.merge());
        let a = pending(&b.d, b.session, &b.merge()).await;
        for _ in 0..super::super::decide::RETRIES {
            b.handed().await;
            // Its word ends at once, on there but for a count.
            let unread = json!({"inForce": false, "why": "unconfirmed",
                                "sentAt": chrono::Utc::now().timestamp_millis()});
            b.post(TAKE, counted(unread)).await;
            b.asked_again(a, 0).await;
        }
        // Its model fails, both times it is asked in one round.
        for _ in 0..2 {
            let given = b.handed().await;
            b.post(
                DECIDED,
                json!({"decideId": given["decideId"], "error": "its model failed",
                       "code": "model_failed", "heldJobs": []}),
            )
            .await;
        }
        b.asked_again(a, 1).await;
        assert!(!asked.is_finished(), "not given up");
        let again = b.handed().await;
        b.decided(
            &again["decideId"],
            "ALLOW: its checks passed",
            Some(json!([])),
        )
        .await;
        assert_eq!(behavior(&answered(asked).await), "allow");
    })
    .await;
}

impl Devbox {
    /// What a call of its session's that isn't safe on its own is told, and
    /// how long that took: never run.
    async fn told(&self) -> (String, Duration) {
        let began = std::time::Instant::now();
        let said = hook(&self.url, pre("git -C /src/acme-api log")).await;
        let said = &said["hookSpecificOutput"];
        assert_eq!(said["permissionDecision"], "deny", "{said}");
        let why = said["permissionDecisionReason"].as_str().unwrap();
        (why.to_string(), began.elapsed())
    }

    /// Its hub restarted on the same store: nothing in memory is left.
    fn rebuilt(&mut self) {
        let state = Arc::clone(&self.crew.state);
        self.crew = CrewHub::start(state, self.d.clone(), FAST, CancellationToken::new());
        self.app =
            super::super::relay::routes(Arc::clone(&self.crew.state), Arc::clone(&self.crew));
    }
}

/// Her home said Act fully is off, and devbox's hub restarted since: its
/// sessions' calls still need the person, though her home, with nothing new
/// to say, says nothing.
#[tokio::test(flavor = "multi_thread")]
async fn act_fully_said_to_be_off_is_still_off_after_the_machines_hub_restarts() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut b = Devbox::start(dir.path(), pool).await;
        let off = json!({"inForce": false, "sentAt": chrono::Utc::now().timestamp_millis()});
        let out = b.post(TAKE, counted(off)).await;
        assert_eq!(out["body"]["offKept"], true, "{out}");
        assert!(b.told().await.0.contains("needs the person"));

        b.rebuilt();
        eventually("what her home last said, read back", async || {
            b.crew.heard_ago(SARAH, "acme").map(drop)
        })
        .await;
        let (why, took) = b.told().await;
        assert!(why.contains("needs the person"), "{why}");
        assert!(took < Duration::from_secs(3), "not waited for: {took:?}");

        // On again: that is forgotten, so a later restart doesn't say off.
        b.take(true).await;
        assert!(b.d.boss_unbound(SARAH));
        let kept = b.d.store().setting("relayed_off:home/sarah:acme").await;
        assert_eq!(kept.unwrap(), None);
    })
    .await;
}

/// Her home says Act fully is on, then off. Reading what devbox spent holds
/// the first up until the second was heard, too late to be its latest word:
/// Act fully stays off, until her home says it is on again.
#[tokio::test(flavor = "multi_thread")]
async fn a_take_held_up_while_off_was_heard_late_never_puts_act_fully_back() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let ledger = pool.clone();
        let b = Devbox::start(dir.path(), pool).await;
        b.lapse().await;

        let mut client = ledger.get().await.unwrap();
        let held = client.transaction().await.unwrap();
        held.batch_execute("LOCK TABLE ledger_billings_seen IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let sent = chrono::Utc::now().timestamp_millis();
        let on = counted(json!({"inForce": true, "sentAt": sent}));
        let mut call = relayed(TAKE, on, &format!("local:{}", b.agent), "full");
        call["act"] = grant(2, "full", &b.base)["act"].clone();
        let on = tokio::spawn({
            let (app, token) = (b.app.clone(), b.token.clone());
            async move { post(&app, &token, call).await }
        });
        // Sent just after it, and over 2.5 s on its way. It names no count,
        // so nothing is read for it.
        tokio::time::sleep(Duration::from_millis(2_600)).await;
        let off = json!({"inForce": false, "sentAt": sent + 1});
        let out = b.post(TAKE, off).await;
        assert_eq!(out["body"]["offKept"], true, "{out}");
        assert!(!on.is_finished(), "its spend is still being read");
        held.rollback().await.unwrap();

        let out = on.await.unwrap();
        assert_eq!(out["body"]["full"], false, "{out}");
        assert!(!b.d.boss_unbound(SARAH), "still off");
        assert!(b.told().await.0.contains("needs the person"));

        b.take(true).await;
        assert!(b.d.boss_unbound(SARAH), "on again");
    })
    .await;
}

/// Her home said off, on and off again, and devbox's hub restarted: that it
/// was on, come only now, waits for what was kept, which is the last off,
/// and doesn't put Act fully back.
#[tokio::test(flavor = "multi_thread")]
async fn a_take_sent_before_off_doesnt_count_after_the_machines_hub_restarts() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let kept = pool.clone();
        let mut b = Devbox::start(dir.path(), pool).await;
        b.lapse().await;
        let mut client = kept.get().await.unwrap();
        let sent = chrono::Utc::now().timestamp_millis();
        for sent in [sent - 200, sent] {
            let off = json!({"inForce": false, "sentAt": sent});
            let out = b.post(TAKE, counted(off)).await;
            assert_eq!(out["body"]["offKept"], true, "{out}");
        }

        // What was kept can't be read yet.
        let held = client.transaction().await.unwrap();
        held.batch_execute("LOCK TABLE settings IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        b.rebuilt();
        let on = counted(json!({"inForce": true, "sentAt": sent - 1}));
        let mut call = relayed(TAKE, on, &format!("local:{}", b.agent), "full");
        call["act"] = grant(2, "full", &b.base)["act"].clone();
        let on = tokio::spawn({
            let (app, token) = (b.app.clone(), b.token.clone());
            async move { post(&app, &token, call).await }
        });
        for _ in 0..15 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!b.crew.home_holds_full(SARAH, "acme"), "not judged yet");
        }
        held.rollback().await.unwrap();
        let out = on.await.unwrap();
        assert_eq!(out["body"]["full"], false, "{out}");
        assert!(!b.crew.home_holds_full(SARAH, "acme"), "still off");
        assert!(b.told().await.0.contains("needs the person"));
        let kept = b.d.store().setting("relayed_off:home/sarah:acme").await;
        assert!(kept.unwrap().is_some(), "still kept");

        b.take(true).await;
        assert!(b.d.boss_unbound(SARAH), "on again");
    })
    .await;
}

/// Devbox's hub restarted after her home said off, and can't read that back
/// at first: takes that say it is on, by a clock that is ahead, or that only
/// wait for a count leave nothing that outlasts it once it can.
#[tokio::test(flavor = "multi_thread")]
async fn off_that_cant_be_read_back_at_first_still_stands_once_it_can() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let kept = pool.clone();
        let mut b = Devbox::start(dir.path(), pool).await;
        let sent = chrono::Utc::now().timestamp_millis();
        let off = json!({"inForce": false, "sentAt": sent});
        let out = b.post(TAKE, counted(off)).await;
        assert_eq!(out["body"]["offKept"], true, "{out}");

        let client = kept.get().await.unwrap();
        let rename = async |from: &str, to: &str| {
            let sql = format!("ALTER TABLE {from} RENAME TO {to}");
            client.batch_execute(&sql).await.unwrap();
        };
        rename("settings", "settings_away").await;
        b.rebuilt();
        let now = || chrono::Utc::now().timestamp_millis();
        for word in [
            json!({"inForce": true, "sentAt": now() + 3_000}),
            json!({"inForce": false, "why": "unconfirmed", "sentAt": now()}),
        ] {
            let out = b.post(TAKE, counted(word)).await;
            assert_eq!(out["body"]["full"], false, "{out}");
        }
        rename("settings_away", "settings").await;

        eventually("what her home last said, read back", async || {
            b.crew.heard_ago(SARAH, "acme").map(drop)
        })
        .await;
        let (why, _) = b.told().await;
        assert!(why.contains("needs the person"), "{why}");
    })
    .await;
}

/// Her home's clock is ahead as it says off, and put right soon after: what
/// it sent before, by that clock, doesn't undo it, a take that only waits for
/// a count neither, whichever comes last and past a restart.
#[tokio::test(flavor = "multi_thread")]
async fn off_from_a_clock_ahead_stands_over_what_was_sent_before_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut b = Devbox::start(dir.path(), pool).await;
        let t0 = chrono::Utc::now().timestamp_millis();
        let until = async |ms: i64| {
            let left = t0 + ms - chrono::Utc::now().timestamp_millis();
            tokio::time::sleep(Duration::from_millis(left.max(0) as u64)).await;
        };
        // The later sent comes first.
        for ahead in [3_500, 1_800] {
            let off = json!({"inForce": false, "sentAt": t0 + ahead});
            let out = b.post(TAKE, counted(off)).await;
            assert_eq!(out["body"]["offKept"], true, "{out}");
        }
        // Sent after either off came, by this clock, so that it isn't passed
        // over as older than they are; and before the first, by its home's.
        // Not so far ahead that its clock counts as wrong.
        let sent = (chrono::Utc::now().timestamp_millis() + 900).min(t0 + 3_400);
        let waits = json!({"inForce": false, "why": "unconfirmed", "sentAt": sent});
        b.post(TAKE, counted(waits)).await;
        assert!(b.told().await.0.contains("needs the person"), "a count");

        let on = json!({"inForce": true, "sentAt": t0 + 2_200});
        until(1_500).await;
        let out = b.post(TAKE, counted(on)).await;
        assert_eq!(out["body"]["full"], false, "{out}");
        assert!(!b.crew.home_holds_full(SARAH, "acme"), "on, by that clock");

        b.rebuilt();
        let on = json!({"inForce": true, "sentAt": t0 + 3_000});
        until(2_300).await;
        let out = b.post(TAKE, counted(on)).await;
        assert_eq!(out["body"]["full"], false, "{out}");
        assert!(!b.crew.home_holds_full(SARAH, "acme"), "after a restart");
        assert!(b.told().await.0.contains("needs the person"));
    })
    .await;
}

/// A take under a grant devbox doesn't have for her says so; one whose grant
/// only doesn't serve her just now is refused with no such word.
#[tokio::test(flavor = "multi_thread")]
async fn a_take_under_no_grant_is_told_from_one_whose_grant_is_paused() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        let take = async |boss: &str| {
            let off = json!({"inForce": false, "sentAt": chrono::Utc::now().timestamp_millis()});
            let call = relayed(TAKE, counted(off), boss, "full");
            let out = post(&b.app, &b.token, call).await;
            assert_eq!(
                out["status"],
                if boss == "local:sarah" && !b.d.bosses_paused() {
                    "ok"
                } else {
                    "refused"
                },
                "{out}"
            );
            out["body"]["code"].clone()
        };
        assert_eq!(take("local:sarah").await, Value::Null);
        assert_eq!(take("local:another").await, "no_grant");
        let (code, out) = native(&b.d, "POST", "/api/desk/bosses/stop", json!({})).await;
        assert_eq!(code, StatusCode::OK, "{out}");
        assert_eq!(take("local:sarah").await, Value::Null, "it has one");
        assert_eq!(take("local:another").await, Value::Null, "not while paused");
    })
    .await;
}

/// Clocks too far apart are said to be that, never a link that is down, and
/// give no word: a take from the future, by devbox alone; one too old, once
/// her home says its takes don't take that long.
#[tokio::test(flavor = "multi_thread")]
async fn clocks_too_far_apart_are_said_to_be_that_and_never_count() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Devbox::start(dir.path(), pool).await;
        b.lapse().await;
        // A home whose clock is `off_ms` ahead of devbox's.
        let take = async |off_ms: i64, clocks: bool| {
            let sent = chrono::Utc::now().timestamp_millis() + off_ms;
            let mut input = counted(json!({"inForce": true, "sentAt": sent}));
            if clocks {
                input["clocksApart"] = json!(true);
            }
            let out = b.post(TAKE, input).await;
            assert_eq!(out["body"]["full"], false, "{out}");
            assert!(!b.d.boss_unbound(SARAH), "it gives no word");
            out["body"]["cameAt"].as_i64().unwrap() - sent
        };
        assert!(take(-3_000, false).await >= 3_000, "its home can tell");
        let (why, _) = b.told().await;
        assert!(why.contains("is down or slow"), "it may be the link: {why}");
        for (off_ms, clocks) in [(-3_000, true), (2_000, false)] {
            take(off_ms, clocks).await;
            let (why, _) = b.told().await;
            assert!(why.contains("the clocks of this machine"), "{why}");
            assert!(!why.contains("needs the person"), "{why}");
            assert!(!why.contains("down or slow"), "{why}");
        }
        // The same after her home said it is off, then on by such a clock:
        // the person has nothing to answer, and nothing runs.
        b.take(false).await;
        assert!(b.told().await.0.contains("needs the person"));
        take(2_000, false).await;
        let (why, _) = b.told().await;
        assert!(why.contains("the clocks of this machine"), "{why}");
        // Set right: it counts at once.
        b.take(true).await;
        assert!(b.d.boss_unbound(SARAH));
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

/// A boss's own conversation at home, a session it runs on devbox, and what
/// carries its calls between them.
struct Ends {
    boss: super::conversing::Boss,
    b: Devbox,
    link: Link,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

impl Ends {
    /// The boss's own `crew.decide`, allowing request `approval`.
    async fn allow(&self, approval: uuid::Uuid) -> Result<Value, String> {
        self.boss
            .call(
                "crew.decide",
                json!({"session_id": format!("devbox/{}", self.b.session),
                       "approval_id": approval.to_string(),
                       "decision": "allow", "reason": "Its checks passed."}),
            )
            .await
    }

    /// The session asking to merge, its decision call waiting on its home:
    /// what it is answered, the request, and that call's id.
    async fn waiting(&self) -> (tokio::task::JoinHandle<Value>, uuid::Uuid, Value) {
        let asked = ask(&self.b.url, &self.b.merge());
        let a = pending(&self.b.d, self.b.session, &self.b.merge()).await;
        let d = self.link.decision(a).await;
        (asked, a, d["decideId"].clone())
    }

    /// [`Self::waiting`], its decision call having left it to the person.
    async fn left(&self) -> (tokio::task::JoinHandle<Value>, uuid::Uuid) {
        let (asked, a, call) = self.waiting().await;
        self.b
            .decided(&call, "ASK: may it merge #7?", Some(json!([])))
            .await;
        waits_on_person(&self.b.d, self.b.session).await;
        (asked, a)
    }
}

/// `test` with [`Ends`], Act fully in force by the home's own takes. Shared,
/// so a test that names only some of its fields still holds them all: the
/// link and the folders last until it ends.
async fn at_both_ends<F: std::future::Future<Output = ()>>(test: impl FnOnce(Arc<Ends>) -> F) {
    super::conversing::with_stores(|home_pool, store| async move {
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let b = Devbox::of("desk", dirs.1.path(), pool).await;
            let (boss, _) = super::conversing_machines::acme_boss_running(
                dirs.0.path(),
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
            let ends = Ends {
                boss,
                b,
                link,
                _dirs: dirs,
            };
            test(Arc::new(ends)).await;
        })
        .await;
    })
    .await;
}

/// The person turns the boss itself off at home, Act fully being on: devbox
/// is still told that it is off, without waiting to see if it is back, and
/// keeps it.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_turned_off_at_home_is_said_to_be_off_on_devbox() {
    at_both_ends(|e| async move {
        let began = std::time::Instant::now();
        write_config(&e.boss.overseer, "[oversight]\nenabled = false\n");
        eventually("kept on devbox that it is off", async || {
            let kept = e.b.d.store().setting("relayed_off:home/desk:acme").await;
            kept.unwrap()
        })
        .await;
        let took = began.elapsed();
        assert!(took < Duration::from_secs(5), "at once: {took:?}");
        let (why, _) = e.b.told().await;
        assert!(why.contains("needs the person"), "{why}");
    })
    .await;
}

/// The boss's group names devbox's session no more, Act fully being on:
/// devbox is told that it is off all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_that_no_longer_names_devbox_is_said_to_be_off_there() {
    at_both_ends(|e| async move {
        let item = format!("session:devbox/{}", e.b.session);
        e.boss.d.change_layout(|l| l.remove(&item)).await.unwrap();
        eventually("kept on devbox that it is off", async || {
            let kept = e.b.d.store().setting("relayed_off:home/desk:acme").await;
            kept.unwrap()
        })
        .await;
        let (why, _) = e.b.told().await;
        assert!(why.contains("needs the person"), "{why}");
    })
    .await;
}

/// From `crew.decide` at home, through the relay, to its session's merge on
/// devbox, its decision call still waiting: the allow is that call's answer.
/// What it carries is what the home itself sends.
#[tokio::test(flavor = "multi_thread")]
async fn crew_decide_at_home_allows_a_devbox_merge_its_decision_call_waits_on() {
    at_both_ends(|e| async move {
        let (asked, a, _) = e.waiting().await;
        let out = e.allow(a).await;
        assert!(out.is_ok(), "{out:?}");
        assert_eq!(behavior(&answered(asked).await), "allow");
        assert_eq!(e.link.allows.lock()[0]["held_jobs"], json!([]));
    })
    .await;
}

/// The same once its call left it to the person: none waits on it.
#[tokio::test(flavor = "multi_thread")]
async fn crew_decide_at_home_allows_a_devbox_merge_no_decision_call_waits_on() {
    at_both_ends(|e| async move {
        let (asked, a) = e.left().await;
        let out = e.allow(a).await;
        assert!(out.is_ok(), "{out:?}");
        assert_eq!(behavior(&answered(asked).await), "allow");
        assert_eq!(e.link.allows.lock()[0]["held_jobs"], json!([]));
    })
    .await;
}

/// Beside a release another of the boss's sessions holds at home, in the
/// same repository: refused in words, and the request waits.
#[tokio::test(flavor = "multi_thread")]
async fn crew_decide_at_home_is_refused_beside_a_release_held_there() {
    at_both_ends(|e| async move {
        let mut job = workforce_desk::assignment::Assignment::new(
            "desk",
            uuid::Uuid::new_v4(),
            "Dispatch release 4 now.",
        );
        // Its job declared, as on every assignment the hub saves: the
        // crew's loop closes one without as it starts.
        let release = workforce_desk::assignment::Job::new("release", "acme/web", "4").unwrap();
        job.job = Some(release.said());
        job.job_key = Some(release.as_key());
        job.irreversible = true;
        job.claims = true;
        let store = e.boss.d.store();
        store.assignment_reserve(&job, None).await.unwrap();
        let (asked, a) = e.left().await;
        let why = e.allow(a).await.unwrap_err();
        assert!(why.contains("run it twice"), "{why}");
        assert!(e.b.still_waits(a) && !asked.is_finished());
        e.b.d.decide(e.b.session, a, Decision::Deny, None).unwrap();
        answered(asked).await;
    })
    .await;
}

/// More jobs held at home than the call carries: refused, never said to be
/// taken, and its decision call still waits for its answer.
#[tokio::test(flavor = "multi_thread")]
async fn crew_decide_at_home_with_too_many_jobs_uses_up_no_decision_call() {
    at_both_ends(|e| async move {
        let more =
            super::relayed_decide::holding(&e.boss.d, "desk", 500, "Dispatch release 6 now.", 12)
                .await;
        assert!(super::relayed_decide::too_many(&more));
        let (asked, a, call) = e.waiting().await;
        let why = e.allow(a).await.unwrap_err();
        assert!(why.contains("too many jobs"), "{why}");
        assert!(e.link.allows.lock()[0].get("held_jobs").is_none());
        assert!(e.b.still_waits(a) && !asked.is_finished());
        e.b.decided(&call, "ALLOW: its checks passed", Some(json!([])))
            .await;
        assert_eq!(behavior(&answered(asked).await), "allow");
    })
    .await;
}
