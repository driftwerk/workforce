//! The person's engine accounts end to end: adding one by paste or through
//! `claude setup-token`, what a session on one runs with, and moving a
//! session to another.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;

use super::tests::options;
use super::{Added, Desk, DeskError, Options};
use crate::crew::By;
use crate::engine::Engine;
use crate::engine_accounts::{
    AccountPatch, Keys, MemoryKeys, NewAccount, SignInAgain, SignInState, CLAUDE_TOKEN_ENV,
};
use crate::model::{NewSession, SessionState};
use crate::store::{build_pool, DeskStore};

/// What the fake CLI takes as a working token.
const GOOD: &str = "sk-ant-oat01-good-0123456789abcdefghijklmnopqrstuvwxyz";
const OTHER: &str = "sk-ant-oat01-good-other-9876543210zyxwvutsrqponmlkjihgf";
/// Signs in, and its probe reports the plan's windows with room.
const USAGE: &str = "sk-ant-oat01-good-usage-0123456789abcdefghijklmnopqrstu";
/// Signs in, and its probe is refused at its weekly limit, no windows said.
const FULL: &str = "sk-ant-oat01-good-full-0123456789abcdefghijklmnopqrstuv";
/// Signs in, and its probe is refused at the 5-hour limit, the windows said.
const FULL_READ: &str = "sk-ant-oat01-good-fullread-0123456789abcdefghijklmnop";
/// Signs in, and its probe is served at the 5-hour limit on extra usage.
const EXTRA: &str = "sk-ant-oat01-good-extra-0123456789abcdefghijklmnopqrstu";
/// Signs in, and its probe answers after a second, no windows said.
const LATER: &str = "sk-ant-oat01-good-later-0123456789abcdefghijklmnopqrstu";
/// As [`EXTRA`], after a second.
const LATER_EXTRA: &str = "sk-ant-oat01-good-later-extra-0123456789abcdefghijkl";
/// Signs in, and its probe never answers.
const HANG: &str = "sk-ant-oat01-good-hang-0123456789abcdefghijklmnopqrstuv";
/// Signs in, and its probe says nothing.
const MUTE: &str = "sk-ant-oat01-good-mute-0123456789abcdefghijklmnopqrstuv";
/// Signs in, and its probe prints an error.
const BROKEN: &str = "sk-ant-oat01-good-broken-0123456789abcdefghijklmnopqrst";
/// Signs in, and its probe is refused because extra usage is spent.
const CREDIT: &str = "sk-ant-oat01-good-credit-0123456789abcdefghijklmnopqrst";
/// Signs in, but the provider turns its account away: its organisation
/// turned Claude Code off.
const REFUSED: &str = "sk-ant-oat01-good-refused-5555555555abcdefghijklmnopqr";

/// A stand-in Claude Code: says its version, signs in by a "good" token
/// (and by itself, unless the file `SIGNED_OUT_HERE` names is there: a
/// computer it was never logged in on; one that says `garbled`, it says
/// nothing readable; `key`, an API key), counts each look at its own sign-in in `own-reads`,
/// answers none of them while a file `own-waits` is there,
/// nor a call on it while a file `own-call-waits` is,
/// is served at the limit on extra usage by its own sign-in while a file
/// `own-extra` is there, runs `setup-token` as the real one shows it (its page shortened unless
/// asked for whole; with the code `slow` it stops for a while partway
/// through the token, with `cut` it ends there), and otherwise keeps its
/// environment and arguments where the test reads them.
fn claude(dir: &Path) -> PathBuf {
    let path = dir.join("claude");
    let d = dir.display();
    workforce_common::executable::write(
        &path,
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n\
             '--version ') echo '2.1.300 (Claude Code)' ;;\n\
             'auth status') t=$(cat <&3 2>/dev/null); case \"$t\" in\n\
               sk-ant-oat01-good*) echo '{{\"loggedIn\":true,\"authMethod\":\"oauth_token\"}}' ;;\n\
               '') echo x >> '{d}/own-reads'; said=; [ -n \"$SIGNED_OUT_HERE\" ] && [ -e \"$SIGNED_OUT_HERE\" ] && {{ read -r said < \"$SIGNED_OUT_HERE\"; said=${{said:-out}}; }}\n\
               while [ -e '{d}/own-waits' ]; do sleep 0.05; done\n\
               case \"$said\" in\n\
                 out) echo '{{\"loggedIn\":false}}' ;;\n\
                 garbled) echo 'Something went wrong' ;;\n\
                 key) echo '{{\"loggedIn\":true,\"authMethod\":\"api_key\"}}' ;;\n\
                 gmail) echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\",\"orgId\":\"org-gmail\",\"email\":\"kim@example.com\",\"subscriptionType\":\"max\"}}' ;;\n\
                 star) echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\",\"orgId\":\"org-star\",\"email\":\"kim@star.example\",\"subscriptionType\":\"max\"}}' ;;\n\
                 *) echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}' ;;\n\
               esac ;;\n\
               *) echo '{{\"loggedIn\":false}}' ;;\n\
             esac ;;\n\
             '-p --model') t=$(cat <&3 2>/dev/null); echo \"$t\" >> '{d}/probes'\n\
               [ -z \"$t\" ] && while [ -e '{d}/own-call-waits' ]; do sleep 0.05; done\n\
               [ -z \"$t\" ] && [ -e '{d}/own-extra' ] && t=extra\n\
               case \"$t\" in *later*) sleep 1 ;; *hang*) exec sleep 20 ;; esac\n\
               r=$(( $(date +%s) + 7200 )); w=$(( $(date +%s) + 259200 ))\n\
               case \"$t\" in\n\
                 *mute*) ;;\n\
                 *broken*) echo '{{\"type\":\"result\",\"is_error\":true,\"result\":\"API Error: 500\"}}' ;;\n\
                 *credit*) echo '{{\"type\":\"result\",\"is_error\":true,\"result\":\"You’re out of extra usage\"}}' ;;\n\
                 *fullread*) echo '{{\"type\":\"rate_limit_event\",\"rate_limit_info\":{{\"status\":\"rejected\",\"rateLimitType\":\"five_hour\",\"resetsAt\":'$r',\"unifiedWindows\":{{\"five_hour\":{{\"utilization\":1.0,\"resetsAt\":'$r'}},\"seven_day\":{{\"utilization\":0.5,\"resetsAt\":'$w'}}}}}}}}'\n\
                   echo '{{\"type\":\"result\",\"is_error\":true,\"result\":\"You’ve hit your weekly limit · resets 4pm (Europe/London)\"}}' ;;\n\
                 *extra*) echo '{{\"type\":\"rate_limit_event\",\"rate_limit_info\":{{\"status\":\"allowed\",\"rateLimitType\":\"five_hour\",\"resetsAt\":'$r',\"overageStatus\":\"allowed\",\"isUsingOverage\":true,\"unifiedWindows\":{{\"five_hour\":{{\"utilization\":1.0,\"resetsAt\":'$r'}},\"seven_day\":{{\"utilization\":0.5,\"resetsAt\":'$w'}}}}}}}}'\n\
                   echo '{{\"type\":\"result\",\"is_error\":false,\"result\":\"OK\"}}' ;;\n\
                 *usage*) echo '{{\"type\":\"system\",\"subtype\":\"init\"}}'\n\
                   echo '{{\"type\":\"rate_limit_event\",\"rate_limit_info\":{{\"status\":\"allowed\",\"unifiedWindows\":{{\"five_hour\":{{\"utilization\":0.12,\"resetsAt\":'$r'}},\"seven_day\":{{\"utilization\":0.4,\"resetsAt\":'$w'}}}}}}}}'\n\
                   echo '{{\"type\":\"result\",\"is_error\":false,\"result\":\"OK\"}}' ;;\n\
                 *refused*) echo '{{\"type\":\"result\",\"is_error\":true,\"result\":\"Your organization has disabled Claude subscription access for Claude Code · Use an Anthropic API key instead\"}}' ;;\n\
                 *full*) echo '{{\"type\":\"result\",\"is_error\":true,\"result\":\"You’ve hit your weekly limit · resets 4pm (Europe/London)\"}}' ;;\n\
                 *) echo '{{\"type\":\"result\",\"is_error\":false,\"result\":\"OK\"}}' ;;\n\
               esac ;;\n\
             'setup-token ') [ -n \"$BROWSER\" ] && \"$BROWSER\" 'https://claude.ai/oauth/authorize?code=true&redirect_uri=http%3A%2F%2Flocalhost%3A45678%2Fcallback&state=s1'\n\
               echo 'Browser did not open? Use the url below to sign in:'\n\
               [ \"$CLAUDE_CODE_FULL_SIGN_IN_LINK\" = 1 ] && echo 'https://claude.ai/oauth/authorize?code=true&state=s1' || echo 'https://claude.ai/oauth/authorize?s1'\n\
               printf 'Paste code here if prompted > '\n\
               read code\n\
               echo\n\
               echo 'Your OAuth token (valid for 1 year):'\n\
               token=\"sk-ant-oat01-good-$code-0123456789012345678901234567890123\"\n\
               case \"$code\" in\n\
                 cut) printf '%s' \"${{token%0123}}\"; exit 1 ;;\n\
                 slow) printf '%s' \"${{token%0123}}\"; sleep 1; echo 0123 ;;\n\
                 *) echo \"$token\" ;;\n\
               esac\n\
               echo 'Store this token securely.'\n\
               sleep 30 ;;\n\
             *) t=; [ -n \"$CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR\" ] && read -r t <&3\n\
               again=$(sh -c 'cat <&3' 2>/dev/null)\n\
               env > '{d}/envtmp-'$$\n\
               echo \"TOKEN_ON_FD=$t\" >> '{d}/envtmp-'$$; echo \"CHILD_READ=$again\" >> '{d}/envtmp-'$$\n\
               echo \"$@\" > '{d}/argstmp-'$$; mv '{d}/argstmp-'$$ '{d}/args-'$$\n\
               [ -n \"$IGNORE_HUP\" ] && trap '' HUP\n\
               mv '{d}/envtmp-'$$ '{d}/env-'$$; exec sleep 60 ;;\n\
             esac\n"
        ),
    )
    .unwrap();
    path
}

fn account_options(dir: &Path, keys: Arc<MemoryKeys>) -> Options {
    let cli = claude(dir);
    let mut o = options(dir);
    o.programs.insert(Engine::Claude, cli);
    o.env
        .insert("ANTHROPIC_API_KEY".into(), "sk-person-key".into());
    o.account_keys = Some(keys);
    o
}

async fn desk(pool: workforce_postgres::PostgresPool, o: Options) -> Desk {
    DeskStore::migrate(&pool).await.unwrap();
    Desk::start(
        DeskStore::from_pool(pool),
        o,
        Default::default(),
        CancellationToken::new(),
    )
    .await
    .unwrap()
}

fn session(dir: &Path, account: Option<Option<Uuid>>) -> NewSession {
    NewSession {
        fresh_worktree: false,
        worktree_beside: false,
        engine: Engine::Claude,
        view: None,
        name: "auth-fix".into(),
        cwd: dir.to_string_lossy().into_owned(),
        goal: String::new(),
        worktree: None,
        prompt: None,
        approvals: None,
        approve_for_me: false,
        fast: false,
        model: None,
        account,
        env: Default::default(),
        group: None,
        review_of: None,
    }
}

/// What the stand-in CLI wrote of session `id`'s latest start: its
/// environment and its arguments, which are there whole before its
/// environment is.
async fn started(dir: &Path, id: Uuid, after: usize) -> (BTreeMap<String, String>, String) {
    let hook = format!("/{}.claude-hook", id.simple());
    for _ in 0..400 {
        let mut found: Vec<(PathBuf, String)> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("env-"))
            .filter_map(|p| Some((p.clone(), std::fs::read_to_string(&p).ok()?)))
            .filter(|(_, env)| env.contains(&hook))
            .collect();
        found.sort_by_key(|(p, _)| std::fs::metadata(p).unwrap().modified().unwrap());
        if found.len() > after {
            let (path, env) = found.pop().unwrap();
            let args_path = dir.join(
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .replace("env-", "args-"),
            );
            let args = std::fs::read_to_string(&args_path).unwrap();
            let env = env
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            return (env, args);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("session {id} never started ({after} starts before)");
}

async fn paste(d: &Desk, name: &str, token: &str, make_default: bool) -> Uuid {
    match d
        .add_account(NewAccount {
            engine: Engine::Claude,
            name: name.into(),
            token: Some(token.into()),
            make_default,
            remote: false,
        })
        .await
        .unwrap()
    {
        Added::Account { account } => account.id,
        Added::SignIn { .. } => panic!("a pasted token signs in at once"),
    }
}

#[tokio::test]
async fn a_session_on_an_account_gets_its_token_alone_and_nothing_ranked_above_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool.clone(), account_options(dir.path(), keys.clone())).await;
        let (_, mut events) = d.subscribe();
        let work = paste(&d, "Work", GOOD, true).await;
        assert_eq!(
            keys.get(work).unwrap().map(|t| t.expose().to_string()),
            Some(GOOD.to_string())
        );

        // Absent: the default account.
        let on_work = d.create(session(dir.path(), None), None).await.unwrap();
        assert_eq!(
            on_work.account.as_ref().map(|a| a.name.as_str()),
            Some("Work")
        );
        let (env, _) = started(dir.path(), on_work.id, 0).await;
        assert_eq!(
            env.get("TOKEN_ON_FD").map(String::as_str),
            Some(GOOD),
            "read on descriptor 3"
        );
        assert_eq!(
            env.get("CHILD_READ").map(String::as_str),
            Some(""),
            "a child reads nothing there"
        );
        assert_eq!(
            env.get(crate::token_pipe::FD_ENV).map(String::as_str),
            Some("3")
        );
        assert!(!env.contains_key(CLAUDE_TOKEN_ENV));
        assert!(
            !env.iter()
                .any(|(k, v)| k != "TOKEN_ON_FD" && v.contains(GOOD)),
            "no variable holds the token"
        );
        assert!(
            !env.contains_key("ANTHROPIC_API_KEY"),
            "it would outrank the account"
        );
        assert!(!env.keys().any(|k| k.starts_with("WORKFORCE_")));

        // `null`: the CLI's own sign-in, exactly as before accounts.
        let own = d
            .create(session(dir.path(), Some(None)), None)
            .await
            .unwrap();
        assert_eq!(own.account, None);
        let (env, _) = started(dir.path(), own.id, 0).await;
        assert!(!env.contains_key(CLAUDE_TOKEN_ENV));
        assert!(!env.contains_key(crate::token_pipe::FD_ENV));
        assert_eq!(env["TOKEN_ON_FD"], "");
        assert_eq!(env["ANTHROPIC_API_KEY"], "sk-person-key");

        // The token is in no view, event, row or kept state.
        let views = serde_json::to_string(&(d.list(), d.accounts(), d.engines())).unwrap();
        assert!(!views.contains(GOOD));
        while let Ok(e) = events.try_recv() {
            assert!(!serde_json::to_string(&e).unwrap().contains(GOOD));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let client = pool.get().await.unwrap();
        for table in ["sessions", "state", "engine_accounts", "activity"] {
            let rows = client
                .query(&format!("SELECT t::text AS row FROM {table} t"), &[])
                .await
                .unwrap();
            for row in rows {
                let text: String = row.get("row");
                assert!(!text.contains(GOOD), "{table} holds the token");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn a_pasted_token_is_kept_only_once_claude_code_signs_in_by_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool.clone(), account_options(dir.path(), keys.clone())).await;
        let refused = d
            .add_account(NewAccount {
                engine: Engine::Claude,
                name: "Work".into(),
                token: Some("sk-ant-oat01-revoked-0123456789abcdefghijklmnop".into()),
                make_default: false,
                remote: false,
            })
            .await
            .unwrap_err();
        assert!(matches!(refused, DeskError::Invalid(_)), "{refused}");
        assert!(d.accounts().is_empty());
        paste(&d, "Work", GOOD, false).await;
        let again = d
            .add_account(NewAccount {
                engine: Engine::Claude,
                name: "work".into(),
                token: Some(OTHER.into()),
                make_default: false,
                remote: false,
            })
            .await
            .unwrap_err();
        assert!(again.to_string().contains("already"), "{again}");
        let codex = d
            .add_account(NewAccount {
                engine: Engine::Codex,
                name: "Personal".into(),
                token: Some(OTHER.into()),
                make_default: false,
                remote: false,
            })
            .await
            .unwrap_err();
        assert!(matches!(codex, DeskError::Invalid(_)));

        // Kept across a restart of the hub.
        drop(d);
        let back = desk(pool, account_options(dir.path(), keys)).await;
        let accounts = back.accounts();
        assert_eq!(accounts.len(), 1);
        assert!(!accounts[0].is_default);
        // Looked for once the hub is up, without holding up its start.
        until(|| back.accounts()[0].signed_in.then_some(())).await;
    })
    .await;
}

#[tokio::test]
async fn signing_in_reads_the_page_takes_the_code_and_keeps_the_token_it_prints() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, account_options(dir.path(), keys.clone())).await;
        let (_, mut events) = d.subscribe();
        let Added::SignIn { sign_in } = d
            .add_account(NewAccount {
                engine: Engine::Claude,
                name: "Personal".into(),
                token: None,
                make_default: true,
                remote: false,
            })
            .await
            .unwrap()
        else {
            panic!("no token: it signs in");
        };
        let state = || {
            d.account_sign_ins()
                .into_iter()
                .find(|s| s.id == sign_in.id)
                .map(|s| s.state)
        };
        for _ in 0..200 {
            if matches!(state(), Some(SignInState::Code { .. })) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            state(),
            Some(SignInState::Code {
                url: Some("https://claude.ai/oauth/authorize?code=true&state=s1".into())
            })
        );
        d.sign_in_code(sign_in.id, "c0de").unwrap();
        let mut account = None;
        for _ in 0..200 {
            if let Some(SignInState::Done { account: a }) = state() {
                account = Some(a);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let account = account.expect("signed in");
        let token = "sk-ant-oat01-good-c0de-0123456789012345678901234567890123";
        assert_eq!(
            keys.get(account).unwrap().map(|t| t.expose().to_string()),
            Some(token.to_string())
        );
        let views = d.accounts();
        assert_eq!(views.len(), 1);
        assert!(views[0].is_default && views[0].name == "Personal");
        let signed_in_at = |id| work_standing(&d, id).signed_in_at;
        assert!(signed_in_at(account).is_some());
        // A token given whole may be a copy of an older sign-in.
        let pasted = paste(&d, "Work", GOOD, false).await;
        assert_eq!(signed_in_at(pasted), None);
        while let Ok(e) = events.try_recv() {
            assert!(!serde_json::to_string(&e).unwrap().contains(token));
        }
        assert!(d.sign_in_code(sign_in.id, "late").is_err(), "it has ended");
    })
    .await;
}

/// Signs in through the stand-in with `code`, to its end.
async fn signs_in_with(d: &Desk, code: &str) -> SignInState {
    let Added::SignIn { sign_in } = d
        .add_account(NewAccount {
            engine: Engine::Claude,
            name: code.into(),
            token: None,
            make_default: false,
            remote: false,
        })
        .await
        .unwrap()
    else {
        panic!("no token: it signs in");
    };
    let state = || {
        d.account_sign_ins()
            .into_iter()
            .find(|s| s.id == sign_in.id)
            .unwrap()
            .state
    };
    until(|| matches!(state(), SignInState::Code { .. }).then_some(())).await;
    d.sign_in_code(sign_in.id, code).unwrap();
    until(|| Some(state()).filter(SignInState::is_over)).await
}

#[tokio::test]
async fn a_token_drawn_in_two_goes_is_kept_whole_and_one_never_finished_not_at_all() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, account_options(dir.path(), keys.clone())).await;
        // The stand-in signs in by either token cut short too.
        assert_eq!(
            signs_in_with(&d, "cut").await,
            SignInState::Failed {
                why: crate::engine_accounts::SETUP_UNREAD.into()
            }
        );
        assert!(d.accounts().is_empty());
        let SignInState::Done { account } = signs_in_with(&d, "slow").await else {
            panic!("it signs in once the token is whole");
        };
        assert_eq!(
            keys.get(account).unwrap().map(|t| t.expose().to_string()),
            Some("sk-ant-oat01-good-slow-0123456789012345678901234567890123".to_string())
        );
    })
    .await;
}

#[tokio::test]
async fn a_sign_in_from_another_computer_is_given_the_page_that_comes_back_by_itself() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let o = account_options(dir.path(), keys.clone());
        let run_dir = o.run_dir.clone();
        let d = desk(pool, o).await;
        let start = |name: &str, remote: bool| {
            d.add_account(NewAccount {
                engine: Engine::Claude,
                name: name.into(),
                token: None,
                make_default: true,
                remote,
            })
        };
        let Added::SignIn { sign_in } = start("Remote", true).await.unwrap() else {
            panic!("no token: it signs in");
        };
        let view = || {
            d.account_sign_ins()
                .into_iter()
                .find(|s| s.id == sign_in.id)
                .unwrap()
        };
        let (_, mut events) = d.subscribe();
        for _ in 0..200 {
            if view().direct_ready && matches!(view().state, SignInState::Code { .. }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let direct = d
            .sign_in_direct(sign_in.id)
            .expect("the page that comes back");
        while let Ok(e) = events.try_recv() {
            assert!(
                !serde_json::to_string(&e).unwrap().contains("45678"),
                "never announced"
            );
        }
        assert_eq!(direct.port, 45678);
        assert!(direct
            .url
            .contains("redirect_uri=http%3A%2F%2Flocalhost%3A45678%2Fcallback"));
        // The code is still there to fall back on.
        assert!(matches!(view().state, SignInState::Code { url: Some(_) }));
        let caught = || {
            std::fs::read_dir(&run_dir)
                .map(|r| {
                    r.flatten()
                        .filter(|e| e.file_name().to_string_lossy().starts_with("s-"))
                        .count()
                })
                .unwrap_or(0)
        };
        assert_eq!(caught(), 1);
        d.sign_in_code(sign_in.id, "c0de").unwrap();
        for _ in 0..200 {
            if matches!(view().state, SignInState::Done { .. }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(matches!(view().state, SignInState::Done { .. }));
        assert_eq!(view().direct, None, "over: nothing to come back to");
        assert!(d.sign_in_direct(sign_in.id).is_err());
        assert_eq!(caught(), 0, "its folder goes with it");

        // From this computer, the CLI opens its own browser as it always has.
        let Added::SignIn { sign_in: here } = start("Here", false).await.unwrap() else {
            panic!("no token: it signs in");
        };
        for _ in 0..200 {
            if d.account_sign_ins()
                .iter()
                .any(|s| s.id == here.id && matches!(s.state, SignInState::Code { .. }))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let here = d
            .account_sign_ins()
            .into_iter()
            .find(|s| s.id == here.id)
            .unwrap();
        assert!(matches!(here.state, SignInState::Code { .. }));
        assert_eq!(here.direct, None);
        assert_eq!(caught(), 0);
    })
    .await;
}

/// A stand-in Codex: says its version, signs in by its device page once
/// the test says the person approved it, and says whether it is signed in.
fn codex(dir: &Path) -> PathBuf {
    let path = dir.join("codex");
    let d = dir.display();
    workforce_common::executable::write(
        &path,
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n\
             '--version ') echo 'codex-cli 0.166.0' ;;\n\
             'login status') if [ -e '{d}/approved' ]; then echo 'Logged in using ChatGPT' >&2; else echo 'Not logged in' >&2; fi ;;\n\
             'login --device-auth') echo 'Follow these steps to sign in with ChatGPT using device code authorization:'\n\
               echo '1. Open this link in your browser and sign in to your account'\n\
               echo '   https://auth.openai.com/codex/device'\n\
               echo '2. Enter this one-time code (expires in 15 minutes)'\n\
               echo '   WXYZ-98765'\n\
               while [ ! -e '{d}/approved' ] && [ ! -e '{d}/refused' ]; do sleep 0.05; done\n\
               [ -e '{d}/approved' ] || exit 1 ;;\n\
             esac\n"
        ),
    )
    .unwrap();
    path
}

#[tokio::test]
async fn codex_signs_in_by_its_device_page_and_its_sign_in_is_read_again_at_once() {
    use super::engine_sign_ins::EngineSignInState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = account_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.programs.insert(Engine::Codex, codex(dir.path()));
        let d = desk(pool, o).await;
        assert!(
            d.start_engine_sign_in(Engine::Claude, false).is_err(),
            "Claude signs in another way"
        );
        let started = d.start_engine_sign_in(Engine::Codex, false).unwrap();
        assert_eq!(started.state, EngineSignInState::Starting);
        let state = || d.engine_sign_in(started.id).map(|v| v.state);
        for _ in 0..200 {
            if matches!(state(), Ok(EngineSignInState::Device { .. })) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            state().unwrap(),
            EngineSignInState::Device {
                url: "https://auth.openai.com/codex/device".into(),
                code: "WXYZ-98765".into()
            }
        );
        std::fs::write(dir.path().join("approved"), "").unwrap();
        for _ in 0..200 {
            if state().unwrap() == EngineSignInState::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(state().unwrap(), EngineSignInState::Done);
        let mut signed_in = false;
        for _ in 0..200 {
            signed_in = d.engines().iter().any(|e| {
                e.engine == Engine::Codex && matches!(e.sign_in, crate::engine::SignIn::In { .. })
            });
            if signed_in {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(signed_in, "read again at once, not at the next hourly look");

        // A newer one ends the last; one the page never approved fails in plain words.
        std::fs::remove_file(dir.path().join("approved")).unwrap();
        let first = d.start_engine_sign_in(Engine::Codex, false).unwrap();
        let second = d.start_engine_sign_in(Engine::Codex, false).unwrap();
        assert!(d.engine_sign_in(first.id).is_err());
        std::fs::write(dir.path().join("refused"), "").unwrap();
        for _ in 0..200 {
            if matches!(
                d.engine_sign_in(second.id).unwrap().state,
                EngineSignInState::Failed { .. }
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            d.engine_sign_in(second.id).unwrap().state,
            EngineSignInState::Failed {
                why: super::engine_sign_ins::DEVICE_FAILED.into(),
                instead: None,
            }
        );
        assert!(d.cancel_engine_sign_in(second.id).is_ok());
        assert!(d.engine_sign_in(second.id).is_err());
    })
    .await;
}

/// The page Devin 3000.12.57 shows with no browser, as recorded
/// (fixtures/devin/3-manual.bin; its state and challenge replaced).
const DEVIN_PAGE: &str = "https://app.devin.ai/auth/cli/continue?state=Zx8q3V1kQ2&prompt=select_account&code_challenge=Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6J7k8L9z0X1c&code_challenge_method=S256&cli_pkce_marker=1";
/// The code the stand-in takes: it signs in only when given exactly this.
const DEVIN_TOKEN: &str = "devin-pasted-Qm9vbXNoYWthbGFrYQ-7f3a9c";

/// What Devin 3000.12.57 prints, recorded.
const DEVIN_PICKER: &[u8] = include_bytes!("../../fixtures/devin/1-picker.bin");
const DEVIN_BROWSER: &[u8] = include_bytes!("../../fixtures/devin/2-browser.bin");
const DEVIN_MANUAL: &[u8] = include_bytes!("../../fixtures/devin/3-manual.bin");
const DEVIN_STATUS_IN: &[u8] = include_bytes!("../../fixtures/devin/4-status-in.txt");
const DEVIN_STATUS_OUT: &[u8] = include_bytes!("../../fixtures/devin/5-status-out.txt");

/// The terminal's answers to Devin's colour queries (OSC 10, then 11).
const COLOURS: &[u8] = b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\\x1b]11;rgb:0000/0000/0000\x1b\\";

/// A stand-in Devin, printing the recorded bytes of 3000.12.57 (their
/// files in `dir`, which a test may change) and, like it, waiting for the
/// terminal's answers to its queries before it goes on: each one checked
/// byte for byte. Its sign-in reads as `devin auth status` does (signed in
/// once `devin-in` is there; by a key, if one reached it).
///
/// `auth login` asks the kitty flags and DA1 (not in the recording: real
/// Devin asks only its colours there and pushes kitty flags; asked here
/// for robustness, in case a later Devin does), draws its picker, takes one
/// key (kept in `got-key`; Enter only goes on); with `devin-silent` it then
/// shows nothing more, with `devin-other` another prompt; else it waits in the browser
/// until the test writes `devin-approved` (it signs in), `devin-refused`
/// (it ends) or `devin-no-code` (it says it received no authorization
/// code). With `--force-manual-token-flow` it draws its page and Code
/// prompt, reads the code in raw mode, drawing each key itself, and signs
/// in only by [`DEVIN_TOKEN`], ignoring a hang-up meanwhile, as does the
/// child it starts (both pids in `login-pids`); with `child-traps` there,
/// only the child ignores it. Its environment is kept in `login-env`.
fn devin(dir: &Path) -> PathBuf {
    let files: [(&str, Vec<u8>); 9] = [
        ("picker.bin", DEVIN_PICKER.to_vec()),
        (
            "picker-answers",
            [b"\x1b[?0u\x1b[?1;2c", COLOURS, COLOURS].concat(),
        ),
        ("browser-wait.bin", devin_browser().0.to_vec()),
        ("browser-done.bin", devin_browser().1.to_vec()),
        ("colours", COLOURS.to_vec()),
        ("colours-twice", COLOURS.repeat(2)),
        ("manual.bin", DEVIN_MANUAL.to_vec()),
        ("status-in.txt", DEVIN_STATUS_IN.to_vec()),
        ("status-out.txt", DEVIN_STATUS_OUT.to_vec()),
    ];
    for (name, bytes) in files {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    let path = dir.join("devin");
    let d = dir.display();
    workforce_common::executable::write(
        &path,
        format!(
            "#!/bin/sh\n\
             answered() {{ dd bs=1 count=$(wc -c < \"$1\") 2>/dev/null > '{d}/got'; cmp -s '{d}/got' \"$1\" || exit 4; }}\n\
             case \"$1 $2\" in\n\
             '--version ') echo 'devin 3000.12.57 (96542e930752)' ;;\n\
             'auth status') if [ -n \"$WINDSURF_API_KEY\" ]; then echo 'Logged in with provided API key.'\n\
               elif [ -e '{d}/devin-in' ]; then cat '{d}/status-in.txt'\n\
               else cat '{d}/status-out.txt'; fi ;;\n\
             'auth login') env > '{d}/login-env'; stty raw -echo\n\
               if [ \"$3\" = '--force-manual-token-flow' ]; then\n\
                 if [ -e '{d}/child-traps' ]; then (trap '' HUP; exec sleep 30) </dev/null >/dev/null 2>&1 &\n\
                 else trap '' HUP; sleep 30 </dev/null >/dev/null 2>&1 & fi\n\
                 echo \"$$ $!\" > '{d}/login-pids'\n\
                 cat '{d}/manual.bin'; answered '{d}/colours-twice'\n\
                 cr=$(printf '\\r'); token=''\n\
                 while :; do c=$(dd bs=1 count=1 2>/dev/null); [ -n \"$c\" ] || exit 1\n\
                   [ \"$c\" = \"$cr\" ] && break; token=\"$token$c\"; printf '%s' \"$c\"; done\n\
                 printf '\\r\\nChecking code %s\\r\\n' \"$token\"\n\
                 sleep 1\n\
                 [ \"$token\" = '{DEVIN_TOKEN}' ] || exit 1\n\
                 touch '{d}/devin-in'; printf 'Login successful! Credentials stored.\\r\\n'; exit 0\n\
               fi\n\
               printf '\\033[?u\\033[c'; cat '{d}/picker.bin'; answered '{d}/picker-answers'\n\
               dd bs=1 count=1 2>/dev/null | od -An -c | tr -d ' \\n' > '{d}/got-key'\n\
               [ \"$(cat '{d}/got-key')\" = '\\r' ] || exit 3\n\
               [ -e '{d}/devin-silent' ] && exec sleep 30\n\
               [ -e '{d}/devin-other' ] && printf '\\r\\n Enter your Windsurf Enterprise subdomain:\\r\\n \\342\\206\\265 submit \\302\\267 esc cancel\\r\\n' && exec sleep 30\n\
               cat '{d}/browser-wait.bin'; answered '{d}/colours'\n\
               while [ ! -e '{d}/devin-approved' ] && [ ! -e '{d}/devin-refused' ] && [ ! -e '{d}/devin-no-code' ]; do sleep 0.05; done\n\
               if [ -e '{d}/devin-no-code' ]; then printf '\\r\\nError: Failed to receive authorization code\\r\\n'; sleep 30; fi\n\
               [ -e '{d}/devin-approved' ] || exit 1\n\
               touch '{d}/devin-in'; cat '{d}/browser-done.bin'; answered '{d}/colours' ;;\n\
             esac\n"
        ),
    )
    .unwrap();
    path
}

/// The recorded browser login, cut where it waits for the person: its
/// waiting, and its verifying and signing in.
fn devin_browser() -> (&'static [u8], &'static [u8]) {
    let at = DEVIN_BROWSER
        .windows(5)
        .rposition(|w| w == b"\x1b[<1u")
        .unwrap();
    let at = DEVIN_BROWSER[..at]
        .windows(5)
        .rposition(|w| w == b"\x1b[<1u")
        .unwrap();
    DEVIN_BROWSER.split_at(at)
}

/// Why Devin's sign-in `id` failed, once it has.
async fn devin_failed(d: &Desk, id: Uuid) -> String {
    use super::engine_sign_ins::EngineSignInState;
    until(|| match d.engine_sign_in(id).unwrap().state {
        EngineSignInState::Failed { why, .. } => Some(why),
        _ => None,
    })
    .await
}

/// The way on Desk is offered beside Devin's failed sign-in `id`.
fn devin_instead(d: &Desk, id: Uuid) -> Option<String> {
    match d.engine_sign_in(id).unwrap().state {
        super::engine_sign_ins::EngineSignInState::Failed { instead, .. } => instead,
        other => panic!("not failed: {other:?}"),
    }
}

/// What Desk says of Devin's sign-in on this computer now.
fn devin_signed_in(d: &Desk) -> crate::engine::SignIn {
    d.engines()
        .into_iter()
        .find(|e| e.engine == Engine::Devin)
        .map(|e| e.sign_in)
        .unwrap()
}

/// Every run of 6 of `secret`'s characters that `text` repeats.
fn leaked(text: &str, secret: &str) -> Vec<String> {
    (0..=secret.len() - 6)
        .map(|at| &secret[at..at + 6])
        .filter(|piece| text.contains(piece))
        .map(str::to_string)
        .collect()
}

/// An engine's own sign-in is the hub holder's alone: anyone else the hub
/// lets in (another administrator, the hub's own token alone) starts none,
/// reads none's code, types into none and stops none; and no token is
/// taken from the address, which logs keep.
#[tokio::test]
async fn only_the_hub_holder_signs_an_engine_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = account_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.programs.insert(Engine::Devin, devin(dir.path()));
        let d = desk(pool, o).await;
        let holder = crate::api::sessions_router(d.clone(), crate::testing::allow_all());
        let other = crate::api::sessions_router(d.clone(), crate::testing::not_holder());
        let start = serde_json::json!({"engine": "devin", "manual": true});
        let at = format!("/api/desk/engines/sign-ins/{}", Uuid::new_v4());
        // Refused before anything is looked up or started.
        for (method, uri, body) in [
            (
                "POST",
                "/api/desk/engines/sign-ins".to_string(),
                Some(start.clone()),
            ),
            ("GET", at.clone(), None),
            (
                "POST",
                format!("{at}/token"),
                Some(serde_json::json!({"token": "abc"})),
            ),
            ("DELETE", at.clone(), None),
        ] {
            let (code, said) = api(&other, method, &uri, body).await;
            assert_eq!(code, 403, "{method} {uri}: {said}");
            assert!(said.get("id").is_none(), "{said}");
        }
        // A token in the address is refused, even the holder's.
        for (method, uri, body) in [
            (
                "POST",
                "/api/desk/engines/sign-ins?token=hub-token".to_string(),
                Some(start),
            ),
            ("GET", format!("{at}?token=hub-token"), None),
            (
                "POST",
                format!("{at}/token?token=hub-token"),
                Some(serde_json::json!({"token": "abc"})),
            ),
            ("DELETE", format!("{at}?token=hub-token"), None),
        ] {
            let (code, said) = api(&holder, method, &uri, body).await;
            assert_eq!(code, 400, "{method} {uri}: {said}");
        }
        // The holder is let through: a sign-in that isn't there is not found.
        let (code, _) = api(&holder, "GET", &at, None).await;
        assert_eq!(code, 404);
    })
    .await;
}

// One thread, so everything the desk spawns logs to the subscriber set here.
#[tokio::test(flavor = "current_thread")]
async fn devin_signs_in_by_a_pasted_code_kept_and_said_nowhere() {
    use super::engine_sign_ins::EngineSignInState;
    let (log, _logging) = crate::testing::Captured::on_this_thread();
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = account_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.programs.insert(Engine::Devin, devin(dir.path()));
        // A key in the hub's environment never counts as Devin's sign-in.
        o.env
            .insert("WINDSURF_API_KEY".into(), "wsk-not-a-sign-in".into());
        let d = desk(pool, o).await;
        let (_, mut events) = d.subscribe();
        let app = crate::api::sessions_router(d.clone(), crate::testing::allow_all());
        until(|| (devin_signed_in(&d) == crate::engine::SignIn::Out).then_some(())).await;

        let (code, started) = api(
            &app,
            "POST",
            "/api/desk/engines/sign-ins",
            Some(serde_json::json!({"engine": "devin", "manual": true})),
        )
        .await;
        assert_eq!(code, 202, "{started}");
        assert_eq!(started["state"], "starting");
        let id: Uuid = serde_json::from_value(started["id"].clone()).unwrap();
        let state = || d.engine_sign_in(id).unwrap().state;
        let url = until(|| match state() {
            EngineSignInState::Paste { url } => Some(url),
            _ => None,
        })
        .await;
        assert_eq!(url, DEVIN_PAGE);
        let token_at = format!("/api/desk/engines/sign-ins/{id}/token");
        let (code, _) = api(
            &app,
            "POST",
            &token_at,
            Some(serde_json::json!({"token": "\u{1b}[Aexit\r"})),
        )
        .await;
        assert_eq!(
            code, 400,
            "a token that would type keys of its own is refused"
        );
        let (code, body) = api(
            &app,
            "POST",
            &token_at,
            Some(serde_json::json!({"token": format!("  {DEVIN_TOKEN}\n")})),
        )
        .await;
        assert_eq!(code, 204, "{body}");
        // A second is refused: the first was typed.
        let (code, body) = api(
            &app,
            "POST",
            &token_at,
            Some(serde_json::json!({"code": DEVIN_TOKEN})),
        )
        .await;
        assert_eq!(code, 409, "{body}");
        assert!(
            body.to_string()
                .contains(super::engine_sign_ins::DEVIN_TYPED_ALREADY),
            "{body}"
        );
        // The terminal echoes it at once, and the CLI draws it: neither is
        // ever on the screen, from the moment it was typed.
        for _ in 0..8 {
            let screen = d.engine_sign_in_screen(id).expect("the CLI still runs");
            assert!(leaked(&screen, DEVIN_TOKEN).is_empty(), "{screen}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Nor later.
        tokio::time::sleep(Duration::from_millis(700)).await;
        let screen = d.engine_sign_in_screen(id).expect("the CLI still runs");
        assert!(leaked(&screen, DEVIN_TOKEN).is_empty(), "{screen}");
        assert!(matches!(state(), EngineSignInState::Paste { .. }));

        // Signed in by exactly that token, and read again at once, as who.
        until(|| (state() == EngineSignInState::Done).then_some(())).await;
        assert_eq!(
            d.engine_sign_in_screen(id),
            None,
            "nothing of its screen is kept"
        );
        let login_env = std::fs::read_to_string(dir.path().join("login-env")).unwrap();
        for key in ["WINDSURF_API_KEY", "ANTHROPIC_API_KEY"] {
            assert!(!login_env.contains(key), "{key} reached the login");
        }
        let who = until(|| match devin_signed_in(&d) {
            crate::engine::SignIn::In { who, .. } => Some(who),
            _ => None,
        })
        .await;
        assert_eq!(who.as_deref(), Some("kim@example.com"));
        let (code, _) = api(
            &app,
            "POST",
            &token_at,
            Some(serde_json::json!({"token": DEVIN_TOKEN})),
        )
        .await;
        assert_eq!(code, 409, "it is no longer waiting for one");

        // The token is in no view, event or log.
        let (code, view) = api(
            &app,
            "GET",
            &format!("/api/desk/engines/sign-ins/{id}"),
            None,
        )
        .await;
        assert_eq!((code, view["state"].as_str()), (200, Some("done")));
        assert!(leaked(&view.to_string(), DEVIN_TOKEN).is_empty(), "{view}");
        let (_, engines) = api(&app, "GET", "/api/desk/engines", None).await;
        let engines = engines.to_string();
        assert!(leaked(&engines, DEVIN_TOKEN).is_empty());
        assert!(!engines.contains("credentials.toml"), "{engines}");
        let mut seen = 0;
        while let Ok(event) = events.try_recv() {
            seen += 1;
            let event = serde_json::to_string(&event).unwrap();
            assert!(leaked(&event, DEVIN_TOKEN).is_empty(), "{event}");
        }
        let logged = log.text();
        assert!(
            logged.contains("an engine's own sign-in ended"),
            "the log was caught: {seen} events, {logged}"
        );
        assert!(leaked(&logged, DEVIN_TOKEN).is_empty(), "{logged}");
        // Each step once, its page by scheme, host and path alone; never
        // its query, nor whom it signed in.
        assert!(
            logged.contains("page=\"https://app.devin.ai/auth/cli/continue\""),
            "{logged}"
        );
        assert_eq!(logged.matches("step=\"paste\"").count(), 1, "{logged}");
        for never in ["state=Zx8", "code_challenge", "kim@example.com", "?state"] {
            assert!(!logged.contains(never), "{never}: {logged}");
        }

        // One that is turned away says so in plain words.
        let again = d.start_engine_sign_in(Engine::Devin, true).unwrap();
        until(|| {
            matches!(
                d.engine_sign_in(again.id).unwrap().state,
                EngineSignInState::Paste { .. }
            )
            .then_some(())
        })
        .await;
        d.engine_sign_in_token(again.id, "devin-pasted-wrong")
            .unwrap();
        let failed = until(|| match d.engine_sign_in(again.id).unwrap().state {
            EngineSignInState::Failed { why, .. } => Some(why),
            _ => None,
        })
        .await;
        assert_eq!(failed, super::engine_sign_ins::DEVIN_TOKEN_FAILED);

        // Given up on while it waits for a token, it and what it started
        // end, even ignoring the hang-up.
        std::fs::remove_file(dir.path().join("login-pids")).unwrap();
        let given_up = d.start_engine_sign_in(Engine::Devin, true).unwrap();
        until(|| {
            matches!(
                d.engine_sign_in(given_up.id).unwrap().state,
                EngineSignInState::Paste { .. }
            )
            .then_some(())
        })
        .await;
        let pids: Vec<libc::pid_t> =
            until(|| std::fs::read_to_string(dir.path().join("login-pids")).ok())
                .await
                .split_whitespace()
                .map(|p| p.parse().unwrap())
                .collect();
        assert_eq!(pids.len(), 2);
        d.cancel_engine_sign_in(given_up.id).unwrap();
        // SAFETY: signal 0 only asks whether the process is there.
        let alive = |pid| unsafe { libc::kill(pid, 0) } == 0;
        until(|| pids.iter().all(|&p| !alive(p)).then_some(())).await;

        // One whose CLI goes at the hang-up, but whose child stays: the
        // child is killed with it all the same.
        std::fs::write(dir.path().join("child-traps"), "").unwrap();
        std::fs::remove_file(dir.path().join("login-pids")).unwrap();
        let left = d.start_engine_sign_in(Engine::Devin, true).unwrap();
        until(|| {
            matches!(
                d.engine_sign_in(left.id).unwrap().state,
                EngineSignInState::Paste { .. }
            )
            .then_some(())
        })
        .await;
        let pids: Vec<libc::pid_t> =
            until(|| std::fs::read_to_string(dir.path().join("login-pids")).ok())
                .await
                .split_whitespace()
                .map(|p| p.parse().unwrap())
                .collect();
        d.cancel_engine_sign_in(left.id).unwrap();
        until(|| (!alive(pids[0])).then_some(())).await;
        until(|| (!alive(pids[1])).then_some(())).await;
    })
    .await;
}

#[tokio::test]
async fn devin_signs_in_in_the_browser_it_opens_from_its_own_picker() {
    use super::engine_sign_ins::{self as sign_ins, EngineSignInState};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = account_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.programs.insert(Engine::Devin, devin(dir.path()));
        let d = desk(pool, o).await;
        let app = crate::api::sessions_router(d.clone(), crate::testing::allow_all());
        let state = |id| d.engine_sign_in(id).unwrap().state;
        until(|| (devin_signed_in(&d) == crate::engine::SignIn::Out).then_some(())).await;

        // Its picker answered with Enter, once its queries are: it waits in
        // the browser it opened, with no page to show.
        let started = d.start_engine_sign_in(Engine::Devin, false).unwrap();
        until(|| (state(started.id) == EngineSignInState::browser()).then_some(())).await;
        let (code, view) = api(
            &app,
            "GET",
            &format!("/api/desk/engines/sign-ins/{}", started.id),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            view,
            serde_json::json!({
                "id": started.id,
                "engine": "devin",
                "state": "browser",
                "say": sign_ins::DEVIN_IN_BROWSER,
                "instead": sign_ins::DEVIN_PASTE_INSTEAD,
            })
        );
        let key = || std::fs::read_to_string(dir.path().join("got-key")).unwrap_or_default();
        let pressed = until(|| Some(key()).filter(|k| !k.is_empty())).await;
        assert_eq!(pressed, "\\r", "Enter, once");
        // A sign-in in the browser takes no code.
        let (code, _) = api(
            &app,
            "POST",
            &format!("/api/desk/engines/sign-ins/{}/token", started.id),
            Some(serde_json::json!({"code": DEVIN_TOKEN})),
        )
        .await;
        assert_eq!(code, 409);
        // Held in the browser past the wait for it to say so: still waiting.
        tokio::time::sleep(Duration::from_millis(2600)).await;
        assert_eq!(
            state(started.id),
            EngineSignInState::browser(),
            "still waiting"
        );

        // Signed in there: done, and read again at once, as who.
        std::fs::write(dir.path().join("devin-approved"), "").unwrap();
        until(|| (state(started.id) == EngineSignInState::Done).then_some(())).await;
        assert!(matches!(
            devin_signed_in(&d),
            crate::engine::SignIn::In { who: Some(w), .. } if w == "kim@example.com"
        ));

        // The browser's answer never came: said in plain words, the CLI ended.
        std::fs::remove_file(dir.path().join("devin-approved")).unwrap();
        std::fs::remove_file(dir.path().join("devin-in")).unwrap();
        std::fs::write(dir.path().join("devin-no-code"), "").unwrap();
        let lost = d.start_engine_sign_in(Engine::Devin, false).unwrap();
        assert_eq!(devin_failed(&d, lost.id).await, sign_ins::DEVIN_NO_ANSWER);
        // A code to paste is offered beside it, as a field, not in words.
        assert_eq!(
            devin_instead(&d, lost.id).as_deref(),
            Some(sign_ins::DEVIN_PASTE_INSTEAD)
        );
        std::fs::remove_file(dir.path().join("devin-no-code")).unwrap();

        // Enter taken, then nothing, or something else: never in the
        // browser, and said plainly once it has waited long enough.
        for after in ["devin-silent", "devin-other"] {
            std::fs::write(dir.path().join(after), "").unwrap();
            let _ = std::fs::remove_file(dir.path().join("got-key"));
            let stalled = d.start_engine_sign_in(Engine::Devin, false).unwrap();
            let why = until(|| match state(stalled.id) {
                EngineSignInState::Failed { why, .. } => Some(why),
                EngineSignInState::Browser { .. } => panic!("{after}: in the browser"),
                _ => None,
            })
            .await;
            assert_eq!(why, sign_ins::DEVIN_ASKED_UNKNOWN, "{after}");
            assert_eq!(
                devin_instead(&d, stalled.id).as_deref(),
                Some(sign_ins::DEVIN_PASTE_INSTEAD),
                "{after}"
            );
            assert_eq!(key(), "\\r", "{after}: Enter was pressed");
            std::fs::remove_file(dir.path().join(after)).unwrap();
        }

        // A picker Desk doesn't know: never answered, and said plainly.
        for changed in [
            String::from_utf8(DEVIN_PICKER.to_vec())
                .unwrap()
                .replace("1 Log in with browser", "1 Log in with Windsurf"),
            String::from_utf8(DEVIN_PICKER.to_vec())
                .unwrap()
                .replace(" \u{276d} 1 Log", "   1 Log")
                .replace("   3 Log", " \u{276d} 3 Log"),
        ] {
            std::fs::write(dir.path().join("picker.bin"), changed).unwrap();
            let _ = std::fs::remove_file(dir.path().join("got-key"));
            let asked = d.start_engine_sign_in(Engine::Devin, false).unwrap();
            assert_eq!(
                devin_failed(&d, asked.id).await,
                sign_ins::DEVIN_ASKED_UNKNOWN
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(key(), "", "no key was pressed for it");
        }

        // With no browser, a page on another host is never shown.
        let lookalike = String::from_utf8(DEVIN_MANUAL.to_vec())
            .unwrap()
            .replace("app.devin.ai", "app.devin.ai.evil.example");
        std::fs::write(dir.path().join("manual.bin"), lookalike).unwrap();
        let manual = d.start_engine_sign_in(Engine::Devin, true).unwrap();
        assert_eq!(
            devin_failed(&d, manual.id).await,
            sign_ins::DEVIN_PAGE_UNKNOWN
        );
        // Nothing is offered beside a failure that offers nothing.
        assert_eq!(devin_instead(&d, manual.id), None);
        assert!(
            d.start_engine_sign_in(Engine::Gemini, false).is_err(),
            "Gemini signs in another way"
        );
    })
    .await;
}

#[test]
fn a_sign_ins_page_is_never_caught_under_a_folder_others_may_write_to() {
    let dir = tempfile::tempdir().unwrap();
    // One of the person's own that others could write to is closed to them first.
    let open = dir.path().join("open-to-all");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
    drop(super::accounts::Relay::new(&open).unwrap());
    assert_eq!(
        std::fs::metadata(&open).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // Someone else's (the system's own `/`) is never used.
    assert!(super::accounts::Relay::new(Path::new("/")).is_err());
    let mine = dir.path().join("mine");
    let relay = super::accounts::Relay::new(&mine).unwrap();
    let browser = std::fs::metadata(relay.browser()).unwrap();
    assert_eq!(browser.permissions().mode() & 0o777, 0o700);
    let folder = std::fs::metadata(relay.browser().parent().unwrap()).unwrap();
    assert_eq!(folder.permissions().mode() & 0o777, 0o700);
}

#[tokio::test]
async fn a_working_session_switches_after_its_turn_and_one_on_its_limit_carries_on() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, account_options(dir.path(), keys)).await;
        // The person's own moves: Desk moves nothing by itself.
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let personal = paste(&d, "Personal", OTHER, false).await;

        // Working: it moves once the turn ends.
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| r.state = SessionState::Working);
        let v = d.switch_account(s.id, Some(personal), None).await.unwrap();
        assert_eq!(v.account.as_ref().map(|a| a.id), Some(work));
        assert_eq!(v.switching_to.as_ref().map(|a| a.id), Some(personal));
        d.change(s.id, |r, _| {
            r.state = SessionState::Done;
            r.last_reply = Some("Fixed the race.".into());
        });
        let (env, args) = started(dir.path(), s.id, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(args.starts_with("--resume"), "{args}");
        assert_eq!(d.view(s.id).unwrap().switching_to, None);

        // Stopped on its limit: moved now, and told to carry on.
        for _ in 0..200 {
            if d.view(s.id).unwrap().live {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        stops_on_its_limit(&d, s.id).await;
        d.switch_account(s.id, Some(work), None).await.unwrap();
        let (env, args) = started(dir.path(), s.id, 2).await;
        assert_eq!(env["TOKEN_ON_FD"], GOOD);
        assert!(args.trim_end().ends_with("Continue"), "{args}");

        // Not running: its next start.
        d.stop(s.id, None).unwrap();
        for _ in 0..200 {
            if !d.view(s.id).unwrap().live {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let v = d.switch_account(s.id, None, None).await.unwrap();
        assert_eq!((v.account, v.live), (None, false));
    })
    .await;
}

#[tokio::test]
async fn a_removed_account_moves_its_sessions_to_the_default_at_their_next_start() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool.clone(), account_options(dir.path(), keys.clone())).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let personal = paste(&d, "Personal", OTHER, false).await;
        let s = d
            .create(session(dir.path(), Some(Some(personal))), None)
            .await
            .unwrap();
        d.remove_account(personal).await.unwrap();
        assert_eq!(keys.get(personal).unwrap(), None);
        // Still starting: it moves to Work once its turn is over.
        until(|| {
            d.view(s.id)
                .ok()?
                .switching_to
                .filter(|a| a.id == work)
                .map(drop)
        })
        .await;

        // No default left: the CLI's own sign-in.
        d.update_account(
            work,
            AccountPatch {
                name: None,
                is_default: Some(false),
            },
        )
        .await
        .unwrap();
        let t = d.create(session(dir.path(), None), None).await.unwrap();
        assert_eq!(t.account, None);

        // A token gone from the store: the session says so and doesn't start.
        keys.delete(work).unwrap();
        let gone = d
            .create(session(dir.path(), Some(Some(work))), None)
            .await
            .unwrap_err();
        assert!(gone.to_string().contains("sign it in again"), "{gone}");
        let work_view = d.accounts().into_iter().find(|a| a.id == work).unwrap();
        assert!(
            !work_view.signed_in,
            "seen gone at launch, without reading the store again"
        );
    })
    .await;
}

#[tokio::test]
async fn a_desk_that_keeps_no_accounts_starts_every_session_on_its_own_sign_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = account_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = None;
        let d = desk(pool, o).await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        assert_eq!(s.account, None);
        let (env, _) = started(dir.path(), s.id, 0).await;
        assert!(!env.contains_key(CLAUDE_TOKEN_ENV));
        assert!(!env.contains_key(crate::token_pipe::FD_ENV));
        assert_eq!(env["TOKEN_ON_FD"], "");
        assert_eq!(env["ANTHROPIC_API_KEY"], "sk-person-key");
        assert!(d
            .add_account(NewAccount {
                engine: Engine::Claude,
                name: "Work".into(),
                token: Some(GOOD.into()),
                make_default: false,
                remote: false,
            })
            .await
            .is_err());
    })
    .await;
}

#[test]
fn accounts_and_sign_ins_reach_desk_in_its_wire_shape() {
    let sign_in = crate::engine_accounts::SignInView {
        id: Uuid::nil(),
        engine: Engine::Claude,
        name: "Work".into(),
        state: SignInState::Code {
            url: Some("https://claude.ai/oauth/authorize".into()),
        },
        direct: Some(crate::engine_accounts::Direct {
            url: "https://claude.ai/oauth/authorize?redirect_uri=x".into(),
            port: 46009,
        }),
        direct_ready: true,
    };
    let event = serde_json::to_value(crate::model::DeskEvent::AccountSignIn {
        sign_in: sign_in.clone(),
    })
    .unwrap();
    assert_eq!(event["type"], "accountSignIn");
    assert_eq!(event["signIn"]["state"], "code");
    assert_eq!(event["signIn"]["url"], "https://claude.ai/oauth/authorize");
    // The page that comes back is never announced, only that it can be asked for.
    assert!(event["signIn"].get("direct").is_none());
    assert!(!event.to_string().contains("46009"));
    assert_eq!(event["signIn"]["directReady"], true);
    let added = serde_json::to_value(Added::SignIn { sign_in }).unwrap();
    assert_eq!(added["kind"], "signIn");
    assert_eq!(added["signIn"]["name"], "Work");
    let accounts = serde_json::to_value(crate::model::DeskEvent::Accounts {
        accounts: vec![],
        needs: vec![],
        auto_switch: true,
        problems: vec![],
        own_plan_key: None,
    })
    .unwrap();
    assert_eq!(accounts["type"], "accounts");
    assert_eq!(accounts["autoSwitch"], true);
}

/// Two sessions on Work, the default, both running.
async fn two_on_work(d: &Desk, dir: &Path) -> (Uuid, Uuid, Uuid, Uuid) {
    two_on(d, dir, GOOD).await
}

/// [`two_on_work`], Work signed in with `token`.
async fn two_on(d: &Desk, dir: &Path, token: &str) -> (Uuid, Uuid, Uuid, Uuid) {
    let work = paste(d, "Work", token, true).await;
    let personal = paste(d, "Personal", OTHER, false).await;
    let a = d.create(session(dir, None), None).await.unwrap();
    let b = d.create(session(dir, None), None).await.unwrap();
    started(dir, a.id, 0).await;
    started(dir, b.id, 0).await;
    for id in [a.id, b.id] {
        d.change(id, |r, _| r.state = SessionState::Idle);
    }
    (work, personal, a.id, b.id)
}

/// Session `id`'s turn ends on its plan's limit, as Claude Code reports it.
async fn stops_on_its_limit(d: &Desk, id: Uuid) {
    d.change(id, |r, _| r.state = SessionState::Working);
    let said = "You've hit your usage limit · resets Fri 9am";
    let stop = crate::claude::Hook::StopFailure {
        transcript: None,
        reply: Some(said.into()),
        failure: crate::limit::of_stop_failure("rate_limit", Some(said)),
        background: None,
    };
    d.apply_hook(id, stop, None).await;
}

async fn until<T>(mut f: impl FnMut() -> Option<T>) -> T {
    for _ in 0..400 {
        if let Some(v) = f() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never came about");
}

#[tokio::test]
async fn an_account_at_its_limit_asks_to_switch_all_and_asks_back_once_it_resets() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        // The person's own moves: Desk moves nothing by itself.
        d.set_auto_switch(false).await.unwrap();
        let (work, personal, a, b) = two_on_work(&d, dir.path()).await;
        assert!(d.account_needs().is_empty());
        stops_on_its_limit(&d, a).await;
        let need = until(|| d.account_needs().into_iter().next()).await;
        let AccountNeed::Limit {
            id,
            from,
            to,
            sessions,
            ..
        } = need.clone()
        else {
            panic!("{need:?}");
        };
        assert_eq!(
            (from.id, to.id, sessions.len()),
            (Some(work), Some(personal), 2)
        );
        // Not now: put off while it stands.
        d.put_off(&id);
        assert!(d.account_needs().is_empty());
        d.0.state.lock().put_off.clear();

        // Switch all: the one stopped on its limit carries on, the idle one
        // restarts, both on Personal.
        let done = d
            .switch_all(
                Engine::Claude,
                Some(work),
                Some(personal),
                crate::crew::By::you(),
            )
            .await
            .unwrap();
        assert_eq!(done.now.len(), 2, "{done:?}");
        let (env, args) = started(dir.path(), a, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(args.trim_end().ends_with("Continue"), "{args}");
        let (env, args) = started(dir.path(), b, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(!args.contains("Continue"), "{args}");
        until(|| d.view(a).ok().filter(|v| v.live).map(drop)).await;
        until(|| d.view(b).ok().filter(|v| v.live).map(drop)).await;
        assert!(d.account_needs().is_empty(), "nothing left on Work");
        for id in [a, b] {
            d.change(id, |r, _| r.state = SessionState::Idle);
        }

        // Long since, nothing read of Work: not known to have reset, so
        // nobody is asked back.
        d.0.state
            .lock()
            .standing
            .get_mut(&Some(work))
            .unwrap()
            .hit_at = Some(chrono::Utc::now() - chrono::Duration::hours(6));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(d.account_needs().is_empty(), "{:?}", d.account_needs());
        // Work reads with room again: asked back, never switched back alone.
        d.0.state
            .lock()
            .standing
            .get_mut(&Some(work))
            .unwrap()
            .read_at = Some(chrono::Utc::now());
        d.0.state
            .lock()
            .standing
            .get_mut(&Some(work))
            .unwrap()
            .windows = vec![crate::usage::LimitWindow {
            used_percent: 10.0,
            resets_at: Some(chrono::Utc::now() + chrono::Duration::hours(3)),
            minutes: 300,
        }];
        let need = until(|| d.account_needs().into_iter().next()).await;
        assert!(
            matches!(&need, AccountNeed::Reset { account, from, sessions, .. }
                if account.id == Some(work) && from.id == Some(personal) && sessions.len() == 2),
            "{need:?}"
        );
        assert_eq!(d.view(a).unwrap().account.map(|x| x.id), Some(personal));
        d.switch_all(
            Engine::Claude,
            Some(personal),
            Some(work),
            crate::crew::By::you(),
        )
        .await
        .unwrap();
        assert!(d.account_needs().is_empty());
    })
    .await;
}

#[tokio::test]
async fn with_switch_automatically_on_desk_moves_them_itself_and_never_when_all_are_full() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool.clone(),
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let (work, personal, a, b) = two_on_work(&d, dir.path()).await;
        // Both full: when each resets, and nothing moves.
        d.0.state
            .lock()
            .standing
            .entry(Some(personal))
            .or_default()
            .hit_at = Some(chrono::Utc::now());
        d.set_auto_switch(true).await.unwrap();
        stops_on_its_limit(&d, a).await;
        let need = until(|| d.account_needs().into_iter().next()).await;
        assert!(matches!(need, AccountNeed::AllFull { .. }), "{need:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(d.view(b).unwrap().account.map(|x| x.id), Some(work));

        // Personal has room: Desk switches by itself.
        d.0.state.lock().standing.remove(&Some(personal));
        d.accounts_moved().await;
        let (env, _) = started(dir.path(), b, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert_eq!(d.view(b).unwrap().account.map(|x| x.id), Some(personal));

        // The choice is kept.
        drop(d);
        let back = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        assert!(back.auto_switch());
    })
    .await;
}

/// Claude Code's `StopFailure`, as 2.1.319 posts it: `said` is the error
/// as its terminal shows it.
fn stop_failure(transcript: &Path, said: &str) -> crate::claude::Hook {
    crate::claude::parse_hook(
        serde_json::json!({
            "session_id": "s1",
            "transcript_path": transcript,
            "cwd": "/w",
            "hook_event_name": "StopFailure",
            "error": "rate_limit",
            "last_assistant_message": said,
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap()
}

#[tokio::test]
async fn a_turn_stopped_by_its_plans_limit_moves_at_once_and_carries_on() {
    use crate::floor::Outcome;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let (work, personal, a, b) = two_on_work(&d, dir.path()).await;
        d.set_auto_switch(true).await.unwrap();

        // A 429 that isn't the plan's: the turn failed, nothing is full.
        let transcript = dir.path().join("a.jsonl");
        std::fs::write(&transcript, "").unwrap();
        d.apply_hook(a, crate::claude::Hook::Prompt("fix it".into()), None)
            .await;
        d.apply_hook(
            a,
            stop_failure(
                &transcript,
                "API Error: Request rejected (429) · This request would exceed your account's rate limit.",
            ),
            None,
        )
        .await;
        let v = d.view(a).unwrap();
        assert_eq!(v.state, SessionState::Done);
        assert_eq!(
            super::transition::finished(v.last_reply.as_deref().unwrap_or_default(), &v).0,
            Outcome::Failed
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(d.account_needs().is_empty());
        assert_eq!(d.view(a).unwrap().account.map(|x| x.id), Some(work));

        // The plan's own limit, mid-turn: no Stop comes, yet the turn is over
        // on its limit, and Desk moves both at once, this one told to carry
        // on.
        d.apply_hook(a, crate::claude::Hook::Prompt("fix it".into()), None)
            .await;
        assert_eq!(d.view(a).unwrap().failure, None, "asked again");
        assert_eq!(d.view(a).unwrap().state, SessionState::Working);
        // Claude Code writes the error to the transcript after the hook.
        d.apply_hook(
            a,
            stop_failure(&transcript, "You've hit your 5-hour limit · resets 9am (Europe/London)"),
            None,
        )
        .await;
        std::fs::write(&transcript, error_line(true)).unwrap();
        let (env, args) = started(dir.path(), a, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(told_desk_moved_it(&args), "{args}");
        let (env, args) = started(dir.path(), b, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(!args.contains("Continue"), "{args}");
        assert_eq!(d.view(a).unwrap().account.map(|x| x.id), Some(personal));
        // And Work is full until the moment Claude Code said.
        let reset = Some(resets_in_two_days());
        until(|| {
            d.0.state
                .lock()
                .standing
                .get(&Some(work))
                .and_then(|s| s.hit_until)
                .filter(|at| Some(*at) == reset)
        })
        .await;
    })
    .await;
}

/// Claude Code's API error line for a refused turn, as 2.1.319 writes it
/// after its StopFailure: the plan's own limit, or (`plan` false) a 429
/// that isn't.
fn error_line(plan: bool) -> String {
    if plan {
        r#"{"type":"assistant","isApiErrorMessage":true,"apiError":"usage_limit_reached","apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":RESETS,"rateLimitType":"seven_day"}},"quotaLimits":{"status":"rejected","resetsAt":RESETS,"rateLimitType":"seven_day"},"error":"rate_limit","message":{"content":[{"type":"text","text":"Request rejected (429)"}]}}"#.replace("RESETS", &resets_in_two_days().timestamp().to_string()) + "\n"
    } else {
        r#"{"type":"assistant","isApiErrorMessage":true,"apiError":null,"apiErrorParams":null,"quotaLimits":null,"error":"rate_limit","apiErrorStatus":429,"message":{"content":[{"type":"text","text":"API Error: Request rejected (429) · This request would exceed your account's rate limit."}]}}"#.to_string() + "\n"
    }
}

/// Claude Code's transcript line for an answer, written now.
fn answer_line(said: &str) -> String {
    let line = serde_json::json!({
        "type": "assistant",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "message": { "content": [{ "type": "text", "text": said }] },
    });
    format!("{line}\n")
}

#[tokio::test]
async fn an_answer_that_quotes_a_limit_marks_nothing_and_moves_nothing() {
    use crate::floor::Outcome;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let (work, personal, a, b) = two_on_work(&d, dir.path()).await;
        assert!(d.auto_switch());
        let transcript = dir.path().join("a.jsonl");
        for said in [
            // Another service's refusal.
            "The ticket isn't filed: Linear refused it with \"usage limit exceeded\".",
            // Claude Code's own notice, in the middle, on a line of its own,
            // and as the whole answer.
            "The log says \"You've hit your weekly limit · resets Fri 9am\", from Monday.",
            "It printed:\n\nYou've hit your 5-hour limit · resets 9am\n\nThat is handled now.",
            "You've hit your weekly limit · resets Fri 9am",
            "Claude AI usage limit reached",
            "You're out of extra usage · resets Dec 1, 12am (UTC)",
        ] {
            std::fs::write(&transcript, "").unwrap();
            d.apply_hook(a, crate::claude::Hook::Prompt("go".into()), None)
                .await;
            let stop = crate::claude::Hook::Stop {
                transcript: Some(transcript.display().to_string()),
                reply: Some(said.into()),
                background: None,
            };
            d.apply_hook(a, stop, None).await;
            std::fs::write(&transcript, answer_line(said)).unwrap();
            let v = d.view(a).unwrap();
            assert_eq!((v.state, &v.failure), (SessionState::Done, &None), "{said}");
            assert_eq!(
                super::transition::finished(said, &v).0,
                Outcome::Finished,
                "{said}"
            );
        }
        // Its call served: once that is filed, all it did to Work is heard.
        until(|| {
            let st = d.0.state.lock();
            st.standing.get(&Some(work)).and_then(|s| s.ok_at)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(d.0.state.lock().standing[&Some(work)].hit_at, None);
        assert!(d.account_needs().is_empty());
        for id in [a, b] {
            let v = d.view(id).unwrap();
            assert_eq!(v.account.map(|x| x.id), Some(work));
            assert_eq!(v.switching_to, None);
        }
        // Moved by the person, it isn't told to carry on.
        d.switch_account(a, Some(personal), None).await.unwrap();
        let (env, args) = started(dir.path(), a, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(!args.contains("Continue"), "{args}");
    })
    .await;
}

/// Two days from now, to the hour, as Claude Code's resets are.
fn resets_in_two_days() -> chrono::DateTime<chrono::Utc> {
    let at = chrono::Utc::now().timestamp() + 2 * 86_400;
    chrono::DateTime::from_timestamp(at - at % 3600, 0).unwrap()
}

#[tokio::test]
async fn a_limit_hit_while_background_work_runs_still_moves_the_session_at_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        // The person's own moves: Desk moves nothing by itself.
        d.set_auto_switch(false).await.unwrap();
        let (_, personal, a, _) = two_on_work(&d, dir.path()).await;
        // Asked to move while it works: it waits for the turn to end.
        d.apply_hook(
            a,
            crate::claude::Hook::Prompt("start the dev server".into()),
            None,
        )
        .await;
        d.apply_hook(a, crate::claude::Hook::SubagentStart("a471".into()), None)
            .await;
        let v = d.switch_account(a, Some(personal), None).await.unwrap();
        assert!(v.switching_to.is_some());
        let transcript = dir.path().join("a.jsonl");
        std::fs::write(&transcript, "").unwrap();
        // The plan's limit ends the turn with a sub-agent still running:
        // the Floor waits on it, the switch doesn't.
        d.apply_hook(
            a,
            stop_failure(&transcript, "You've hit your weekly limit · resets Fri 9am"),
            None,
        )
        .await;
        assert_eq!(
            d.view(a).unwrap().waiting_on(),
            1,
            "its work is still known"
        );
        let (env, args) = started(dir.path(), a, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(args.trim_end().ends_with("Continue"), "{args}");
    })
    .await;
}

#[tokio::test]
async fn the_transcript_decides_what_a_rate_limit_was() {
    use crate::floor::Outcome;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        // The person's own moves: Desk moves nothing by itself.
        d.set_auto_switch(false).await.unwrap();
        let (work, personal, a, b) = two_on_work(&d, dir.path()).await;
        let transcript = dir.path().join("a.jsonl");
        let full = |d: &Desk| {
            d.0.state
                .lock()
                .standing
                .get(&Some(work))
                .is_some_and(|s| s.full(chrono::Utc::now()).is_some())
        };

        // Words that read as the plan's, a line that says it wasn't: the
        // turn failed, and Work isn't full.
        std::fs::write(&transcript, "").unwrap();
        d.apply_hook(a, crate::claude::Hook::Prompt("go".into()), None)
            .await;
        d.apply_hook(a, stop_failure(&transcript, "You've hit your limit"), None)
            .await;
        assert!(full(&d));
        std::fs::write(&transcript, error_line(false)).unwrap();
        until(|| (!full(&d)).then_some(())).await;
        assert_eq!(
            d.view(a).unwrap().failure,
            Some(crate::limit::TurnFailure::Failed("rate_limit".into()))
        );

        // Words that don't, a line that says it was the plan's weekly
        // limit: full until its reset, and Desk moves them.
        std::fs::write(&transcript, "").unwrap();
        d.set_auto_switch(true).await.unwrap();
        d.apply_hook(a, crate::claude::Hook::Prompt("go".into()), None)
            .await;
        d.apply_hook(
            a,
            stop_failure(
                &transcript,
                "API Error: Request rejected (429) · rate limited",
            ),
            None,
        )
        .await;
        let v = d.view(a).unwrap();
        assert_eq!(
            super::transition::finished(v.last_reply.as_deref().unwrap_or_default(), &v).0,
            Outcome::Failed
        );
        // Not said while its transcript is still to say what it was.
        assert_eq!(v.failed, None);
        assert!(!full(&d));
        std::fs::write(&transcript, error_line(true)).unwrap();
        until(|| full(&d).then_some(())).await;
        let v = d.view(a).unwrap();
        assert!(v.failure.is_some_and(|f| f.limit().is_some()));
        assert_eq!(
            v.failed.as_deref(),
            Some("It stopped on its plan's usage limit")
        );
        let (env, args) = started(dir.path(), a, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(told_desk_moved_it(&args), "{args}");
        started(dir.path(), b, 1).await;
        assert_eq!(d.view(b).unwrap().account.map(|x| x.id), Some(personal));
        assert_eq!(
            d.0.state.lock().standing[&Some(work)].hit_until,
            Some(resets_in_two_days())
        );
    })
    .await;
}

#[tokio::test]
async fn a_session_elsewhere_whose_transcript_ends_on_a_429_that_isnt_the_plans_failed_and_fills_nothing(
) {
    use crate::floor::Outcome;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let (work, _, a, _) = two_on_work(&d, dir.path()).await;
        // As the scan of another terminal's transcript keeps it.
        let f = dir.path().join("t.jsonl");
        std::fs::write(&f, error_line(false)).unwrap();
        let failure = crate::transcript::read_tail(&f).unwrap().failure;
        assert_eq!(
            failure,
            Some(crate::limit::TurnFailure::Failed("rate_limit".into()))
        );
        d.change(a, |r, _| r.state = SessionState::Working);
        d.0.state.lock().turn_failures.insert(a, failure.unwrap());
        d.change(a, |r, _| {
            r.state = SessionState::Done;
            r.last_reply = Some(
                "API Error: Request rejected (429) · This request would exceed your account's rate limit."
                    .into(),
            );
        });
        let v = d.view(a).unwrap();
        assert_eq!(
            super::transition::finished(v.last_reply.as_deref().unwrap_or_default(), &v).0,
            Outcome::Failed
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(d.account_needs().is_empty());
        assert!(d
            .0
            .state
            .lock()
            .standing
            .get(&Some(work))
            .is_none_or(|s| s.hit_at.is_none()));
    })
    .await;
}

/// A session in another terminal, as Desk's scan reads it from the listing
/// and its transcript file: its login is marked full by the error Claude Code
/// marked there, and not by the same words in an answer.
#[tokio::test]
async fn a_session_elsewhere_fills_its_login_only_by_the_error_its_transcript_marks() {
    use std::io::Write;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("home/.claude/projects/-w");
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join("ext-limit.jsonl");
        std::fs::write(&transcript, "").unwrap();
        let mut o = signed_out_options(dir.path(), Arc::new(MemoryKeys::default()));
        std::fs::write(dir.path().join("signed-out"), "gmail").unwrap();
        let home = dir.path().join("home");
        o.env
            .insert("HOME".into(), home.to_string_lossy().into_owned());
        let d = desk(pool, o).await;
        d.read_engine_now(Engine::Claude).await;
        let listed = |status: &str| {
            let one = serde_json::json!([{
                "pid": std::process::id(), "cwd": "/w", "kind": "interactive",
                "sessionId": "ext-limit", "name": "elsewhere", "status": status,
            }]);
            crate::adopt::parse(one.to_string().as_bytes()).unwrap()
        };
        let writes = |line: String| {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            file.write_all(line.as_bytes()).unwrap();
        };
        let standing = |d: &Desk| Desk::standing_of(&d.0.state.lock(), None);
        d.reconcile_external(listed("busy")).await;
        let id = d
            .list()
            .into_iter()
            .find(|v| v.name == "elsewhere")
            .unwrap()
            .id;

        // Its turn ends on an answer that quotes the notice.
        let quoted = "You've hit your weekly limit · resets Fri 9am";
        writes(answer_line(quoted));
        d.reconcile_external(listed("idle")).await;
        let v = d.view(id).unwrap();
        assert_eq!((v.state, v.failure), (SessionState::Idle, None));
        assert_eq!(v.last_reply.as_deref(), Some(quoted), "it was read");
        assert_eq!(standing(&d).hit_at, None);

        // Its next one ends on the error itself.
        d.reconcile_external(listed("busy")).await;
        // Written at another time than the last, as the scan tells it changed.
        tokio::time::sleep(Duration::from_millis(50)).await;
        writes(error_line(true));
        d.reconcile_external(listed("idle")).await;
        assert!(d
            .view(id)
            .unwrap()
            .failure
            .is_some_and(|f| f.limit().is_some()));
        let full = standing(&d);
        assert_eq!(full.hit_until, Some(resets_in_two_days()));
        assert!(full.full(chrono::Utc::now()).is_some());
    })
    .await;
}

/// The hub's plan readings, as a test sees them: what each report was
/// kept as, and a window parser that takes `[{used, resets}]`.
#[derive(Default)]
struct Plans(
    parking_lot::Mutex<Vec<crate::usage::LocalAccount>>,
    /// What was forgotten: the account's ids, the reading's time, and when
    /// what was kept instead was taken.
    parking_lot::Mutex<Forgot>,
);

type Forgot = Vec<(
    Vec<String>,
    Option<chrono::DateTime<chrono::Utc>>,
    Option<chrono::DateTime<chrono::Utc>>,
)>;

impl crate::usage::PlanSink for Plans {
    fn local(
        &self,
        _: crate::usage::LocalPlan,
        _: serde_json::Value,
        account: crate::usage::LocalAccount,
    ) {
        self.0.lock().push(account);
    }
    fn windows(
        &self,
        _: crate::usage::LocalPlan,
        payload: &serde_json::Value,
    ) -> Vec<crate::usage::LimitWindow> {
        payload
            .as_array()
            .into_iter()
            .flatten()
            .map(|w| crate::usage::LimitWindow {
                used_percent: w["used"].as_f64().unwrap_or_default(),
                resets_at: w["resets"]
                    .as_str()
                    .and_then(|r| chrono::DateTime::parse_from_rfc3339(r).ok())
                    .map(|r| r.to_utc()),
                minutes: w["minutes"].as_u64().map_or(10_080, |m| m as u32),
            })
            .collect()
    }
    fn account_key(&self, _: crate::usage::LocalPlan, ids: &[String]) -> Option<String> {
        Some(format!("key:{}", ids.join(",")))
    }
    fn forget_local(
        &self,
        _: crate::usage::LocalPlan,
        account: crate::usage::LocalAccount,
        taken: Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
        instead: Option<(serde_json::Value, chrono::DateTime<chrono::Utc>)>,
    ) {
        self.1.lock().push((
            account.ids,
            taken.map(|(_, last)| last),
            instead.map(|(_, at)| at),
        ));
    }
}

#[tokio::test]
async fn a_full_weekly_window_reported_by_a_session_on_an_account_raises_its_need_and_is_that_accounts(
) {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        DeskStore::migrate(&pool).await.unwrap();
        let plans = Arc::new(Plans::default());
        let d = Desk::start(
            DeskStore::from_pool(pool),
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
            super::Floor {
                plans: Some(plans.clone()),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let (work, personal, a, _) = two_on_work(&d, dir.path()).await;
        let resets = (chrono::Utc::now() + chrono::Duration::days(2)).to_rfc3339();
        d.report_usage(
            serde_json::json!([{ "used": 100.0, "resets": resets }]),
            Some(a),
        );
        let need = until(|| d.account_needs().into_iter().next()).await;
        assert!(
            matches!(&need, AccountNeed::Limit { from, to, resets_at: Some(_), .. }
                if from.id == Some(work) && to.id == Some(personal)),
            "{need:?}"
        );
        // Kept as Work's reading, under the key its plan card is named by.
        let kept = plans.0.lock().clone();
        assert_eq!(
            kept.last().unwrap().ids,
            vec![format!("desk-account:{work}")]
        );
        let view = d.accounts().into_iter().find(|v| v.id == work).unwrap();
        assert_eq!(view.plan_key, Some(format!("key:desk-account:{work}")));
        // A report with room: Work isn't full any more.
        d.report_usage(
            serde_json::json!([{ "used": 20.0, "resets": resets }]),
            Some(a),
        );
        until(|| d.account_needs().is_empty().then_some(())).await;
    })
    .await;
}

#[tokio::test]
async fn a_session_never_moves_to_an_account_whose_sign_in_cant_be_read() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, account_options(dir.path(), keys.clone())).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let personal = paste(&d, "Personal", OTHER, false).await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| r.state = SessionState::Idle);
        keys.delete(personal).unwrap();
        let refused = d
            .switch_account(s.id, Some(personal), None)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("no longer in"), "{refused}");
        let v = d.view(s.id).unwrap();
        assert_eq!(
            (v.account.map(|a| a.id), v.switching_to, v.live),
            (Some(work), None, true)
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("env-"))
                .count(),
            1,
            "it was never stopped"
        );
        let problems = d.sign_in_problems();
        assert_eq!(problems.len(), 1);
        assert_eq!(
            (problems[0].account, problems[0].problem),
            (personal, crate::engine_accounts::SignInProblem::Gone)
        );
        // Added again: the problem clears once it reads.
        keys.set(
            personal,
            &crate::engine_accounts::AccountToken::new(OTHER).unwrap(),
        )
        .unwrap();
        d.switch_account(s.id, Some(personal), None).await.unwrap();
        assert!(d.sign_in_problems().is_empty());
    })
    .await;
}

#[tokio::test]
async fn switches_of_one_session_are_carried_out_one_at_a_time_the_latest_winning() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let personal = paste(&d, "Personal", OTHER, false).await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| r.state = SessionState::Working);
        // Asked three times while it works: one restart, on the last asked.
        d.switch_account(s.id, Some(personal), None).await.unwrap();
        d.switch_account(s.id, None, None).await.unwrap();
        d.switch_account(s.id, Some(personal), None).await.unwrap();
        let v = d.view(s.id).unwrap();
        assert_eq!(v.switching_to.map(|a| a.id), Some(personal));
        // The turn ends, and the after-turn and a racing switch meet.
        d.change(s.id, |r, _| {
            r.state = SessionState::Done;
            r.last_reply = Some("Done.".into());
        });
        let racing = d.drive_switch(s.id, None);
        let (env, _) = started(dir.path(), s.id, 1).await;
        racing.await.unwrap();
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let starts = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter_map(|e| {
                std::fs::read_to_string(e.path())
                    .ok()
                    .filter(|_| e.file_name().to_string_lossy().starts_with("env-"))
            })
            .filter(|env| env.contains(&format!("/{}.claude-hook", s.id.simple())))
            .count();
        assert_eq!(starts, 2, "started, then restarted once");
        assert_ne!(d.view(s.id).unwrap().account.map(|a| a.id), Some(work));
    })
    .await;
}

#[tokio::test]
async fn a_removed_accounts_running_sessions_say_so_and_move_to_the_default() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let personal = paste(&d, "Personal", OTHER, false).await;
        let s = d
            .create(session(dir.path(), Some(Some(personal))), None)
            .await
            .unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| r.state = SessionState::Working);
        d.remove_account(personal).await.unwrap();
        let v = d.view(s.id).unwrap();
        assert_eq!(
            v.account.map(|a| a.name).as_deref(),
            Some("Personal (removed)")
        );
        assert_eq!(v.switching_to.map(|a| a.id), Some(work));
        d.change(s.id, |r, _| {
            r.state = SessionState::Done;
            r.last_reply = Some("Done.".into());
        });
        let (env, _) = started(dir.path(), s.id, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], GOOD);
        until(|| (d.view(s.id).ok()?.account?.id == work).then_some(())).await;
    })
    .await;
}

#[tokio::test]
async fn switch_all_and_auto_switch_never_pick_an_account_whose_sign_in_cant_be_read() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, key_options(dir.path(), keys.clone())).await;
        let (work, personal, a, b) = two_on_work(&d, dir.path()).await;
        keys.delete(personal).unwrap();
        // Switch all to it: refused before any session is stopped.
        let refused = d
            .switch_all(
                Engine::Claude,
                Some(work),
                Some(personal),
                crate::crew::By::you(),
            )
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("no longer in"), "{refused}");
        for s in [a, b] {
            let v = d.view(s).unwrap();
            assert_eq!((v.account.map(|x| x.id), v.live), (Some(work), true));
        }
        // The Floor says why, and the limit need offers nothing to move to.
        d.set_auto_switch(true).await.unwrap();
        stops_on_its_limit(&d, a).await;
        let needs = until(|| {
            let n = d.account_needs();
            n.iter()
                .any(|n| matches!(n, AccountNeed::AllFull { .. }))
                .then_some(n)
        })
        .await;
        assert!(
            needs.iter().any(
                |n| matches!(n, AccountNeed::SignIn { account, .. } if account.id == Some(personal))
            ),
            "{needs:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            d.view(b).unwrap().account.map(|x| x.id),
            Some(work),
            "auto-switch moved nothing"
        );
    })
    .await;
}

#[tokio::test]
async fn an_accounts_sign_in_is_handed_over_whole_and_said_nowhere_else() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool.clone(), account_options(dir.path(), keys.clone())).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let personal = paste(&d, "Personal", OTHER, false).await;

        let handed = d.hand_over_account(work).await.unwrap();
        assert_eq!(handed.token.expose(), GOOD);
        assert_eq!((handed.name.as_str(), handed.is_default), ("Work", true));
        // Its wire shape carries the token; its Debug never does.
        let wire = serde_json::to_value(&handed).unwrap();
        assert_eq!(wire["token"], GOOD);
        assert_eq!(wire["engine"], "claude");
        assert_eq!(wire["isDefault"], true);
        assert!(!format!("{handed:?}").contains("sk-ant"), "{handed:?}");
        let other = d.hand_over_account(personal).await.unwrap();
        assert_eq!((other.token.expose(), other.is_default), (OTHER, false));

        // Handing over moves nothing: the account and its token stay here.
        assert_eq!(keys.get(work).unwrap().unwrap().expose(), GOOD);
        assert!(d.accounts().iter().any(|a| a.id == work && a.signed_in));

        // Gone from the store: said, never an empty token.
        keys.delete(personal).unwrap();
        let gone = d.hand_over_account(personal).await.unwrap_err();
        assert!(gone.to_string().contains("sign it in again"), "{gone}");
        // No such account.
        assert!(d.hand_over_account(Uuid::new_v4()).await.is_err());
    })
    .await;
}

/// Keys that keep tokens but refuse to delete them.
#[derive(Default)]
struct StuckKeys(MemoryKeys);

impl Keys for StuckKeys {
    fn get(&self, account: Uuid) -> eyre::Result<Option<crate::engine_accounts::AccountToken>> {
        self.0.get(account)
    }
    fn set(&self, account: Uuid, token: &crate::engine_accounts::AccountToken) -> eyre::Result<()> {
        self.0.set(account, token)
    }
    fn delete(&self, _: Uuid) -> eyre::Result<()> {
        Err(eyre::eyre!("the keychain is locked"))
    }
    fn name(&self) -> &'static str {
        "the keychain"
    }
}

#[tokio::test]
async fn removing_an_account_says_so_when_its_sign_in_could_not_be_deleted() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = account_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = Some(Arc::new(StuckKeys::default()));
        let d = desk(pool.clone(), o).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let err = d.remove_account(work).await.unwrap_err();
        let said = err.to_string();
        assert!(
            said.contains("removed, but its sign-in couldn't be deleted from the keychain")
                && said.contains("the keychain is locked"),
            "{said}"
        );
        // Not a 2xx over the API, and the account itself is gone.
        let app = crate::api::sessions_router(d.clone(), crate::testing::allow_all());
        assert!(d.accounts().iter().all(|a| a.id != work));
        let again = paste(&d, "Again", OTHER, false).await;
        let (code, body) = api(&app, "DELETE", &format!("/api/desk/accounts/{again}"), None).await;
        assert_eq!(code, 409, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("keychain"),
            "{body}"
        );
    })
    .await;
}

pub(super) async fn api(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    use tower::ServiceExt;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", "Bearer hub-token")
                .header("content-type", "application/json")
                .body(body.map_or_else(axum::body::Body::empty, |b| {
                    axum::body::Body::from(b.to_string())
                }))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn only_the_hubs_own_token_is_handed_a_sign_in_and_only_once_a_minute() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool.clone(), account_options(dir.path(), keys)).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let uri = format!("/api/desk/accounts/{work}/hand-over");

        // A signed-in administrator (a system-admin JWT) is refused, and
        // being refused uses up nothing.
        let admin =
            crate::api::sessions_router(d.clone(), crate::testing::identified("acme-admin"));
        let (code, body) = api(&admin, "POST", &uri, None).await;
        assert_eq!(code, 403, "{body}");
        assert!(body.get("token").is_none(), "{body}");

        // The hub's own token is handed it, once.
        let gateway = crate::api::sessions_router(d.clone(), crate::testing::allow_all());
        let (code, body) = api(&gateway, "POST", &uri, None).await;
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["token"], GOOD);
        let (code, body) = api(&gateway, "POST", &uri, None).await;
        assert_eq!(code, 429, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("a minute"),
            "{body}"
        );
        assert!(body.get("token").is_none(), "{body}");

        // Another account has its own minute.
        let personal = paste(&d, "Personal", OTHER, false).await;
        let (code, _) = api(
            &gateway,
            "POST",
            &format!("/api/desk/accounts/{personal}/hand-over"),
            None,
        )
        .await;
        assert_eq!(code, 200);
    })
    .await;
}

/// A computer Claude Code was never logged in on (a machine of the
/// person's, before or after "Use this Mac's accounts").
fn signed_out_options(dir: &Path, keys: Arc<MemoryKeys>) -> Options {
    let mut o = account_options(dir, keys);
    let file = dir.join("signed-out");
    std::fs::write(&file, "").unwrap();
    o.env.insert(
        "SIGNED_OUT_HERE".into(),
        file.to_string_lossy().into_owned(),
    );
    o
}

/// A computer whose Claude Code is signed in with an API key: no plan of
/// its own for sessions to be moved to at a limit.
fn key_options(dir: &Path, keys: Arc<MemoryKeys>) -> Options {
    let o = signed_out_options(dir, keys);
    std::fs::write(dir.join("signed-out"), "key").unwrap();
    o
}

/// How often the CLI was asked about its own sign-in.
fn own_reads(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("own-reads")).map_or(0, |s| s.lines().count())
}

#[tokio::test]
async fn with_no_sign_in_of_its_own_a_session_starts_on_the_first_account_never_at_a_login() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, signed_out_options(dir.path(), keys.clone())).await;
        // As copying this Mac's accounts left them: none the default.
        let work = paste(&d, "Work", GOOD, false).await;
        let personal = paste(&d, "Personal", OTHER, false).await;

        // Absent: no default, and no sign-in here, so the first account.
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        assert_eq!(s.account.as_ref().map(|a| a.id), Some(work));
        let (env, _) = started(dir.path(), s.id, 0).await;
        assert_eq!(env["TOKEN_ON_FD"], GOOD, "signed in by Work's token");
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        assert!(matches!(
            d.sign_ins().of(Engine::Claude),
            crate::engine::SignIn::Out
        ));

        // `null` (this computer's sign-in, which it hasn't): Work too, and kept
        // as the session's for its readings and switches.
        let own = d
            .create(session(dir.path(), Some(None)), None)
            .await
            .unwrap();
        assert_eq!(own.account.as_ref().map(|a| a.id), Some(work));
        let (env, _) = started(dir.path(), own.id, 0).await;
        assert_eq!(env["TOKEN_ON_FD"], GOOD);

        // The default comes first, as a switch takes them.
        d.update_account(
            personal,
            AccountPatch {
                name: None,
                is_default: Some(true),
            },
        )
        .await
        .unwrap();
        let p = d
            .create(session(dir.path(), Some(None)), None)
            .await
            .unwrap();
        assert_eq!(p.account.as_ref().map(|a| a.id), Some(personal));
        let (env, _) = started(dir.path(), p.id, 0).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);

        // Work's sign-in gone: the next that reads.
        d.update_account(
            personal,
            AccountPatch {
                name: None,
                is_default: Some(false),
            },
        )
        .await
        .unwrap();
        keys.delete(work).unwrap();
        let next = d.create(session(dir.path(), None), None).await.unwrap();
        assert_eq!(next.account.as_ref().map(|a| a.id), Some(personal));

        // None reads: said plainly, and nothing starts.
        keys.delete(personal).unwrap();
        let none = d.create(session(dir.path(), None), None).await.unwrap_err();
        assert!(
            none.to_string()
                .contains("Claude Code isn't signed in on this computer, and none of its accounts"),
            "{none}"
        );
    })
    .await;
}

#[tokio::test]
async fn with_no_sign_in_of_its_own_the_first_account_switches_to_the_next_at_its_limit() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            signed_out_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, false).await;
        let personal = paste(&d, "Personal", OTHER, false).await;
        d.set_auto_switch(true).await.unwrap();
        let a = d.create(session(dir.path(), None), None).await.unwrap().id;
        let b = d.create(session(dir.path(), None), None).await.unwrap().id;
        started(dir.path(), a, 0).await;
        started(dir.path(), b, 0).await;
        for id in [a, b] {
            assert_eq!(d.view(id).unwrap().account.map(|x| x.id), Some(work));
            d.change(id, |r, _| r.state = SessionState::Idle);
        }
        // This computer's own sign-in is never a side to switch to.
        stops_on_its_limit(&d, a).await;
        let (env, args) = started(dir.path(), a, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(told_desk_moved_it(&args), "{args}");
        let (env, _) = started(dir.path(), b, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        for id in [a, b] {
            assert_eq!(d.view(id).unwrap().account.map(|x| x.id), Some(personal));
        }
        assert!(!d
            .account_needs()
            .iter()
            .any(|n| matches!(n, AccountNeed::Limit { to, .. } if to.id.is_none())));
    })
    .await;
}

#[tokio::test]
async fn after_copying_accounts_to_a_computer_never_logged_in_a_session_started_there_is_signed_in()
{
    // The whole path over the hub's routes, as Desk drives a machine's hub:
    // its engines read, the accounts posted as "Use this Mac's accounts"
    // posts them, then the new session dialog's start.
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            signed_out_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let hub = crate::api::sessions_router(d.clone(), crate::testing::allow_all());
        // Read as the hub reads its engines (every engine's at start; just
        // Claude Code's here).
        d.read_engine_now(Engine::Claude).await;
        let (code, engines) = api(&hub, "GET", "/api/desk/engines", None).await;
        assert_eq!(code, 200, "{engines}");
        let claude = engines
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["engine"] == "claude")
            .unwrap();
        assert_eq!(claude["signIn"]["state"], "out", "{claude}");
        for (name, token) in [("Work", GOOD), ("Personal", OTHER)] {
            let (code, body) = api(
                &hub,
                "POST",
                "/api/desk/accounts",
                Some(serde_json::json!({
                    "engine": "claude", "name": name, "token": token, "makeDefault": false,
                })),
            )
            .await;
            assert_eq!(code, 201, "{body}");
        }
        let (_, listed) = api(&hub, "GET", "/api/desk/accounts", None).await;
        let work = listed["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "Work")
            .unwrap()["id"]
            .clone();
        let cwd = dir.path().to_string_lossy().into_owned();
        // The dialog as it was (this computer's sign-in), and as it is now
        // (the first account), both signed in by Work.
        for account in [serde_json::Value::Null, work.clone()] {
            let (code, s) = api(
                &hub,
                "POST",
                "/api/desk/sessions",
                Some(serde_json::json!({
                    "engine": "claude", "name": "auth-fix", "cwd": cwd, "account": account,
                })),
            )
            .await;
            assert!(code == 200 || code == 201, "{code} {s}");
            assert_eq!(s["account"]["id"], work, "{s}");
            let id: Uuid = s["id"].as_str().unwrap().parse().unwrap();
            let (env, _) = started(dir.path(), id, 0).await;
            assert_eq!(env["TOKEN_ON_FD"], GOOD);
        }
    })
    .await;
}

#[tokio::test]
async fn a_login_since_the_last_read_is_honoured_at_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            signed_out_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, false).await;
        paste(&d, "Personal", OTHER, false).await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        assert_eq!(s.account.map(|a| a.id), Some(work));
        assert!(matches!(
            d.sign_ins().of(Engine::Claude),
            crate::engine::SignIn::Out
        ));

        // The person logs Claude Code in: the next session is on it, not
        // an hour later.
        std::fs::remove_file(dir.path().join("signed-out")).unwrap();
        let own = d.create(session(dir.path(), None), None).await.unwrap();
        assert_eq!(own.account, None);
        let (env, _) = started(dir.path(), own.id, 0).await;
        assert_eq!(env["TOKEN_ON_FD"], "");
        assert_eq!(env["ANTHROPIC_API_KEY"], "sk-person-key");
    })
    .await;
}

/// Desk restarted on a computer that says `said` of Claude Code's own
/// sign-in, with three sessions that ran on it to restore, and Work and
/// Personal kept from before.
async fn restored(
    pool: workforce_postgres::PostgresPool,
    dir: &Path,
    said: &str,
) -> (Desk, Vec<Uuid>, Uuid) {
    DeskStore::migrate(&pool).await.unwrap();
    let store = DeskStore::from_pool(pool.clone());
    let keys = Arc::new(MemoryKeys::default());
    let mut work = None;
    for (name, token) in [("Work", GOOD), ("Personal", OTHER)] {
        let a = crate::engine_accounts::Account {
            id: Uuid::new_v4(),
            engine: Engine::Claude,
            name: name.into(),
            is_default: false,
            created_at: chrono::Utc::now(),
        };
        store.put_account(&a).await.unwrap();
        keys.set(
            a.id,
            &crate::engine_accounts::AccountToken::new(token).unwrap(),
        )
        .unwrap();
        work.get_or_insert(a.id);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut ids = Vec::new();
    for n in 0..3 {
        let mut r = crate::store::tests::record_fixture(&format!("ran-{n}"));
        r.cwd = dir.to_string_lossy().into_owned();
        store.put(&r).await.unwrap();
        ids.push(r.id);
    }
    let mut o = signed_out_options(dir, keys);
    std::fs::write(dir.join("signed-out"), said).unwrap();
    o.restore = super::RestorePolicy::Auto;
    let d = Desk::start(store, o, Default::default(), CancellationToken::new())
        .await
        .unwrap();
    (d, ids, work.unwrap())
}

#[tokio::test]
async fn sessions_restored_on_a_computer_never_logged_in_ask_the_cli_once_and_start_on_the_first_account(
) {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, ids, work) = restored(pool, dir.path(), "out").await;
        for &id in &ids {
            let (env, _) = started(dir.path(), id, 0).await;
            assert_eq!(env["TOKEN_ON_FD"], GOOD);
            assert_eq!(d.view(id).unwrap().account.map(|a| a.id), Some(work));
        }
        assert_eq!(
            own_reads(dir.path()),
            1,
            "one look for all three, and the hub's own"
        );
    })
    .await;
}

#[tokio::test]
async fn a_sign_in_the_cli_says_nothing_readable_of_keeps_sessions_on_it_and_isnt_asked_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, ids, _) = restored(pool, dir.path(), "garbled").await;
        for &id in &ids {
            let (env, _) = started(dir.path(), id, 0).await;
            assert_eq!(env["TOKEN_ON_FD"], "", "no account's token");
            assert!(!env.contains_key(crate::token_pipe::FD_ENV));
            assert_eq!(d.view(id).unwrap().account, None);
        }
        assert!(matches!(
            d.sign_ins().of(Engine::Claude),
            crate::engine::SignIn::Unknown
        ));
        assert_eq!(own_reads(dir.path()), 1);
        // A new session isn't another look either.
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        assert_eq!(s.account, None);
        let (env, _) = started(dir.path(), s.id, 0).await;
        assert_eq!(env["TOKEN_ON_FD"], "");
        assert_eq!(own_reads(dir.path()), 1);
    })
    .await;
}

/// A computer whose Claude Code is signed in to a claude.ai account Claude
/// Code names (kim@example.com), with the hub's plan readings kept in
/// `plans`.
async fn signed_in_as_gmail(
    pool: workforce_postgres::PostgresPool,
    dir: &Path,
    plans: Arc<Plans>,
) -> Desk {
    DeskStore::migrate(&pool).await.unwrap();
    let o = signed_out_options(dir, Arc::new(MemoryKeys::default()));
    std::fs::write(dir.join("signed-out"), "gmail").unwrap();
    let d = Desk::start(
        DeskStore::from_pool(pool),
        o,
        super::Floor {
            plans: Some(plans),
            ..Default::default()
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    d.read_engine_now(Engine::Claude).await;
    d
}

fn gmail() -> crate::identity::Identity {
    crate::identity::Identity::of("org-gmail", "kim@example.com").unwrap()
}

/// Both windows of a plan, as a session reports them: `five` and `week`
/// used, resetting at `resets` (seconds from now, to the second).
fn both(five: f64, week: f64, resets: (i64, i64)) -> serde_json::Value {
    let at = |s: i64| {
        let now = chrono::Utc::now().timestamp();
        chrono::DateTime::from_timestamp(now - now % 60 + s, 0)
            .unwrap()
            .to_rfc3339()
    };
    serde_json::json!([
        { "used": five, "resets": at(resets.0), "minutes": 300 },
        { "used": week, "resets": at(resets.1), "minutes": 10_080 },
    ])
}

#[tokio::test]
async fn a_login_inside_a_session_files_what_it_reports_as_the_sign_in_it_runs_on_now() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, _) = two_on_work(&d, dir.path()).await;
        d.report_usage(both(10.0, 20.0, (3600, 86_400)), Some(a));
        assert_eq!(
            plans.0.lock().last().unwrap().ids,
            vec![format!("desk-account:{work}")]
        );
        // Signed in again inside it: what it reports is this computer's
        // sign-in's, never Work's.
        d.apply_hook(a, crate::claude::Hook::SignedIn, None).await;
        d.report_usage(both(50.0, 60.0, (7200, 172_800)), Some(a));
        assert_eq!(plans.0.lock().last().unwrap().ids, vec![gmail().plan_id()]);
        // And its limit is the sign-in's: the record still says Work for
        // its next start.
        stops_on_its_limit(&d, a).await;
        {
            let st = d.0.state.lock();
            assert!(st
                .own_standing
                .get(&gmail().key)
                .is_some_and(|s| s.hit_at.is_some()));
            assert!(st
                .standing
                .get(&Some(work))
                .is_none_or(|s| s.hit_at.is_none()));
        }
        assert_eq!(d.view(a).unwrap().account.map(|x| x.id), Some(work));
    })
    .await;
}

#[tokio::test]
async fn this_computers_sign_in_and_the_account_it_is_are_one_plan() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, personal, a, _) = two_on_work(&d, dir.path()).await;
        let own = d
            .create(session(dir.path(), Some(None)), None)
            .await
            .unwrap();
        started(dir.path(), own.id, 0).await;
        d.change(own.id, |r, _| r.state = SessionState::Idle);
        assert_eq!(d.view(own.id).unwrap().account, None);

        // The person says this computer is signed in to Work.
        d.link_own_sign_in(Some(work)).await.unwrap();
        let view = d.accounts().into_iter().find(|v| v.id == work).unwrap();
        let identity = view.identity.clone().unwrap();
        assert!(identity.this_computer);
        assert_eq!(identity.email.as_deref(), Some("kim@example.com"));
        assert_eq!(identity.linked_by, crate::identity::LinkedBy::Manual);
        // One card: the sign-in's readings and Work's are kept by one key.
        d.report_usage(both(10.0, 20.0, (3600, 86_400)), Some(own.id));
        d.report_usage(both(10.0, 20.0, (3600, 86_400)), Some(a));
        let kept = plans.0.lock().clone();
        assert_eq!(kept[kept.len() - 1].ids, kept[kept.len() - 2].ids);
        assert_eq!(view.plan_key, Some(format!("key:{}", gmail().plan_id())));

        // The sign-in's session at its limit is Work's: one standing, one
        // need, no fourth plan to move to.
        stops_on_its_limit(&d, own.id).await;
        let need = until(|| d.account_needs().into_iter().next()).await;
        let AccountNeed::Limit {
            from, to, sessions, ..
        } = &need
        else {
            panic!("{need:?}");
        };
        assert_eq!((from.id, to.id), (Some(work), Some(personal)));
        assert_eq!(sessions.len(), 3, "both of Work's and the sign-in's");
        assert!(sessions.contains(&own.id));
        assert!(!d.0.state.lock().standing.contains_key(&None));
        assert_eq!(d.account_needs().len(), 1);
    })
    .await;
}

#[tokio::test]
async fn an_account_whose_usage_matches_the_sign_in_is_linked_until_it_doesnt_and_never_over_the_person(
) {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool.clone(), dir.path(), plans.clone()).await;
        let (work, personal, a, b) = two_on_work(&d, dir.path()).await;
        d.switch_account(b, Some(personal), None).await.unwrap();
        let own = d
            .create(session(dir.path(), Some(None)), None)
            .await
            .unwrap();
        started(dir.path(), own.id, 0).await;
        let linked = |d: &Desk, id: Uuid| d.0.state.lock().links.get(&id).map(|l| l.by);

        // Empty plans look alike: never linked on them.
        for _ in 0..3 {
            d.report_usage(both(0.0, 0.0, (3600, 86_400)), Some(own.id));
            d.report_usage(both(0.0, 0.0, (3600, 86_400)), Some(a));
        }
        assert_eq!(linked(&d, work), None);
        // Personal resets at other moments: never it.
        d.report_usage(both(12.0, 30.0, (7200, 90_000)), Some(b));
        // Work's readings agree with the sign-in's twice.
        d.report_usage(both(12.0, 30.0, (3600, 86_400)), Some(a));
        d.report_usage(both(12.0, 30.0, (3600, 86_400)), Some(own.id));
        assert_eq!(linked(&d, work), None, "once isn't enough");
        tokio::time::sleep(Duration::from_millis(20)).await;
        d.report_usage(both(13.0, 30.0, (3600, 86_400)), Some(a));
        d.report_usage(both(13.0, 30.0, (3600, 86_400)), Some(own.id));
        assert_eq!(linked(&d, work), Some(crate::identity::LinkedBy::Usage));
        assert_eq!(linked(&d, personal), None);
        let view = d.accounts().into_iter().find(|v| v.id == work).unwrap();
        assert!(view.identity.is_some_and(|i| i.this_computer));
        // Kept across a restart.
        let mut kept = false;
        for _ in 0..200 {
            if d.0.store.account_links().await.unwrap().contains_key(&work) {
                kept = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(kept, "the link is kept");

        // A later reading that resets at another moment: not the same plan.
        d.report_usage(both(14.0, 30.0, (3600, 99_000)), Some(a));
        d.report_usage(both(14.0, 30.0, (3600, 86_400)), Some(own.id));
        assert_eq!(linked(&d, work), None);

        // What the person says holds, whatever the readings say.
        d.link_own_sign_in(Some(personal)).await.unwrap();
        d.report_usage(both(15.0, 31.0, (7200, 90_000)), Some(b));
        d.report_usage(both(15.0, 31.0, (3600, 86_400)), Some(own.id));
        assert_eq!(
            linked(&d, personal),
            Some(crate::identity::LinkedBy::Manual)
        );
        drop(d);
        let back = signed_in_as_gmail(pool, dir.path(), plans).await;
        assert_eq!(
            back.0.state.lock().links.get(&personal).map(|l| l.by),
            Some(crate::identity::LinkedBy::Manual)
        );
    })
    .await;
}

#[tokio::test]
async fn the_person_taking_a_sign_in_over_wins_whatever_write_of_it_is_still_pending() {
    use crate::identity::{Identity, Link, LinkedBy};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        let (work, personal, _, _) = two_on_work(&d, dir.path()).await;
        let identity = Identity {
            key: "the-sign-in".into(),
            email: Some("me@example.com".into()),
        };
        let link = |by| Link {
            identity: identity.clone(),
            by,
            at: chrono::Utc::now(),
        };
        let store = &d.0.store;
        // Work's link by usage is kept, and its removal is still pending.
        store
            .put_account_link(work, Some(&link(LinkedBy::Usage)))
            .await
            .unwrap();
        // The person takes the sign-in over: it is theirs, work's row gone.
        store
            .put_account_link(personal, Some(&link(LinkedBy::Manual)))
            .await
            .unwrap();
        // The pending removal, then a late write by usage, change nothing.
        store.put_account_link(work, None).await.unwrap();
        store
            .put_account_link(work, Some(&link(LinkedBy::Usage)))
            .await
            .unwrap();
        let kept = store.account_links().await.unwrap();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[&personal].by, LinkedBy::Manual);
        // Usage doesn't turn the person's own link on its account into its own.
        store
            .put_account_link(personal, Some(&link(LinkedBy::Usage)))
            .await
            .unwrap();
        assert_eq!(
            store.account_links().await.unwrap()[&personal].by,
            LinkedBy::Manual
        );
    })
    .await;
}

#[tokio::test]
async fn a_reading_of_another_account_never_ends_one_being_full_and_a_move_off_is_asked_back_once()
{
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans).await;
        let (work, personal, a, b) = two_on_work(&d, dir.path()).await;
        // Work stops on its weekly limit, resetting in two days.
        let resets = chrono::Utc::now() + chrono::Duration::days(2);
        stops_on_its_limit(&d, a).await;
        {
            let mut st = d.0.state.lock();
            let s = st.standing.get_mut(&Some(work)).unwrap();
            s.hit_until = Some(resets);
            s.hit_window = Some(10_080);
        }
        // Moved off it, twice over: one move, one need.
        for _ in 0..2 {
            d.switch_all(
                Engine::Claude,
                Some(work),
                Some(personal),
                crate::crew::By::you(),
            )
            .await
            .unwrap();
        }
        assert_eq!(d.0.state.lock().moved_off.len(), 1);
        until(|| d.view(a).ok().filter(|v| v.live).map(drop)).await;
        until(|| d.view(b).ok().filter(|v| v.live).map(drop)).await;

        // Room on Personal, and on this computer's sign-in (signed in again
        // inside one of them): neither is Work's, so Work is still full and
        // nobody is asked back.
        d.report_usage(both(5.0, 10.0, (3600, 86_400)), Some(b));
        d.apply_hook(a, crate::claude::Hook::SignedIn, None).await;
        d.report_usage(both(1.0, 2.0, (7200, 90_000)), Some(a));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            d.0.state.lock().standing[&Some(work)].full(chrono::Utc::now()),
            Some(Some(resets))
        );
        assert!(
            !d.account_needs()
                .iter()
                .any(|n| matches!(n, AccountNeed::Reset { .. })),
            "{:?}",
            d.account_needs()
        );
        // Work's own reading, its weekly window begun again: asked back,
        // once.
        {
            let mut st = d.0.state.lock();
            let s = st.standing.get_mut(&Some(work)).unwrap();
            s.read_at = Some(chrono::Utc::now());
            s.windows = vec![crate::usage::LimitWindow {
                used_percent: 3.0,
                resets_at: Some(resets + chrono::Duration::days(7)),
                minutes: 10_080,
            }];
        }
        let needs = until(|| {
            let n = d.account_needs();
            n.iter()
                .any(|n| matches!(n, AccountNeed::Reset { .. }))
                .then_some(n)
        })
        .await;
        let resets_asked = needs
            .iter()
            .filter(|n| matches!(n, AccountNeed::Reset { .. }))
            .count();
        assert_eq!(resets_asked, 1, "{needs:?}");
        let mut ids: Vec<&str> = needs.iter().map(|n| n.id()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), needs.len());
    })
    .await;
}

#[tokio::test]
async fn standing_and_moves_off_outlive_a_restart() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let o = || account_options(dir.path(), Arc::new(MemoryKeys::default()));
        let d = desk(pool.clone(), o()).await;
        let (work, personal, a, _) = two_on_work(&d, dir.path()).await;
        stops_on_its_limit(&d, a).await;
        until(|| d.account_needs().into_iter().next()).await;
        d.switch_all(
            Engine::Claude,
            Some(work),
            Some(personal),
            crate::crew::By::you(),
        )
        .await
        .unwrap();
        let kept = d.0.state.lock().standing[&Some(work)].clone();
        // Written once it changes.
        let mut written = false;
        for _ in 0..200 {
            d.keep_standing();
            let e = d.0.store.state(super::accounts::STANDING).await.unwrap();
            if e.is_some_and(|e| e.value["moves"].as_array().is_some_and(|m| m.len() == 1)) {
                written = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(written);
        drop(d);

        let back = desk(pool, o()).await;
        assert_eq!(back.0.state.lock().standing.get(&Some(work)), Some(&kept));
        assert_eq!(back.0.state.lock().moved_off.len(), 1);
        assert!(kept.full(chrono::Utc::now()).is_some());
        let _ = AccountNeed::AllFull {
            id: String::new(),
            engine: Engine::Claude,
            resets: vec![],
        };
    })
    .await;
}

#[tokio::test]
async fn a_session_in_a_terminal_of_its_own_on_a_full_plan_has_its_own_need() {
    use crate::engine_accounts::AccountNeed;
    use crate::model::{Approvals, Origin, SessionRecord, View};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        paste(&d, "Work", GOOD, true).await;
        let now = chrono::Utc::now();
        let id = Uuid::new_v4();
        d.save(SessionRecord {
            id,
            engine: Engine::Claude,
            view: View::Terminal,
            engine_version: None,
            approve_for_me: false,
            fast: false,
            model: None,
            account: None,
            name: "api-fix".into(),
            goal: String::new(),
            cwd: dir.path().to_string_lossy().into_owned(),
            branch: None,
            origin: Origin::External,
            state: SessionState::Working,
            approvals: Approvals::Desk,
            cli_session_id: Some("ext-1".into()),
            transcript: None,
            last_prompt: Some("fix it".into()),
            last_reply: None,
            external_pid: Some(1),
            restore_offer: false,
            terminal_id: None,
            display_name: None,
            asked: None,
            folder_chosen: Default::default(),
            created_at: now,
            updated_at: now,
        });
        assert!(d.account_needs().is_empty());
        // Its transcript ends on the plan's limit: its turn is over on it.
        d.0.state.lock().turn_failures.insert(
            id,
            crate::limit::TurnFailure::Limit(crate::limit::LimitHit {
                window: Some("five_hour".into()),
                resets_at: Some(now + chrono::Duration::hours(2)),
                at: None,
                model: None,
            }),
        );
        d.change(id, |r, _| {
            r.state = SessionState::Idle;
            r.last_reply = Some("You've hit your session limit · resets 9am".into());
        });
        let need = until(|| {
            d.account_needs()
                .into_iter()
                .find(|n| matches!(n, AccountNeed::InTerminal { .. }))
        })
        .await;
        let AccountNeed::InTerminal {
            session,
            name,
            account,
            resets_at,
            ..
        } = need
        else {
            unreachable!()
        };
        assert_eq!((session, name.as_str(), account.id), (id, "api-fix", None));
        assert!(resets_at.is_some());
        // Closed there: no longer anyone's need.
        d.change(id, |r, _| r.state = SessionState::Closed);
        assert!(!d
            .account_needs()
            .iter()
            .any(|n| matches!(n, AccountNeed::InTerminal { .. })));
    })
    .await;
}

#[tokio::test]
async fn which_account_this_computer_is_signed_in_to_is_asked_before_any_switch_depends_on_it() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        let (work, personal, _, _) = two_on_work(&d, dir.path()).await;
        d.set_auto_switch(true).await.unwrap();
        let own = d.create(session(dir.path(), Some(None)), None).await.unwrap();
        started(dir.path(), own.id, 0).await;
        d.change(own.id, |r, _| r.state = SessionState::Idle);
        // The sign-in's session at its limit, the sign-in unlinked: asked,
        // and nothing moves on a guess.
        stops_on_its_limit(&d, own.id).await;
        let need = until(|| d.account_needs().into_iter().next()).await;
        assert!(
            matches!(&need, AccountNeed::WhichSignIn { email: Some(e), .. } if e == "kim@example.com"),
            "{need:?}"
        );
        assert!(!d.account_needs().iter().any(|n| matches!(n, AccountNeed::Limit { from, .. } if from.id.is_none())));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(d.view(own.id).unwrap().account, None);
        // Answered: it is Personal. Its limit is Personal's now, and Desk
        // moves everything on it to Work.
        d.link_own_sign_in(Some(personal)).await.unwrap();
        // What the sign-in reported is Personal's now, with nothing copied.
        assert!(Desk::standing_of(&d.0.state.lock(), Some(personal))
            .full(chrono::Utc::now())
            .is_some());
        d.accounts_moved().await;
        assert!(!d
            .account_needs()
            .iter()
            .any(|n| matches!(n, AccountNeed::WhichSignIn { .. })));
        let (env, _) = started(dir.path(), own.id, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], GOOD);
        assert_eq!(d.view(own.id).unwrap().account.map(|x| x.id), Some(work));
    })
    .await;
}

/// What Desk passes a machine's hub of this Mac's accounts, read from the
/// Mac's view of them as Desk reads it.
fn standing_of(d: &Desk) -> Vec<crate::engine_accounts::StandingElsewhere> {
    let wire = serde_json::to_value(d.accounts()).unwrap();
    wire.as_array()
        .unwrap()
        .iter()
        .filter(|a| !a["standing"].is_null())
        .map(|a| {
            serde_json::from_value(serde_json::json!({
                "engine": a["engine"],
                "name": a["name"],
                "standing": a["standing"],
            }))
            .unwrap()
        })
        .collect()
}

#[tokio::test]
async fn a_machine_told_an_account_is_full_starts_new_sessions_on_the_next_and_says_when_all_are() {
    with_test_pool(build_pool, |mac_pool| async move {
        with_test_pool(build_pool, |machine_pool| async move {
            let mac_dir = tempfile::tempdir().unwrap();
            let machine_dir = tempfile::tempdir().unwrap();
            let mac = desk(
                mac_pool,
                account_options(mac_dir.path(), Arc::new(MemoryKeys::default())),
            )
            .await;
            // A machine never logged in to Claude Code, with this Mac's two
            // accounts copied to it.
            let machine = desk(
                machine_pool,
                signed_out_options(machine_dir.path(), Arc::new(MemoryKeys::default())),
            )
            .await;
            // What each tells the other alone: neither moves anything itself.
            mac.set_auto_switch(false).await.unwrap();
            machine.set_auto_switch(false).await.unwrap();
            let (_, _, a, _) = two_on_work(&mac, mac_dir.path()).await;
            paste(&machine, "Work", GOOD, true).await;
            let personal = paste(&machine, "Personal", OTHER, false).await;

            // Work is full on the Mac; the machine is told.
            stops_on_its_limit(&mac, a).await;
            until(|| {
                mac.0
                    .state
                    .lock()
                    .standing
                    .values()
                    .any(|s| s.hit_at.is_some())
                    .then_some(())
            })
            .await;
            machine
                .learn_standing(standing_of(&mac), Some(chrono::Utc::now()))
                .await;
            let s = machine
                .create(session(machine_dir.path(), None), None)
                .await
                .unwrap();
            assert_eq!(s.account.map(|x| x.id), Some(personal));
            let (env, _) = started(machine_dir.path(), s.id, 0).await;
            assert_eq!(env["TOKEN_ON_FD"], OTHER);
            // Told again: nothing new, nothing changes.
            assert_eq!(
                machine
                    .learn_standing(standing_of(&mac), Some(chrono::Utc::now()))
                    .await,
                0
            );

            // Both full: said plainly, and nothing starts.
            {
                let mut st = machine.0.state.lock();
                let work = st
                    .standing
                    .iter()
                    .find(|(_, s)| s.hit_at.is_some())
                    .unwrap()
                    .1
                    .clone();
                st.standing.insert(Some(personal), work);
            }
            let refused = machine
                .create(session(machine_dir.path(), None), None)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains("every Claude Code account here is at its plan limit")
                    && refused.contains("Work")
                    && refused.contains("Personal"),
                "{refused}"
            );
        })
        .await;
    })
    .await;
}

/// How many times session `id` was started.
fn starts(dir: &Path, id: Uuid) -> usize {
    let hook = format!("/{}.claude-hook", id.simple());
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("env-"))
        .filter(|e| std::fs::read_to_string(e.path()).is_ok_and(|env| env.contains(&hook)))
        .count()
}

#[tokio::test]
async fn a_switch_waiting_on_a_rate_limit_waits_for_its_transcript_and_carries_on_at_the_limit() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        // The person's own moves: Desk moves nothing by itself.
        d.set_auto_switch(false).await.unwrap();
        let (_, personal, a, _) = two_on_work(&d, dir.path()).await;
        d.apply_hook(a, crate::claude::Hook::Prompt("go".into()), None)
            .await;
        d.switch_account(a, Some(personal), None).await.unwrap();
        let transcript = dir.path().join("a.jsonl");
        std::fs::write(&transcript, "").unwrap();
        // Words that don't say the plan's: not moved on them alone.
        d.apply_hook(
            a,
            stop_failure(
                &transcript,
                "API Error: Request rejected (429) · rate limited",
            ),
            None,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            starts(dir.path(), a),
            1,
            "it waits for the transcript's word"
        );
        // The transcript says the plan's limit: moved, and carries on.
        std::fs::write(&transcript, error_line(true)).unwrap();
        let (env, args) = started(dir.path(), a, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(args.trim_end().ends_with("Continue"), "{args}");
    })
    .await;
}

#[tokio::test]
async fn a_refusal_read_as_not_the_plans_undoes_only_its_own_sessions_stop() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        // The person's own moves: Desk moves nothing by itself.
        d.set_auto_switch(false).await.unwrap();
        let (work, _, a, b) = two_on_work(&d, dir.path()).await;
        let full = |d: &Desk| {
            d.0.state
                .lock()
                .standing
                .get(&Some(work))
                .is_some_and(|s| s.full(chrono::Utc::now()).is_some())
        };
        // B truly stops on Work's limit.
        stops_on_its_limit(&d, b).await;
        until(|| full(&d).then_some(())).await;
        let genuine = d.0.state.lock().standing[&Some(work)].hit_at;
        tokio::time::sleep(Duration::from_millis(5)).await;
        // A's words read as the limit; its transcript then says otherwise.
        let transcript = dir.path().join("a.jsonl");
        std::fs::write(&transcript, "").unwrap();
        d.apply_hook(a, crate::claude::Hook::Prompt("go".into()), None)
            .await;
        d.apply_hook(a, stop_failure(&transcript, "You've hit your limit"), None)
            .await;
        assert_ne!(d.0.state.lock().standing[&Some(work)].hit_at, genuine);
        std::fs::write(&transcript, error_line(false)).unwrap();
        until(|| {
            matches!(
                d.view(a).ok()?.failure,
                Some(crate::limit::TurnFailure::Failed(_))
            )
            .then_some(())
        })
        .await;
        // B's stop stands: Work is still full, as B left it.
        assert!(full(&d));
        assert_eq!(d.0.state.lock().standing[&Some(work)].hit_at, genuine);
    })
    .await;
}

/// This computer's Claude Code signs in as `who` now (`gmail`, `star`).
async fn cli_signs_in_as(d: &Desk, dir: &Path, who: &str) {
    std::fs::write(dir.join("signed-out"), who).unwrap();
    d.read_engine_now(Engine::Claude).await;
}

fn star() -> crate::identity::Identity {
    crate::identity::Identity::of("org-star", "kim@star.example").unwrap()
}

#[tokio::test]
async fn another_sign_ins_reading_never_stands_for_this_ones_and_linking_loses_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        let (work, _, _, _) = two_on_work(&d, dir.path()).await;
        let own = d
            .create(session(dir.path(), Some(None)), None)
            .await
            .unwrap();
        started(dir.path(), own.id, 0).await;
        let full = |d: &Desk, side: Option<Uuid>| {
            Desk::standing_of(&d.0.state.lock(), side)
                .full(chrono::Utc::now())
                .is_some()
        };
        // Gmail, the CLI's sign-in, stops on its limit.
        stops_on_its_limit(&d, own.id).await;
        assert!(full(&d, None));
        // The CLI signs in to another account: Gmail's stop isn't its.
        cli_signs_in_as(&d, dir.path(), "star").await;
        assert_eq!(Desk::own_key(&d.0.state.lock()), star().key);
        assert!(!full(&d, None), "another sign-in's limit");
        // Nothing but which account the new sign-in is.
        assert!(
            d.account_needs()
                .iter()
                .all(|n| matches!(n, crate::engine_accounts::AccountNeed::WhichSignIn { .. })),
            "{:?}",
            d.account_needs()
        );
        // Back on Gmail: full again, as it was.
        cli_signs_in_as(&d, dir.path(), "gmail").await;
        assert!(full(&d, None));
        // Linked to Work: Work reads full, from what the sign-in said; the
        // sign-in is no side of its own.
        d.link_own_sign_in(Some(work)).await.unwrap();
        assert!(full(&d, Some(work)));
        assert!(!Desk::effective_standing(&d.0.state.lock()).contains_key(&None));
        // Unlinked ("none of these"): Work is as it was alone, and the
        // sign-in keeps its own stop.
        d.link_own_sign_in(None).await.unwrap();
        assert!(!full(&d, Some(work)));
        assert!(full(&d, None));
    })
    .await;
}

#[tokio::test]
async fn none_of_these_holds_across_a_restart_and_usage_never_overrules_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool.clone(), dir.path(), plans.clone()).await;
        let (work, _, a, _) = two_on_work(&d, dir.path()).await;
        let own = d
            .create(session(dir.path(), Some(None)), None)
            .await
            .unwrap();
        started(dir.path(), own.id, 0).await;
        d.link_own_sign_in(None).await.unwrap();
        let mut kept = false;
        for _ in 0..200 {
            let e = d.0.store.state(super::identities::OWN_NONE).await.unwrap();
            if e.is_some_and(|e| e.value.as_array().is_some_and(|v| !v.is_empty())) {
                kept = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(kept);
        drop(d);
        let d = signed_in_as_gmail(pool, dir.path(), plans).await;
        assert!(d.0.state.lock().own_none.contains(&gmail().key));
        // Readings that agree, again and again: still not linked.
        for (n, used) in [(1, 12.5), (2, 13.5), (3, 14.5)] {
            d.report_usage(both(used, 30.0, (3600, 86_400)), Some(a));
            d.report_usage(both(used, 30.0, (3600, 86_400)), Some(own.id));
            let _ = n;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!d.0.state.lock().links.contains_key(&work));
    })
    .await;
}

#[tokio::test]
async fn a_reading_before_the_sign_in_is_read_waits_and_is_filed_as_whose_it_is() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        DeskStore::migrate(&pool).await.unwrap();
        let plans = Arc::new(Plans::default());
        let o = signed_out_options(dir.path(), Arc::new(MemoryKeys::default()));
        std::fs::write(dir.path().join("signed-out"), "gmail").unwrap();
        let d = Desk::start(
            DeskStore::from_pool(pool),
            o,
            super::Floor {
                plans: Some(plans.clone()),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        // Read before Desk asked Claude Code who it is: held.
        d.0.state.lock().own_read = false;
        d.report_usage(both(10.0, 20.0, (3600, 86_400)), None);
        assert!(plans.0.lock().is_empty());
        d.read_engine_now(Engine::Claude).await;
        d.own_identity_read(Some(Some(gmail())));
        assert_eq!(plans.0.lock().last().unwrap().ids, vec![gmail().plan_id()]);
    })
    .await;
}

#[tokio::test]
async fn a_sign_in_inside_a_session_holds_across_a_restart_until_it_starts_afresh() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool.clone(), dir.path(), plans.clone()).await;
        let (_, _, a, _) = two_on_work(&d, dir.path()).await;
        d.apply_hook(a, crate::claude::Hook::SignedIn, None).await;
        let mut kept = false;
        for _ in 0..200 {
            let e = d.0.store.state(super::identities::RELOGGED).await.unwrap();
            if e.is_some_and(|e| e.value.as_array().is_some_and(|v| v.len() == 1)) {
                kept = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(kept, "kept for the hub's next start");
        // Started afresh (on its account again): no longer.
        d.started_afresh(a);
        assert!(!d.0.state.lock().relogged.contains(&a));
    })
    .await;
}

#[tokio::test]
async fn only_the_current_keys_name_this_computers_cards() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        let (work, personal, _, _) = two_on_work(&d, dir.path()).await;
        let keys = d.current_plan_keys().unwrap();
        assert!(keys.contains(&format!("key:desk-account:{work}")));
        assert!(keys.contains(&format!("key:{}", gmail().plan_id())));
        assert_eq!(d.own_plan_key(), Some(format!("key:{}", gmail().plan_id())));
        d.remove_account(personal).await.unwrap();
        assert!(!d
            .current_plan_keys()
            .unwrap()
            .contains(&format!("key:desk-account:{personal}")));
    })
    .await;
}

#[tokio::test]
async fn a_machine_takes_standing_by_identity_else_name_and_only_times_that_can_be_right() {
    use crate::engine_accounts::{Standing, StandingElsewhere};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let machine = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&machine, "Work", GOOD, true).await;
        let personal = paste(&machine, "Personal", OTHER, false).await;
        let now = chrono::Utc::now();
        let full = |hit_at| Standing {
            hit_at: Some(hit_at),
            hit_until: Some(hit_at + chrono::Duration::days(30)),
            ..Default::default()
        };
        let told = |name: &str, identity: Option<&str>, standing: Standing| StandingElsewhere {
            engine: Engine::Claude,
            name: name.into(),
            identity: identity.map(str::to_string),
            standing,
        };
        // The Mac knows Work's identity, the machine doesn't: by name, its
        // reset bounded to a week, and the sender's clock (an hour behind)
        // read as this one.
        let sent = now - chrono::Duration::hours(1);
        assert_eq!(
            machine
                .learn_standing(vec![told(" work ", Some("k-work"), full(sent))], Some(sent))
                .await,
            1
        );
        let kept = machine.0.state.lock().standing[&Some(work)].clone();
        let hit = kept.hit_at.unwrap();
        assert!((hit - now).num_seconds().abs() < 5, "read on this clock");
        assert_eq!(kept.hit_until, Some(hit + chrono::Duration::days(7)));
        // Known there as another identity: never onto it.
        machine.0.state.lock().links.insert(
            personal,
            crate::identity::Link {
                identity: crate::identity::Identity {
                    key: "k-other".into(),
                    email: None,
                },
                by: crate::identity::LinkedBy::Manual,
                at: now,
            },
        );
        assert_eq!(
            machine
                .learn_standing(vec![told("Personal", Some("k-work"), full(now))], Some(now))
                .await,
            0
        );
        // From the future: refused.
        assert_eq!(
            machine
                .learn_standing(
                    vec![told(
                        "Personal",
                        Some("k-other"),
                        full(now + chrono::Duration::hours(1))
                    )],
                    Some(now)
                )
                .await,
            0
        );
        assert!(machine
            .0
            .state
            .lock()
            .standing
            .get(&Some(personal))
            .is_none_or(|s| s.hit_at.is_none()));
    })
    .await;
}

#[tokio::test]
async fn none_of_these_is_never_asked_again_and_the_sign_in_is_a_plan_of_its_own() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        let (work, personal, _, _) = two_on_work(&d, dir.path()).await;
        let own = d.create(session(dir.path(), Some(None)), None).await.unwrap();
        started(dir.path(), own.id, 0).await;
        d.change(own.id, |r, _| r.state = SessionState::Idle);
        d.link_own_sign_in(None).await.unwrap();
        stops_on_its_limit(&d, own.id).await;
        let need = until(|| d.account_needs().into_iter().next()).await;
        assert!(
            matches!(&need, AccountNeed::Limit { from, to, .. } if from.id.is_none() && to.id == Some(work)),
            "{need:?}"
        );
        assert!(!d
            .account_needs()
            .iter()
            .any(|n| matches!(n, AccountNeed::WhichSignIn { .. })));
        // Both accounts full, the sign-in with room again: a new session
        // naming none starts on it.
        let later = chrono::Utc::now() + chrono::Duration::days(1);
        {
            let mut st = d.0.state.lock();
            for id in [work, personal] {
                let s = st.standing.entry(Some(id)).or_default();
                s.hit_at = Some(chrono::Utc::now());
                s.hit_until = Some(later);
            }
            st.own_standing.clear();
        }
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        assert_eq!(s.account, None, "on this computer's own sign-in, another plan with room");
    })
    .await;
}

#[tokio::test]
async fn a_sign_in_claude_code_says_nothing_of_still_files_its_readings_with_their_time() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        DeskStore::migrate(&pool).await.unwrap();
        let plans = Arc::new(Plans::default());
        let o = signed_out_options(dir.path(), Arc::new(MemoryKeys::default()));
        std::fs::write(dir.path().join("signed-out"), "garbled").unwrap();
        let d = Desk::start(
            DeskStore::from_pool(pool),
            o,
            super::Floor {
                plans: Some(plans.clone()),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        d.0.state.lock().own_read = false;
        for _ in 0..(super::OWN_WAITING_MAX + 10) {
            d.report_usage(both(10.0, 20.0, (3600, 86_400)), None);
        }
        assert_eq!(
            d.0.state.lock().own_waiting.len(),
            super::OWN_WAITING_MAX,
            "held, but never without end"
        );
        let first = d.0.state.lock().own_waiting[0].2;
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Claude Code says nothing readable: filed all the same, under no
        // identity, at the time each came.
        d.read_engine_now(Engine::Claude).await;
        assert!(d.0.state.lock().own_read);
        assert!(d.0.state.lock().own_waiting.is_empty());
        assert_eq!(plans.0.lock().len(), super::OWN_WAITING_MAX);
        assert_eq!(
            d.0.state.lock().own_standing[""]
                .read_at
                .map(|t| t >= first),
            Some(true)
        );
        assert!(
            d.0.state.lock().own_standing[""].read_at
                < Some(chrono::Utc::now() - chrono::Duration::milliseconds(15))
        );
    })
    .await;
}

#[tokio::test]
async fn the_hubs_own_calls_are_offered_the_accounts_default_first_and_tell_desk_of_a_limit() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let (work, personal, _, _) = two_on_work(&d, dir.path()).await;
        let offered = d.pool_accounts();
        assert_eq!(
            offered,
            vec![(work, None, None), (personal, None, None)],
            "the default first, no token"
        );
        assert_eq!(
            d.pool_token(personal).map(|t| t.expose().to_string()),
            Some(OTHER.to_string())
        );
        assert_eq!(d.pool_token(Uuid::new_v4()), None);
        // A call of the hub's own refused on Work: full for Desk too, and
        // offered as such from then on.
        let until = chrono::Utc::now() + chrono::Duration::days(2);
        d.hub_cooling(work, until, chrono::Utc::now());
        let need = until_need(&d).await;
        assert!(
            matches!(&need, AccountNeed::Limit { from, .. } if from.id == Some(work)),
            "{need:?}"
        );
        assert_eq!(d.pool_accounts()[0].1, Some(until));
        // Told again, nothing new.
        d.hub_cooling(work, until - chrono::Duration::hours(1), chrono::Utc::now());
        assert_eq!(
            d.0.state.lock().standing[&Some(work)].hit_until,
            Some(until)
        );
    })
    .await;
}

#[tokio::test]
async fn a_hub_call_stopped_with_no_reset_said_holds_the_login_past_the_hubs_next_try() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", USAGE, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let now = chrono::Utc::now();
        let mins = chrono::Duration::minutes;
        let offered = |d: &Desk| d.pool_accounts()[1].1;
        // Tried again by the hub five minutes ago, and not heard of since.
        d.hub_cooling_unsaid(next, now - mins(5), now - mins(20));
        assert_eq!(offered(&d), None, "the hub's own calls try it as before");
        d.check_usage(None).await;
        assert_eq!(probes_on(dir.path(), USAGE), 0, "it may be the week's");
        let moved = d.switch_account(a, Some(next), None).await;
        assert!(matches!(moved, Err(DeskError::AtLimit(_))), "{moved:?}");
        assert_eq!(probes_on(dir.path(), USAGE), 0);
        // That try is throttled: nothing said of the limit.
        let held = work_standing(&d, next).at_limit(now);
        d.hub_passes_over(next, now + mins(1), now - mins(4));
        assert_eq!(work_standing(&d, next).at_limit(now), held);
        // Refused again: passed over until the hub's next try, no longer.
        d.hub_cooling_unsaid(next, now + mins(15), now);
        assert_eq!(offered(&d), Some(now + mins(15)));
        // A reset said is kept, whatever a later refusal leaves out.
        let week = now + chrono::Duration::days(3);
        d.hub_cooling(next, week, now);
        assert_eq!(offered(&d), Some(week));
        d.hub_cooling_unsaid(next, now + mins(16), chrono::Utc::now());
        assert_eq!(offered(&d), Some(week));
    })
    .await;
}

/// Step one of holding a login for one model: the hub's calls are told of
/// it, no session is moved off, and none is moved on until it ends.
#[tokio::test]
async fn a_login_the_hub_found_held_for_one_model_keeps_its_sessions_and_takes_no_more() {
    use workforce_common::model_limit::{ExtraUsage, ModelHold, ModelRoom, INCLUDED_WINDOW};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", USAGE, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let now = chrono::Utc::now();
        let mins = chrono::Duration::minutes;
        let hold = |at| ModelHold {
            model: "fable".into(),
            window: Some(INCLUDED_WINDOW.into()),
            until: now + chrono::Duration::days(3),
            said: true,
            at,
            over_at: None,
        };
        // On the login its sessions run on: they stay.
        assert!(d.hub_model_held(work, hold(now)));
        assert_eq!(d.pool_models(work).0, [hold(now)]);
        assert_eq!(d.pool_accounts()[0].1, None, "not full for other models");
        d.accounts_moved().await;
        assert_eq!(login_of(&d, a), Some(work));
        assert!(d.account_needs().is_empty());
        // On the other: no move lands there, and no check is made on it.
        assert!(d.hub_model_held(next, hold(now)));
        let before = probes_on(dir.path(), USAGE);
        let moved = d.switch_account(a, Some(next), None).await;
        assert!(matches!(moved, Err(DeskError::AtLimit(_))), "{moved:?}");
        assert_eq!(probes_on(dir.path(), USAGE), before);
        // A call on another model that served leaves the hub's hold.
        d.hub_served(next, now + mins(1));
        assert_eq!(d.pool_models(next).0.len(), 1);
        // One that shows room for it ends it, and what it said of extra
        // usage is kept until it is too old.
        let room = [ModelRoom {
            model: "fable",
            window: INCLUDED_WINDOW.into(),
            own: true,
        }];
        d.hub_reported(next, &room, Some(ExtraUsage::Off), now);
        assert_eq!(d.pool_models(next), (Vec::new(), ExtraUsage::Off));
        assert_eq!(work_standing(&d, next).at_limit(now), None);
        d.hub_reported(next, &[], None, now + mins(1));
        assert_eq!(
            work_standing(&d, next).extra_usage(now + mins(16)),
            ExtraUsage::Unknown,
            "a report without the field renews nothing"
        );
        // An account Desk doesn't have: the hub keeps the hold itself.
        assert!(!d.hub_model_held(Uuid::new_v4(), hold(now)));
        // Signed in again since: neither is known any more.
        work_standing_mut(&d, work, |s| s.signed_in_at = Some(now + mins(2)));
        assert_eq!(d.pool_models(work), (Vec::new(), ExtraUsage::Unknown));
    })
    .await;
}

/// A check Desk makes anyway reads extra usage with it.
#[tokio::test]
async fn a_check_of_a_login_says_whether_its_extra_usage_is_on() {
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let usage = paste(&d, "Usage", USAGE, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        d.check_usage(None).await;
        let read = |id| d.pool_models(id).1;
        assert_eq!(read(extra), ExtraUsage::On);
        assert_eq!(read(usage), ExtraUsage::Unknown, "its reports don't say");
    })
    .await;
}

/// A new session passes over a login held for one model, as moves do: it may
/// ask for that model. One the person starts on the login by name runs there,
/// and they are told what it may cost.
#[tokio::test]
async fn a_new_session_passes_over_a_login_held_for_one_model_unless_it_is_named() {
    use workforce_common::model_limit::{ModelHold, INCLUDED_WINDOW};
    // By the default's order, and in place of a sign-in the CLI hasn't.
    for asked in [None, Some(None)] {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(
                pool,
                signed_out_options(dir.path(), Arc::new(MemoryKeys::default())),
            )
            .await;
            let work = paste(&d, "Work", GOOD, true).await;
            let next = paste(&d, "Next", OTHER, false).await;
            let now = chrono::Utc::now();
            let hold = ModelHold {
                model: "fable".into(),
                window: Some(INCLUDED_WINDOW.into()),
                until: now + chrono::Duration::days(3),
                said: true,
                at: now,
                over_at: None,
            };
            assert!(d.hub_model_held(work, hold.clone()));
            let s = d.create(session(dir.path(), asked), None).await.unwrap();
            assert_eq!(s.account.map(|a| a.id), Some(next), "{asked:?}");

            // Each held: nothing starts, and it says for which model.
            assert!(d.hub_model_held(next, hold));
            let refused = d
                .create(session(dir.path(), asked), None)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains("Work (held for Fable, resets "),
                "{refused}"
            );

            // The person is warned, and starts it on their yes.
            let mine = || session(dir.path(), Some(Some(work)));
            let refused = d.create(mine(), Some(By::you())).await.unwrap_err();
            assert!(matches!(refused, DeskError::AtLimit(_)), "{refused:?}");
            let mut events = d.events();
            let agreed = By::you().agreeing(true);
            let s = d.create(mine(), Some(agreed)).await.unwrap();
            assert_eq!(s.account.map(|a| a.id), Some(work));
            let said = warnings(&mut events);
            assert_eq!(said.len(), 1, "{said:?}");
            assert!(
                said[0].contains("started on Work, which is held for Fable")
                    && said[0].contains("which is charged"),
                "{said:?}"
            );
        })
        .await;
    }
}

/// The only login with room is held for one model: sessions known to run
/// another go there, and the rest stay where they are, told of once.
#[tokio::test]
async fn a_full_logins_sessions_on_another_model_move_to_one_held_for_fable() {
    use crate::engine_accounts::AccountNeed;
    use crate::transcript::LastModel;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", USAGE, false).await;
        // One whose record says Opus, and one on Claude Code's default whose
        // replies do.
        let [a, b] = two_idle(&d, dir.path()).await;
        let [switched, unknown] = two_idle(&d, dir.path()).await;
        d.change(a, |r, _| r.model = Some("opus".into()));
        d.model_heard(b, LastModel::On("opus"));
        // Started on Fable and on Opus since: a move starts it on Fable.
        d.change(switched, |r, _| r.model = Some("fable".into()));
        d.model_heard(switched, LastModel::On("opus"));
        assert!(d.hub_model_held(next, held_for_fable()));
        let now = chrono::Utc::now();
        d.hub_cooling(work, now + chrono::Duration::hours(30), now);

        let need = until_need(&d).await;
        let AccountNeed::Limit { to, sessions, .. } = &need else {
            panic!("{need:?}");
        };
        assert_eq!(to.id, Some(next));
        let mut moves = sessions.clone();
        moves.sort();
        let mut expected = [a, b];
        expected.sort();
        assert_eq!(moves, expected);

        d.set_auto_switch(true).await.unwrap();
        until(|| (login_of(&d, a) == Some(next) && login_of(&d, b) == Some(next)).then_some(()))
            .await;
        until(|| matches!(d.account_needs()[..], [AccountNeed::AllFull { .. }]).then_some(()))
            .await;
        for id in [switched, unknown] {
            assert_eq!(login_of(&d, id), Some(work));
            let refused = d.switch_account(id, Some(next), None).await.unwrap_err();
            assert!(matches!(refused, DeskError::AtLimit(_)), "{refused:?}");
            assert!(
                refused
                    .to_string()
                    .contains("Next is held for Fable until ")
                    && refused.to_string().contains("which is charged"),
                "{refused}"
            );
        }
        // Another login with room, held for nothing: it takes them all.
        let third = paste(&d, "Third", OTHER, false).await;
        d.accounts_moved().await;
        for id in [switched, unknown] {
            until(|| (login_of(&d, id) == Some(third)).then_some(())).await;
        }
    })
    .await;
}

/// A move that waited for its turn to end is looked at again as it lands.
#[tokio::test]
async fn a_waiting_move_stays_when_its_login_was_held_for_its_model_meanwhile() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", USAGE, false).await;
        let [a, b] = two_idle(&d, dir.path()).await;
        for (id, model) in [(a, "fable"), (b, "opus")] {
            d.change(id, |r, _| {
                r.model = Some(model.into());
                r.state = SessionState::Working;
            });
            let v = d.switch_account(id, Some(next), None).await.unwrap();
            assert!(v.switching_to.is_some());
        }
        assert!(d.hub_model_held(next, held_for_fable()));
        for id in [a, b] {
            d.change(id, |r, _| r.state = SessionState::Idle);
            let _ = d.drive_switch(id, None).await;
        }
        until(|| (login_of(&d, b) == Some(next)).then_some(())).await;
        until(|| d.0.state.lock().switches.is_empty().then_some(())).await;
        assert_eq!(login_of(&d, a), Some(work));
    })
    .await;
}

/// An app that can't show the warning never puts a session on a login held
/// for its model; elsewhere its moves go on as before.
#[tokio::test]
async fn an_older_apps_move_onto_a_login_held_for_the_sessions_model_is_refused() {
    use super::MayCost;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", USAGE, false).await;
        let [a, b] = two_idle(&d, dir.path()).await;
        d.change(a, |r, _| r.model = Some("fable".into()));
        d.change(b, |r, _| r.model = Some("opus".into()));
        assert!(d.hub_model_held(next, held_for_fable()));
        let mut events = d.events();
        let older = MayCost::OlderApp;
        let done = d
            .switch_all_as(Engine::Claude, Some(work), Some(next), By::you(), older)
            .await
            .unwrap();
        assert_eq!(done.now, [b]);
        assert_eq!(login_of(&d, a), Some(work));
        let said = warnings(&mut events);
        assert!(
            said.iter()
                .any(|s| s.starts_with("Not moved as you asked: ") && s.contains("held for Fable")),
            "{said:?}"
        );
        // The person's own yes takes it there.
        let yes = MayCost::PersonSaidYes;
        d.switch_account_as(a, Some(next), Some(By::you()), yes)
            .await
            .unwrap();
        assert_eq!(login_of(&d, a), Some(next));
    })
    .await;
}

/// Session `id`'s turn ends on its login's limit for Fable.
async fn stops_on_fable(d: &Desk, id: Uuid) {
    d.change(id, |r, _| r.state = SessionState::Working);
    let resets = chrono::Utc::now() + chrono::Duration::days(2);
    let stop = crate::claude::Hook::StopFailure {
        transcript: None,
        reply: Some("It stopped on its limit for Fable.".into()),
        failure: crate::limit::TurnFailure::Limit(fable_stop(Some(resets))),
        background: None,
    };
    d.apply_hook(id, stop, None).await;
}

/// Waits until Desk has nothing more to do for its logins' needs.
async fn settled(d: &Desk) {
    d.accounts_moved().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(d.0.failing_over.lock().await);
}

/// Two logins with room, and three sessions on the first: two on Fable, one
/// on Opus. The second's extra usage as `extra` says, read `ago`.
async fn three_on_work(
    d: &Desk,
    dir: &Path,
    extra: workforce_common::model_limit::ExtraUsage,
    ago: chrono::Duration,
) -> (Uuid, Uuid, [Uuid; 3]) {
    let work = paste(d, "Work", GOOD, true).await;
    let next = paste(d, "Next", USAGE, false).await;
    let [a, b] = two_idle(d, dir).await;
    let [opus, spare] = two_idle(d, dir).await;
    d.stop(spare, None).unwrap();
    for (id, model) in [(a, "fable"), (b, "claude-fable-5-2"), (opus, "opus")] {
        d.change(id, |r, _| r.model = Some(model.into()));
    }
    work_standing_mut(d, next, |s| {
        s.signed_in_at = None;
        s.read_extra_usage(extra, chrono::Utc::now() - ago);
    });
    (work, next, [a, b, opus])
}

/// A stop on one model moves that session, and the others known to run the
/// model there, only to a login lately read with extra usage off.
#[tokio::test]
async fn a_stop_on_one_model_moves_its_sessions_only_where_extra_usage_is_off() {
    use workforce_common::model_limit::ExtraUsage as E;
    let mins = chrono::Duration::minutes;
    for (extra, ago, moves) in [
        (E::Off, mins(1), true),
        (E::On, mins(1), false),
        (E::Unknown, mins(1), false),
        (E::Off, mins(20), false),
    ] {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (d, _) = reading_desk(
                pool,
                key_options(dir.path(), Arc::new(MemoryKeys::default())),
            )
            .await;
            let (work, next, [a, b, opus]) = three_on_work(&d, dir.path(), extra, ago).await;
            let before = probes_on(dir.path(), USAGE);
            stops_on_fable(&d, a).await;
            if moves {
                for id in [a, b] {
                    until(|| (login_of(&d, id) == Some(next)).then_some(())).await;
                }
            }
            settled(&d).await;
            let on = match moves {
                true => next,
                false => work,
            };
            for id in [a, b] {
                assert_eq!(login_of(&d, id), Some(on), "{extra:?} {ago}");
            }
            assert_eq!(login_of(&d, opus), Some(work), "on another model");
            assert_eq!(work_standing(&d, work).full(chrono::Utc::now()), None);
            // With nobody at the Mac, no login was called for it.
            assert_eq!(probes_on(dir.path(), USAGE), before);
            let warned = d.switch_may_charge(a, next);
            assert_eq!(warned.is_some(), !moves, "{warned:?}");
            assert_eq!(d.switch_may_charge(opus, next), None);
            if !moves {
                assert!(warned.unwrap().ends_with(Desk::MAY_CHARGE));
                // Nor is it a boss's to move there, but the person may.
                let boss = By::manager("desk", "Desk", "");
                let refused = d.switch_account(a, Some(next), Some(boss)).await;
                assert!(matches!(refused, Err(DeskError::AtLimit(_))), "{refused:?}");
                d.switch_account(a, Some(next), Some(By::you()))
                    .await
                    .unwrap();
                assert_eq!(login_of(&d, a), Some(next));
            }
        })
        .await;
    }
}

/// A move for a model that waited for its turn goes by what is known as it
/// lands, not as it was made.
#[tokio::test]
async fn a_move_for_a_model_stays_when_extra_usage_is_on_as_it_lands() {
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, next, [a, b, _]) = three_on_work(&d, dir.path(), ExtraUsage::Off, ago).await;
        d.change(b, |r, _| r.state = SessionState::Working);
        stops_on_fable(&d, a).await;
        until(|| (login_of(&d, a) == Some(next)).then_some(())).await;
        until(|| d.view(b).unwrap().switching_to.map(|_| ())).await;
        d.hub_reported(next, &[], Some(ExtraUsage::On), chrono::Utc::now());
        d.change(b, |r, _| r.state = SessionState::Idle);
        let _ = d.drive_switch(b, None).await;
        until(|| d.0.state.lock().switches.is_empty().then_some(())).await;
        settled(&d).await;
        assert_eq!(login_of(&d, b), Some(work));
    })
    .await;
}

/// What Desk told the person of logins without room, of those `events`
/// holds.
fn told_full(
    events: &mut tokio::sync::broadcast::Receiver<crate::model::DeskEvent>,
) -> Vec<String> {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut said = Vec::new();
    loop {
        match events.try_recv() {
            Ok(crate::model::DeskEvent::Activity { event })
                if event.kind == crate::crew::Kind::LoginsFull =>
            {
                said.push(event.text.clone())
            }
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(_) => return said,
        }
    }
}

/// Where Desk doesn't move them by itself, it says once that the person may
/// and what it may cost; and once, when no login is left, that they can pick
/// another model. The sessions' own models stay as they are.
#[tokio::test]
async fn sessions_left_on_a_held_login_are_told_of_once_with_what_a_move_may_cost() {
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, next, [a, b, late]) = three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        let mut events = d.events();
        stops_on_fable(&d, a).await;
        settled(&d).await;
        settled(&d).await;
        let said = told_full(&mut events);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].starts_with("Work is at its limit for Fable, until ")
                && said[0].contains("You can move them to Next, but a turn there may be charged"),
            "{said:?}"
        );
        for says in [
            "Messages from Desk, bosses and agents to these sessions wait until the hold ends.",
            "Your own words still go in, but a turn there may be charged",
            "you can end it: sign in to Work again in Settings. What waits then goes in, and if \
             the hold was right it may be charged",
            "If the app doesn't offer that, remove Work there and add it again",
        ] {
            assert!(said[0].contains(says), "{says}: {said:?}");
        }
        // One on that model there since is told of alone, once.
        d.change(late, |r, _| r.model = Some("fable".into()));
        settled(&d).await;
        settled(&d).await;
        let mut told = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let crate::model::DeskEvent::Activity { event } = event {
                if event.kind == crate::crew::Kind::LoginsFull {
                    told.push(event.detail.as_ref().unwrap()["sessions"].clone());
                }
            }
        }
        assert_eq!(told, [serde_json::json!([late])]);
        // A first message that waits for one told of is said too, once.
        for text in ["carry on", "then run the tests"] {
            let tell = crate::line::Send::Tell {
                to: crate::line::Target::Session(b),
                text: text.into(),
                when: crate::line::When::Queue,
            };
            let boss = By::manager("desk", "Desk", "It should go on.");
            d.line_send(super::line::Sender::Overseer(boss), tell)
                .await
                .unwrap();
            d.line_pump(b).await;
            settled(&d).await;
        }
        let said = told_full(&mut events);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("On Fable there, with a message waiting: "),
            "{said:?}"
        );
        // The other login is held for it too: none is left.
        assert!(d.hub_model_held(next, held_for_fable()));
        settled(&d).await;
        settled(&d).await;
        let said = told_full(&mut events);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("no other login with room for Fable")
                && said[0].contains("pick another model")
                && said[0].contains("until "),
            "{said:?}"
        );
        for (id, model) in [(a, "fable"), (b, "claude-fable-5-2"), (late, "fable")] {
            assert_eq!(login_of(&d, id), Some(work));
            assert_eq!(d.view(id).unwrap().model.as_deref(), Some(model));
        }
    })
    .await;
}

/// With Desk's own moves turned off it moves nothing, a login where nothing
/// can be charged included, and says the person can.
#[tokio::test]
async fn with_its_own_moves_off_desk_only_offers_a_login_with_extra_usage_off() {
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, _, [a, b, _]) = three_on_work(&d, dir.path(), ExtraUsage::Off, ago).await;
        d.set_auto_switch(false).await.unwrap();
        let mut events = d.events();
        stops_on_fable(&d, a).await;
        settled(&d).await;
        let said = told_full(&mut events);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("You can move them to Next, where extra usage is off."),
            "{said:?}"
        );
        for id in [a, b] {
            assert_eq!(login_of(&d, id), Some(work));
        }
    })
    .await;
}

/// The person's own yes, to going on where it stopped or to a move there,
/// ends the hold at once. An old report doesn't bring it back; a new refusal
/// does.
#[tokio::test]
async fn the_persons_yes_to_a_held_model_ends_its_hold_until_it_is_refused_again() {
    use super::MayCost;
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, next, [a, b, opus]) = three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        let held = |login| {
            let now = chrono::Utc::now();
            work_standing(&d, login).model_bars(now).count()
        };
        let yes = MayCost::PersonSaidYes;
        let old = held_for_fable();
        assert!(d.hub_model_held(work, old.clone()));
        assert!(d.hub_model_held(next, held_for_fable()));
        // A session on another model says nothing of Fable's.
        d.switch_account_as(opus, Some(next), Some(By::you()), yes)
            .await
            .unwrap();
        assert_eq!((held(work), held(next)), (1, 1));
        // Going on where it is.
        d.switch_account_as(a, Some(work), Some(By::you()), yes)
            .await
            .unwrap();
        assert_eq!((held(work), held(next)), (0, 1));
        d.hub_model_held(work, old);
        assert_eq!(held(work), 0, "heard before the yes");
        // A move there.
        d.switch_account_as(b, Some(next), Some(By::you()), yes)
            .await
            .unwrap();
        assert_eq!(login_of(&d, b), Some(next));
        assert_eq!(held(next), 0);
        settled(&d).await;
        let mut events = d.events();
        stops_on_fable(&d, b).await;
        assert_eq!(held(next), 1);
        // Its yes is spent: it is told of again, as one stopped there anew.
        settled(&d).await;
        let said = told_full(&mut events);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].starts_with("Next is at its limit for Fable, until "),
            "{said:?}"
        );
    })
    .await;
}

/// Nothing but the person's own words starts a turn of a session that stays
/// on a login held for its model: not Desk's, a boss's or an agent's, typed,
/// on its line or with a restart. The person's yes ends that.
#[tokio::test]
async fn only_the_persons_words_go_into_a_session_on_a_login_held_for_its_model() {
    use super::MayCost;
    use crate::crew::Party;
    use crate::line::{LineKind, LineMessage, Wait};
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, _, [a, _, opus]) = three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        let boss = || By::manager("desk", "Desk", "It should go on.");
        d.prompt(a, "carry on", Some(boss())).unwrap();
        stops_on_fable(&d, a).await;
        settled(&d).await;
        let waits = |id, from| {
            let view = d.view(id).unwrap();
            let to = Party::session(&view);
            let m = LineMessage::new(from, to, LineKind::Tell, "carry on".into(), 0);
            d.line_gate(&view, &m)
        };
        // Nor Desk's or a boss's words that the person only set going.
        let accepted = By {
            suggestion_id: Some("s1".into()),
            ..By::you()
        };
        let desks = By::you().in_desks_words();
        for by in [None, Some(boss()), Some(desks), Some(accepted)] {
            let refused = d.prompt(a, "carry on", by).unwrap_err().to_string();
            assert!(
                refused.starts_with("Work is held for Fable until ")
                    && refused.contains(Desk::MAY_CHARGE),
                "{refused}"
            );
        }
        assert_eq!(waits(a, Party::desk()), Some(Wait::HeldModel));
        assert_eq!(waits(a, boss().party), Some(Wait::HeldModel));
        let view = d.view(a).unwrap();
        let to = Party::session(&view);
        let mut undone = LineMessage::new(Party::you(), to, LineKind::Tell, "go ahead".into(), 0);
        undone.words = Some(crate::given::Giver::Desk);
        assert_eq!(d.line_gate(&view, &undone), Some(Wait::HeldModel));
        let go_on = Some("carry on".to_string());
        let refused = d.restart(a, go_on, By::desk("it stopped")).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("held for Fable"), "{refused}");
        assert!(d.view(a).unwrap().live, "refused before it was stopped");
        // One on another model there goes on, as does the person.
        d.prompt(opus, "carry on", Some(boss())).unwrap();
        assert_ne!(waits(opus, Party::desk()), Some(Wait::HeldModel));
        assert_eq!(waits(a, Party::you()), None);
        d.prompt(a, "carry on", Some(By::you())).unwrap();

        let yes = MayCost::PersonSaidYes;
        d.switch_account_as(a, Some(work), Some(By::you()), yes)
            .await
            .unwrap();
        assert_ne!(waits(a, Party::desk()), Some(Wait::HeldModel));
    })
    .await;
}

/// What a transcript says of the model its session runs on: a reply from
/// `model`, or a `/model` typed after it.
fn replied_on(model: &str) -> String {
    serde_json::json!({ "type": "assistant", "message": {
        "model": model, "content": [{ "type": "text", "text": "Done." }] } })
    .to_string()
}

fn changed_model() -> String {
    serde_json::json!({ "type": "user", "message": {
        "role": "user", "content": "<command-name>/model</command-name>" } })
    .to_string()
}

/// A `/model` typed between turns, and a model not read yet after a restart
/// of the hub, are read from the transcript before what waits goes in, and
/// before a move lands.
#[tokio::test]
async fn the_model_is_read_again_before_a_turn_starts_on_a_login_held_for_one() {
    use crate::line::{Send, Target, Wait, When};
    use crate::transcript::LastModel;
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, next, [a, b, opus]) = three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        let says = |id: Uuid, lines: &[String]| {
            let path = dir.path().join(format!("{id}.jsonl"));
            std::fs::write(&path, lines.join("\n")).unwrap();
            d.change(id, |r, _| {
                r.transcript = Some(path.to_string_lossy().into_owned())
            });
        };
        let opus_reply = replied_on("claude-opus-5-6");
        // No record of a model: only its transcript says.
        d.change(a, |r, _| r.model = None);
        says(a, &[replied_on("claude-fable-5-2")]);
        says(opus, &[opus_reply.clone(), changed_model()]);
        d.model_heard(opus, LastModel::On("opus"));
        assert!(d.hub_model_held(work, held_for_fable()));

        // As right after a restart: a message waits, no model was heard.
        d.0.state.lock().last_models.remove(&a);
        let tell = Send::Tell {
            to: Target::Session(a),
            text: "carry on".into(),
            when: When::Queue,
        };
        let boss = By::manager("desk", "Desk", "It should go on.");
        let sent = d
            .line_send(super::line::Sender::Overseer(boss), tell)
            .await
            .unwrap();
        d.line_pump(a).await;
        let kept = d.0.store.line_message(sent.id).await.unwrap().unwrap();
        assert!(kept.waits(), "{kept:?}");
        let view = d.view(a).unwrap();
        assert_eq!(d.line_gate(&view, &kept), Some(Wait::HeldModel));
        let heard = d.0.state.lock().last_models.get(&a).copied();
        assert_eq!(heard, Some(LastModel::On("fable")));

        // Changed since its last reply: no longer known to be on Opus.
        d.hear_model(opus, None).await;
        let heard = d.0.state.lock().last_models.get(&opus).copied();
        assert_eq!(heard, Some(LastModel::Changed));

        // Nor is one moved onto a login held for what it may now run on.
        assert!(d.hub_model_held(next, held_for_fable()));
        d.change(b, |r, _| r.model = None);
        says(b, &[opus_reply, changed_model()]);
        d.model_heard(b, LastModel::On("opus"));
        let moved = d.switch_account(b, Some(next), Some(By::you())).await;
        assert!(matches!(moved, Err(DeskError::AtLimit(_))), "{moved:?}");
        assert_eq!(login_of(&d, b), Some(work));

        // With no hold nothing is read again.
        d.model_heard(opus, LastModel::On("opus"));
        work_standing_mut(&d, work, |s| s.model_holds.clear());
        d.hear_model(opus, None).await;
        let heard = d.0.state.lock().last_models.get(&opus).copied();
        assert_eq!(heard, Some(LastModel::On("opus")));
    })
    .await;
}

/// A session whose model isn't known may run on the one its login is held
/// for: words wait, and the person is told, until it replies on another. The
/// person's yes to what it may cost there lets them in, though its model
/// still isn't known.
#[tokio::test]
async fn words_wait_for_a_session_whose_model_isnt_known_on_a_held_login() {
    use super::MayCost;
    use crate::crew::Party;
    use crate::line::{LineKind, LineMessage, Send, Target, Wait, When};
    use crate::transcript::LastModel;
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, _, [a, b, _]) = three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        for id in [a, b] {
            d.change(id, |r, _| r.model = None);
        }
        let waits = |id, from| {
            let view = d.view(id).unwrap();
            let to = Party::session(&view);
            let m = LineMessage::new(from, to, LineKind::Tell, "carry on".into(), 0);
            d.line_gate(&view, &m)
        };
        let boss = || By::manager("desk", "Desk", "It should go on.");
        assert_eq!(waits(a, Party::desk()), None, "no hold");
        assert!(d.hub_model_held(work, held_for_fable()));
        settled(&d).await;
        let mut events = d.events();

        assert_eq!(waits(a, Party::desk()), Some(Wait::HeldModel));
        assert_eq!(waits(a, boss().party), Some(Wait::HeldModel));
        assert_eq!(waits(a, Party::you()), None);
        assert!(d.prompt(a, "carry on", Some(boss())).is_err());
        let go_on = Some("carry on".to_string());
        assert!(d.restart(a, go_on, boss()).await.is_err());
        assert!(d.view(a).unwrap().live, "refused before it was stopped");
        settled(&d).await;
        assert!(told_full(&mut events).is_empty(), "nothing waits yet");
        let tell = Send::Tell {
            to: Target::Session(a),
            text: "carry on".into(),
            when: When::Queue,
        };
        d.line_send(super::line::Sender::Overseer(boss()), tell)
            .await
            .unwrap();
        for _ in 0..2 {
            d.line_pump(a).await;
            settled(&d).await;
        }
        let said = told_full(&mut events);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("Desk doesn't know which model"),
            "{said:?}"
        );

        // It replied on another model.
        d.model_heard(a, LastModel::On("opus"));
        assert_eq!(waits(a, Party::desk()), None);

        // The person's yes: words go in, and the hold stands for the rest.
        assert_eq!(waits(b, Party::desk()), Some(Wait::HeldModel));
        let yes = MayCost::PersonSaidYes;
        d.switch_account_as(b, Some(work), Some(By::you()), yes)
            .await
            .unwrap();
        assert_eq!(waits(b, Party::desk()), None);
        d.prompt(b, "carry on", Some(boss())).unwrap();
        let now = chrono::Utc::now();
        assert_eq!(work_standing(&d, work).model_bars(now).count(), 1);
        // A refusal there spends it.
        stops_on_fable(&d, b).await;
        assert_eq!(waits(b, Party::desk()), Some(Wait::HeldModel));
    })
    .await;
}

/// Session `id`, last heard on Opus, on its login `work` held for Fable, with
/// what a restart stopped still to be told. Its model was changed since: only
/// its transcript, in `dir`, says so.
fn kept_note_after_a_change(d: &Desk, dir: &Path, work: Uuid, id: Uuid) {
    use crate::background::CutOff;
    use crate::transcript::LastModel;
    transcript_says(
        d,
        dir,
        id,
        &[replied_on("claude-opus-5-6"), changed_model()],
    );
    d.change(id, |r, _| r.model = None);
    d.model_heard(id, LastModel::On("opus"));
    assert!(d.hub_model_held(work, held_for_fable()));
    let cut = CutOff {
        ids: Default::default(),
        named: Vec::new(),
        count: 1,
        at: None,
    };
    d.0.state.lock().cut_off.insert(id, cut);
}

/// Session `id`'s transcript, in `dir`, holds `lines`.
fn transcript_says(d: &Desk, dir: &Path, id: Uuid, lines: &[String]) {
    let path = dir.join(format!("{id}.jsonl"));
    std::fs::write(&path, lines.join("\n")).unwrap();
    d.change(id, |r, _| {
        r.transcript = Some(path.to_string_lossy().into_owned())
    });
}

/// The note [`kept_note_after_a_change`] left for `id` was kept back, its
/// model read again first; it goes in once a reply from Opus is there.
async fn note_waits_for_a_reply_on_another_model(d: &Desk, dir: &Path, id: Uuid) {
    use crate::transcript::LastModel;
    let heard = || d.0.state.lock().last_models.get(&id).copied();
    let kept = || d.0.state.lock().cut_off.contains_key(&id);
    for _ in 0..200 {
        if heard() == Some(LastModel::Changed) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(heard(), Some(LastModel::Changed), "read again");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(kept(), "it may run on the held model now");
    assert_eq!(d.view(id).unwrap().restarted, None);

    transcript_says(
        d,
        dir,
        id,
        &[changed_model(), replied_on("claude-opus-5-6")],
    );
    d.tell_kept_cut_off(id);
    for _ in 0..200 {
        if d.view(id).unwrap().restarted.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!kept(), "known to run another model");
    assert_eq!(d.view(id).unwrap().restarted.map(|r| r.stopped), Some(1));
}

/// Continue after a pause by the breaker: a `/model` typed meanwhile is read
/// before what a restart had stopped is told.
#[tokio::test]
async fn the_model_is_read_again_before_a_kept_note_after_the_breakers_continue() {
    use workforce_common::model_limit::ExtraUsage;
    use workforce_core::budget::BudgetScope;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, _, [_, _, id]) = three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        // Until a timezone is known, no budget is counted.
        d.count_budgets_in(chrono_tz::UTC);
        let budget = super::breaker_tests::budget(BudgetScope::Session(id), 1.0);
        d.put_budget(budget, By::you()).await.unwrap();
        super::breaker_tests::spent(&d, id, 1.2).await;
        d.breaker_spend(Some(vec![id])).await;
        assert!(d.session_held(id).is_some());

        kept_note_after_a_change(&d, dir.path(), work, id);
        d.breaker_continue(&super::session_subject(id), By::you())
            .unwrap();
        note_waits_for_a_reply_on_another_model(&d, dir.path(), id).await;
    })
    .await;
}

/// The same once what the session asked is dismissed.
#[tokio::test]
async fn the_model_is_read_again_before_a_kept_note_after_an_ask_is_dismissed() {
    use crate::asking::Asked;
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, _, [_, _, id]) = three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        d.change(id, |r, _| {
            r.state = SessionState::Asking;
            r.asked = Some(Asked::read_by_model("Shall I go on?"));
        });

        kept_note_after_a_change(&d, dir.path(), work, id);
        d.dismiss_asked(id, Some(By::you())).unwrap();
        note_waits_for_a_reply_on_another_model(&d, dir.path(), id).await;
    })
    .await;
}

/// A session's view says that a message to it may be charged exactly while
/// words that aren't the person's own would be refused, and every Desk hears
/// of it as that changes, by time alone too.
#[tokio::test]
async fn a_sessions_view_says_while_a_message_to_it_may_be_charged() {
    use crate::model::{DeskEvent, ModelHeld};
    use crate::transcript::LastModel;
    use std::collections::HashMap;
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, next, [on, unknown, opus]) =
            three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        d.change(unknown, |r, _| r.model = None);
        // What the view says, once it was checked against the gate.
        let held = |id: Uuid| {
            let view = d.view(id).unwrap();
            let refused = match view.live {
                true => d.held_model_refuses(id, None),
                false => d.held_model_refuses_start(id, None),
            };
            assert_eq!(view.model_held.is_some(), refused.is_err());
            view.model_held
        };
        let mut events = d.events();
        // What each session's last view told since says of it.
        let mut told = || -> HashMap<Uuid, Option<ModelHeld>> {
            let mut last = HashMap::new();
            while let Ok(e) = events.try_recv() {
                if let DeskEvent::Session { session } = e {
                    last.insert(session.id, session.model_held.clone());
                }
            }
            last
        };
        for id in [on, unknown, opus] {
            assert_eq!(held(id), None, "no hold");
        }

        let hold = held_for_fable();
        let fable = |until| {
            Some(ModelHeld {
                model: "fable".into(),
                until,
                restart_for: None,
            })
        };
        let said = fable(Some(hold.until));
        assert!(d.hub_model_held(work, hold.clone()));
        settled(&d).await;
        let heard = told();
        for id in [on, unknown] {
            assert_eq!(held(id), said);
            assert_eq!(heard.get(&id), Some(&said));
        }
        assert_eq!(held(opus), None, "known to run another model");
        let wire = |id| serde_json::to_value(d.view(id).unwrap()).unwrap();
        let until = serde_json::to_value(hold.until).unwrap();
        let expected = serde_json::json!({ "model": "fable", "until": until });
        assert_eq!(wire(on)["modelHeld"], expected);
        assert!(wire(opus).get("modelHeld").is_none());

        // Heard on another model, then changed since.
        d.model_heard(unknown, LastModel::On("opus"));
        assert_eq!(held(unknown), None);
        assert_eq!(told().get(&unknown), Some(&None));
        d.model_heard(unknown, LastModel::Changed);
        assert_eq!(held(unknown), said);
        assert_eq!(told().get(&unknown), Some(&said));

        // Not running, it goes by what a start would bring back.
        d.change(opus, |r, _| r.model = Some("fable".into()));
        d.model_heard(opus, LastModel::On("opus"));
        assert_eq!(held(opus), None);
        d.stop(opus, None).unwrap();
        for _ in 0..200 {
            if !d.view(opus).unwrap().live {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(held(opus), said);

        // On another login.
        d.change(on, |r, _| r.account = Some(next));
        assert_eq!(held(on), None);
        assert_eq!(told().get(&on), Some(&None));

        // No reset said; then over by its time, with nothing else changed.
        work_standing_mut(&d, work, |s| s.model_holds[0].said = false);
        d.tell_model_held(None);
        assert_eq!(told().get(&unknown), Some(&fable(None)));
        // Moved back there: said with that change, not by a look.
        d.change(on, |r, _| r.account = Some(work));
        assert_eq!(told().get(&on), Some(&fable(None)));
        work_standing_mut(&d, work, |s| {
            s.model_holds[0].said = true;
            s.model_holds[0].until = chrono::Utc::now() - chrono::Duration::hours(1);
        });
        d.tell_model_held(None);
        let last = told();
        for id in [on, unknown] {
            assert_eq!(held(id), None);
            assert_eq!(last.get(&id), Some(&None));
        }
    })
    .await;
}

/// What waits for a hold goes in as the hold ends, or as its session is heard
/// on another model: not at the line's next look, half a minute on.
#[tokio::test]
async fn what_a_hold_kept_waiting_goes_in_as_soon_as_it_ends() {
    use super::MayCost;
    use crate::line::{Send, Target, Wait, When};
    use crate::transcript::LastModel;
    use workforce_common::model_limit::{ExtraUsage, ModelRoom, INCLUDED_WINDOW};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, _, [a, b, c]) = three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        for id in [a, b, c] {
            d.change(id, |r, _| r.model = None);
        }
        assert!(d.hub_model_held(work, held_for_fable()));
        settled(&d).await;
        let mut sent = Vec::new();
        for id in [a, b, c] {
            let tell = Send::Tell {
                to: Target::Session(id),
                text: "carry on".into(),
                when: When::Queue,
            };
            let boss = By::manager("desk", "Desk", "It should go on.");
            let m = d
                .line_send(super::line::Sender::Overseer(boss), tell)
                .await
                .unwrap();
            d.line_pump(id).await;
            assert_eq!(d.line_waits(&m).await, Some(Wait::HeldModel));
            sent.push(m.id);
        }
        let gone_in = async |m: Uuid| {
            for _ in 0..200 {
                if !d.0.store.line_message(m).await.unwrap().unwrap().waits() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            false
        };

        d.model_heard(a, LastModel::On("opus"));
        assert!(gone_in(sent[0]).await, "heard on another model");
        let yes = MayCost::PersonSaidYes;
        d.switch_account_as(c, Some(work), Some(By::you()), yes)
            .await
            .unwrap();
        assert!(gone_in(sent[2]).await, "the person's yes");
        let kept = d.0.store.line_message(sent[1]).await.unwrap().unwrap();
        assert!(kept.waits(), "{kept:?}");

        let room = [ModelRoom {
            model: "fable",
            window: INCLUDED_WINDOW.into(),
            own: true,
        }];
        d.hub_reported(work, &room, None, chrono::Utc::now());
        assert!(gone_in(sent[1]).await, "the hold ended");
    })
    .await;
}

/// The person's click to allow a refused tool has Desk type words that start
/// a turn: refused on a login held for the session's model, and kept to be
/// clicked again. With no hold, or on another model, it goes in.
#[tokio::test]
async fn a_refused_tool_is_not_allowed_on_a_login_held_for_the_sessions_model() {
    use super::MayCost;
    use crate::asking::{Asked, Denied};
    use crate::transcript::LastModel;
    use workforce_common::model_limit::ExtraUsage;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let ago = chrono::Duration::minutes(1);
        let (work, _, [a, b, opus]) = three_on_work(&d, dir.path(), ExtraUsage::On, ago).await;
        let asks = |id| {
            let call = serde_json::json!({ "command": "make release" });
            let denied = Denied::new("Bash", Some(&call), "[Made Up Rule]", true, false);
            d.change(id, |r, _| {
                r.state = SessionState::Asking;
                r.asked = Asked::refused(&[denied]);
            });
        };
        let click = |id| d.allow_asked(id, Some(By::you()));
        let allowed = |id| d.0.state.lock().live[&id].allowed.len();

        // No hold.
        asks(a);
        click(a).await.unwrap();
        assert_eq!(allowed(a), 1);
        d.0.state.lock().live.get_mut(&a).unwrap().allowed.clear();

        stops_on_fable(&d, a).await;
        settled(&d).await;
        asks(a);
        for _ in 0..2 {
            let refused = click(a).await.unwrap_err().to_string();
            for said in [
                "Work is held for Fable until ",
                Desk::MAY_CHARGE,
                "Desk would type words into the session that start a turn there",
                "type in the session yourself, or pick another model in it first",
                "you can click again once the hold has ended",
            ] {
                assert!(refused.contains(said), "{said}: {refused}");
            }
            // The app has nothing for that yet.
            assert!(!refused.contains("try Fable"), "{refused}");
            // Nothing was allowed, and it is still theirs to allow.
            let view = d.view(a).unwrap();
            assert_eq!(view.state, SessionState::Asking);
            assert!(view.asked.unwrap().denied.unwrap().allowable);
            assert_eq!(allowed(a), 0);
        }

        // Known to run another model, by its record or by its last reply.
        asks(opus);
        click(opus).await.unwrap();
        assert_eq!(allowed(opus), 1);
        asks(b);
        d.model_heard(b, LastModel::Changed);
        assert!(click(b).await.is_err(), "not known counts as held");
        d.model_heard(b, LastModel::On("opus"));
        click(b).await.unwrap();

        // The person tries the held model: the same click goes in.
        let yes = MayCost::PersonSaidYes;
        d.switch_account_as(a, Some(work), Some(By::you()), yes)
            .await
            .unwrap();
        click(a).await.unwrap();
        assert_eq!(allowed(a), 1);

        // And where its model isn't known, so that no hold ends.
        let held = || {
            let now = chrono::Utc::now();
            work_standing(&d, work).model_bars(now).count()
        };
        assert!(d.hub_model_held(work, held_for_fable()));
        assert_eq!(held(), 1);
        d.change(b, |r, _| r.model = None);
        d.model_heard(b, LastModel::Changed);
        d.0.state.lock().live.get_mut(&b).unwrap().allowed.clear();
        asks(b);
        assert!(click(b).await.is_err(), "before the yes");
        d.switch_account_as(b, Some(work), Some(By::you()), yes)
            .await
            .unwrap();
        assert_eq!(held(), 1, "it stands for the others");
        click(b).await.unwrap();
        assert_eq!(allowed(b), 1);
    })
    .await;
}

/// A hold on Fable, said to reset in three days.
fn held_for_fable() -> workforce_common::model_limit::ModelHold {
    let now = chrono::Utc::now();
    workforce_common::model_limit::ModelHold {
        model: "fable".into(),
        window: Some(workforce_common::model_limit::INCLUDED_WINDOW.into()),
        until: now + chrono::Duration::days(3),
        said: true,
        at: now,
        over_at: None,
    }
}

/// An agent naming a login isn't the person's yes to a charge there: its
/// start on one held for a model is refused, unless it says it runs a model
/// of another family.
#[tokio::test]
async fn only_the_person_starts_a_session_on_a_login_held_for_its_model() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", OTHER, false).await;
        assert!(d.hub_model_held(work, held_for_fable()));
        let on = |login, model: Option<&str>| NewSession {
            model: model.map(str::to_string),
            ..session(dir.path(), Some(Some(login)))
        };
        let agent = By {
            party: crate::crew::Party::agent("scout", "scout"),
            ..By::you()
        };
        let boss = By::manager("desk", "Desk", "");
        // Nor does a caller that isn't known.
        for by in [Some(agent.clone()), Some(boss), None] {
            for model in [
                None,
                Some("fable"),
                Some("claude-fable-5-2"),
                Some("opusplan"),
            ] {
                let refused = d.create(on(work, model), by.clone()).await.unwrap_err();
                assert!(matches!(refused, DeskError::Conflict(_)), "{refused:?}");
                let said = refused.to_string();
                assert!(
                    said.starts_with("Work is held for Fable, resets ")
                        && said.contains("Name another login, or the person can choose this one"),
                    "{model:?}: {said}"
                );
            }
        }
        assert!(d.0.state.lock().records.is_empty(), "nothing was started");

        let mut events = d.events();
        let opus = d
            .create(on(work, Some("opus")), Some(agent.clone()))
            .await
            .unwrap();
        assert_eq!(opus.account.map(|a| a.id), Some(work), "another family");
        // On a login with no hold: as before. Nothing is said of either.
        let s = d.create(on(next, None), Some(agent)).await.unwrap();
        assert_eq!(s.account.map(|a| a.id), Some(next));
        assert!(warnings(&mut events).is_empty());
        // The person's own waits for their yes, and nobody else's is one.
        let had = d.0.state.lock().records.len();
        let boss = By::manager("desk", "Desk", "").agreeing(true);
        let refused = d.create(on(work, None), Some(boss)).await.unwrap_err();
        assert!(matches!(refused, DeskError::Conflict(_)), "{refused:?}");
        for model in [None, Some("fable")] {
            let refused = d.create(on(work, model), Some(By::you())).await;
            let Err(DeskError::AtLimit(why)) = &refused else {
                panic!("{refused:?}");
            };
            assert!(
                why.starts_with("Work is held for Fable until ")
                    && why.contains("Nothing was started. Choose another login or engine"),
                "{why}"
            );
        }
        assert_eq!(d.0.state.lock().records.len(), had, "nothing was started");
        let agreed = By::you().agreeing(true);
        let s = d
            .create(on(work, Some("fable")), Some(agreed))
            .await
            .unwrap();
        assert_eq!(s.account.map(|a| a.id), Some(work));
        assert_eq!(warnings(&mut events).len(), 1);
    })
    .await;
}

/// A handoff an agent asks for that names a login held for a model is
/// refused as a start is; the person's goes ahead on their yes to the warning.
#[tokio::test]
async fn only_the_person_hands_work_on_to_a_login_held_for_its_model() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", OTHER, false).await;
        let [a, b] = two_idle(&d, dir.path()).await;
        assert!(d.hub_model_held(next, held_for_fable()));
        let ask = crate::handoff::Ask {
            engine: Some(Engine::Claude),
            account: Some(Some(next)),
            source: Some(crate::handoff::After::Keep),
            goal_only: true,
            ..Default::default()
        };
        let boss = By::manager("desk", "Desk", "");
        // The work's own model goes with it: none said, or the held one.
        for model in [None, Some("fable")] {
            d.change(a, |r, _| r.model = model.map(str::to_string));
            let refused = d.handoff(a, &ask, boss.clone()).await.unwrap_err();
            assert!(
                refused
                    .to_string()
                    .starts_with("Next is held for Fable, resets "),
                "{refused}"
            );
        }
        assert_eq!(d.0.state.lock().records.len(), 2, "nothing was started");
        d.change(a, |r, _| r.model = Some("opus".into()));
        let done = d.handoff(a, &ask, boss).await.unwrap();
        assert_eq!(done.session.account.map(|x| x.id), Some(next));

        // What a suggestion of it says first, and its preview.
        let named = Some(Some(next));
        let said = d.handoff_may_charge(b, Engine::Claude, named).unwrap();
        assert!(
            said.starts_with("Next is held for Fable until ") && said.ends_with(Desk::MAY_CHARGE),
            "{said}"
        );
        assert_eq!(d.handoff_may_charge(a, Engine::Claude, named), None);
        assert_eq!(d.handoff_may_charge(b, Engine::Claude, None), None);
        assert_eq!(d.handoff_may_charge(b, Engine::Codex, named), None);
        let preview = d.handoff_preview(b, &ask, false).await.unwrap();
        assert_eq!(preview.may_charge, Some(said));

        let mut events = d.events();
        let ask = crate::handoff::Ask {
            may_cost: true,
            ..ask
        };
        let done = d.handoff(b, &ask, By::you()).await.unwrap();
        assert_eq!(done.session.account.map(|x| x.id), Some(next));
        assert_eq!(warnings(&mut events).len(), 1);
    })
    .await;
}

/// A login that comes to be held once the preview was read takes no work
/// handed on before the person is warned and says yes, however late the hold
/// begins; nobody else's yes counts.
#[tokio::test]
async fn a_handoff_whose_login_is_held_since_its_preview_waits_for_the_persons_yes() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", OTHER, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let ask = crate::handoff::Ask {
            engine: Some(Engine::Claude),
            account: Some(Some(next)),
            source: Some(crate::handoff::After::Keep),
            goal_only: true,
            ..Default::default()
        };
        let agreed = crate::handoff::Ask {
            may_cost: true,
            ..ask.clone()
        };
        let preview = d.handoff_preview(a, &ask, false).await.unwrap();
        assert_eq!(preview.may_charge, None);
        assert!(d.hub_model_held(next, held_for_fable()));

        let refused = d.handoff(a, &ask, By::you()).await.unwrap_err();
        let DeskError::AtLimit(why) = &refused else {
            panic!("{refused:?}");
        };
        let said = d.handoff_preview(a, &ask, false).await.unwrap().may_charge;
        assert!(why.starts_with(&said.unwrap()), "{why}");
        // A boss's yes is none.
        let boss = By::manager("desk", "Desk", "");
        let refused = d.handoff(a, &agreed, boss.clone()).await.unwrap_err();
        assert!(matches!(refused, DeskError::Conflict(_)), "{refused:?}");

        // Held only once the handoff was checked: its start asks again.
        let new = || session(dir.path(), Some(Some(next)));
        let words = || By::you().in_desks_words();
        let start = async |by: By| {
            let id = Some(Uuid::new_v4());
            d.start_session(new(), id, None, Some(by), false, false)
                .await
                .unwrap_err()
        };
        let late = start(words()).await;
        assert!(matches!(late, DeskError::AtLimit(_)), "{late:?}");
        let late = start(boss.agreeing(true)).await;
        assert!(matches!(late, DeskError::Conflict(_)), "{late:?}");
        assert_eq!(d.0.state.lock().records.len(), 2, "nothing was started");

        let done = d.handoff(a, &agreed, By::you()).await.unwrap();
        assert_eq!(done.session.account.map(|x| x.id), Some(next));
    })
    .await;
}

/// On a hub that keeps no accounts, a handoff naming no login runs on this
/// computer's own sign-in: its preview warns of that one's hold.
#[tokio::test]
async fn a_handoffs_preview_warns_of_the_sign_ins_own_hold_on_a_hub_with_no_accounts() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = None;
        let d = desk(pool, o).await;
        d.read_engine_now(Engine::Claude).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let to = |engine| crate::handoff::Ask {
            engine: Some(engine),
            source: Some(crate::handoff::After::Keep),
            goal_only: true,
            ..Default::default()
        };
        let ask = to(Engine::Claude);
        let warned = async |ask: &crate::handoff::Ask| {
            d.handoff_preview(a, ask, false).await.unwrap().may_charge
        };
        assert_eq!(warned(&ask).await, None);
        {
            let mut st = d.0.state.lock();
            let own = Desk::raw_of(&st, None);
            Desk::standing_mut(&mut st, &own).model_holds = vec![held_for_fable()];
        }
        let said = warned(&ask).await.unwrap();
        assert!(
            said.contains("sign-in is held for Fable until ") && said.ends_with(Desk::MAY_CHARGE),
            "{said}"
        );
        // What a suggestion of it says is the same.
        assert_eq!(d.handoff_may_charge(a, Engine::Claude, None), Some(said));
        d.change(a, |r, _| r.model = Some("opus".into()));
        assert_eq!(warned(&ask).await, None, "known to run another model");
        d.change(a, |r, _| r.model = None);

        let refused = d.handoff(a, &ask, By::you()).await.unwrap_err();
        assert!(matches!(refused, DeskError::AtLimit(_)), "{refused:?}");
        assert!(
            refused.to_string().contains("Choose another engine, or"),
            "there is no other login: {refused}"
        );
        assert_eq!(d.0.state.lock().records.len(), 2, "nothing was started");
    })
    .await;
}

/// A yes counts only with the person's own start: one that comes with work
/// handed on, or with a review's start, is none, and nothing starts on a held
/// login.
#[tokio::test]
async fn a_yes_counts_only_with_the_persons_own_start() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = None;
        let d = desk(pool, o).await;
        d.read_engine_now(Engine::Claude).await;
        d.hold_own_sign_in(held_for_fable());
        let app = crate::api::sessions_router(d.clone(), crate::testing::hub_token_alone());
        let agreed = |field: &str, value: serde_json::Value| {
            let mut start = serde_json::json!({
                "engine": "claude", "name": "web", "cwd": dir.path(), "goal": "Fix it",
                "mayCost": true,
            });
            start[field] = value;
            start
        };
        let review = serde_json::json!({
            "owner": "acme", "repo": "web", "number": 7,
            "headSha": "0123456789abcdef0123456789abcdef01234567",
        });
        for start in [agreed("handed", true.into()), agreed("reviewOf", review)] {
            let (code, said) = api(&app, "POST", "/api/desk/sessions", Some(start)).await;
            assert_eq!((code, &said["code"]), (409, &"at_limit".into()), "{said}");
            let why = said["error"].as_str().unwrap();
            assert!(why.contains("Nothing was started."), "{why}");
        }
        assert!(d.0.state.lock().records.is_empty(), "nothing was started");
        assert!(d.store().all().await.unwrap().is_empty(), "nor kept");
        let warned = d.start_may_charge(Engine::Claude, None, None);
        assert!(warned.is_some(), "the login is held as before");
    })
    .await;
}

/// What a plan's ticket waits on, on a hub with two logins: only while
/// neither has room and one of them is held, and until the first is due to be
/// free, which is sure only where both are held until a time that was given.
#[tokio::test]
async fn a_plans_ticket_waits_while_a_held_login_is_among_what_keeps_it() {
    use crate::plan::HeldStart;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", OTHER, false).await;
        let waits = |model: Option<&str>| d.plan_start_held(Engine::Claude, model);
        let now = chrono::Utc::now();
        let set = |login: Uuid, change: &dyn Fn(&mut crate::engine_accounts::Standing)| {
            let mut st = d.0.state.lock();
            change(st.standing.entry(Some(login)).or_default());
        };
        let (first, later) = (
            now + chrono::Duration::hours(3),
            now + chrono::Duration::hours(30),
        );
        let hold = |until, said| workforce_common::model_limit::ModelHold {
            until,
            said,
            ..held_for_fable()
        };

        assert_eq!(waits(None), None);
        set(work, &|s| s.model_holds = vec![hold(first, true)]);
        assert_eq!(waits(None), None, "the other has room");

        // Both held, until times that were given.
        set(next, &|s| s.model_holds = vec![hold(later, true)]);
        let HeldStart { why, due, sure } = waits(None).unwrap();
        assert_eq!((due, sure), (Some(first), true));
        assert!(why.contains("held for Fable"), "{why}");
        assert_eq!(waits(Some("opus")), None, "held for another model");
        assert_eq!(d.plan_start_held(Engine::Codex, None), None);

        // One of them until a time that wasn't.
        set(next, &|s| s.model_holds = vec![hold(later, false)]);
        let held = waits(None).unwrap();
        assert_eq!((held.due, held.sure), (Some(first), false));

        // One full, and the other held: due once either is free.
        let full_until = now + chrono::Duration::hours(1);
        set(next, &|s| {
            s.model_holds.clear();
            s.hit_at = Some(now);
            s.hit_until = Some(full_until);
        });
        let held = waits(None).unwrap();
        assert_eq!((held.due, held.sure), (Some(full_until), false));

        // Both full and none held: no login is waited on, as before.
        set(work, &|s| {
            s.model_holds.clear();
            s.hit_at = Some(now);
            s.hit_until = Some(full_until);
        });
        assert_eq!(waits(None), None);
    })
    .await;
}

/// Where the CLI isn't signed in and no account is the default, a plan's
/// ticket is checked against the accounts it would launch on: held, it waits,
/// and its earlier session keeps running; once one has room, it starts there.
#[tokio::test]
async fn with_no_sign_in_of_its_own_a_plans_ticket_waits_on_the_accounts_it_would_launch_on() {
    use crate::crew::Party;
    use crate::plan::{Draft, DraftTicket, Start};
    with_test_pool(build_pool, |pool| async move {
        let (dir, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        crate::worktree::test_repo(repo.path()).await;
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, signed_out_options(dir.path(), keys)).await;
        let work = paste(&d, "Work", GOOD, false).await;
        let personal = paste(&d, "Personal", OTHER, false).await;
        d.read_engine_now(Engine::Claude).await;

        let sarah = Party::manager("sarah", "Sarah");
        let by = || By::manager("sarah", "Sarah", "Its plan starts it.");
        let folder = repo.path().to_string_lossy().into_owned();
        let new = crate::NewPlan {
            draft: Draft {
                goal: "Ship the new checkout".into(),
                tickets: vec![DraftTicket {
                    title: "Fix the login race".into(),
                    folder: folder.clone(),
                    ..Default::default()
                }],
            },
            board: None,
            parallel: None,
            engine: Engine::Claude,
            group: None,
            budget: None,
            result: None,
            goal_ticket: None,
        };
        let p = d.propose_plan(new, &sarah, &by()).await.unwrap();
        let id = p.summary.plan.id;
        let p = d.approve_plan(id, 1, &By::you()).await.unwrap();
        let ticket = &p.tickets[0].ticket;
        let key = ticket.key.clone().unwrap();
        let earlier = NewSession {
            name: key.clone(),
            worktree: Some(crate::worktree::slug(&key)),
            ..session(repo.path(), None)
        };
        let earlier = d.create_for(earlier, &sarah, by()).await.unwrap();
        d.change(earlier.id, |r, _| r.state = SessionState::Idle);
        let state = || d.record(earlier.id).unwrap().state;

        let hold = |login: Uuid, holds: Vec<_>| {
            let mut st = d.0.state.lock();
            st.standing.entry(Some(login)).or_default().model_holds = holds;
        };
        hold(work, vec![held_for_fable()]);
        assert_eq!(
            d.plan_start_held(Engine::Claude, None),
            None,
            "one has room"
        );
        hold(personal, vec![held_for_fable()]);
        let start = Start {
            ticket: ticket.ticket.id,
            engine: Engine::Claude,
            folder,
            view: None,
            worktree: true,
            repo: None,
        };
        let refused = d.plan_start(&p.summary.plan, &start, &sarah, &by()).await;
        let refused = refused.unwrap_err();
        let crate::StartRefused::Held(held) = &refused else {
            panic!("{refused:?}");
        };
        assert!(
            held.why.contains("Work") && held.why.contains("Personal"),
            "{held:?}"
        );
        assert!(held.sure && held.due.is_some(), "{held:?}");
        assert_eq!(state(), SessionState::Idle, "still running");

        hold(personal, Vec::new());
        assert_eq!(d.plan_start_held(Engine::Claude, None), None);
        let started = d.plan_start(&p.summary.plan, &start, &sarah, &by()).await;
        let started = d.view(started.unwrap().id).unwrap();
        assert_eq!(started.account.map(|a| a.id), Some(personal));
        assert_eq!(state(), SessionState::Stopped, "gave way");
    })
    .await;
}

/// Work handed to this computer, as a machine, starts on its own sign-in: not
/// while that is held, as nobody is asked here.
#[tokio::test]
async fn work_handed_here_starts_nothing_while_this_computers_sign_in_is_held() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = None;
        let d = desk(pool, o).await;
        d.read_engine_now(Engine::Claude).await;
        let handed = |model: Option<&str>| {
            serde_json::json!({
                "engine": "claude", "name": "web", "cwd": dir.path(), "goal": "Fix it",
                "prompt": "Go on.", "model": model, "handed": true, "id": Uuid::new_v4(),
            })
        };
        let app = crate::api::sessions_router(d.clone(), crate::testing::allow_all());
        let uri = "/api/desk/sessions";
        d.hold_own_sign_in(held_for_fable());
        let mut agreed = handed(None);
        agreed["mayCost"] = true.into();
        for ask in [handed(None), handed(Some("fable")), agreed] {
            let (code, said) = api(&app, "POST", uri, Some(ask)).await;
            assert_eq!((code, &said["code"]), (409, &"at_limit".into()), "{said}");
            let why = said["error"].as_str().unwrap();
            assert!(why.contains("Nothing was started."), "{why}");
        }
        assert!(d.0.state.lock().records.is_empty(), "nothing was started");

        // Known to run another model, or not held: as before.
        let (code, said) = api(&app, "POST", uri, Some(handed(Some("opus")))).await;
        assert_eq!(code, 200, "{said}");
        {
            let mut st = d.0.state.lock();
            let own = Desk::raw_of(&st, None);
            Desk::standing_mut(&mut st, &own).model_holds.clear();
        }
        let (code, said) = api(&app, "POST", uri, Some(handed(None))).await;
        assert_eq!(code, 200, "{said}");
    })
    .await;
}

/// A start from another computer, where nobody can be asked, is told until
/// when the login is held with its date and in UTC; where no end was given,
/// that, and the latest it can be. It is told nothing of a yes.
#[tokio::test]
async fn a_start_from_another_computer_is_told_when_the_hold_ends_in_utc() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = None;
        let d = desk(pool, o).await;
        d.read_engine_now(Engine::Claude).await;
        let now = chrono::Utc::now();
        let written = |t: chrono::DateTime<chrono::Utc>| t.format("%-d %b %H:%M UTC").to_string();
        // One due within minutes, so with no date of its own in the app.
        let known = workforce_common::model_limit::ModelHold {
            until: now + chrono::Duration::minutes(5),
            said: true,
            at: now,
            ..held_for_fable()
        };
        let unknown = workforce_common::model_limit::ModelHold {
            said: false,
            window: None,
            ..known.clone()
        };
        let latest = unknown.bars_until();
        assert!(latest > unknown.until, "later than the hub's own next look");
        for (hold, says) in [
            (
                known.clone(),
                format!("held for Fable until {}.", written(known.until)),
            ),
            (
                unknown,
                format!("no end time was given, at the latest {}.", written(latest)),
            ),
        ] {
            d.hold_own_sign_in(hold);
            let new = || session(dir.path(), None);
            for refused in [
                d.create_chosen_carrying(new(), true, None)
                    .await
                    .unwrap_err(),
                d.create_handed(new(), Uuid::new_v4()).await.unwrap_err(),
            ] {
                let DeskError::AtLimit(why) = &refused else {
                    panic!("{refused:?}");
                };
                assert!(why.contains(&says), "{says}: {why}");
                assert!(why.contains("Nothing was started."), "{why}");
                assert!(!why.contains("yes") && !why.contains("Choose"), "{why}");
            }
        }
        // In the app the person reads it as before, and may be asked.
        d.hold_own_sign_in(known);
        let refused = d.create_chosen(session(dir.path(), None), false).await;
        let why = refused.unwrap_err().to_string();
        assert!(
            !why.contains("UTC") && why.contains("Choose another"),
            "{why}"
        );
        assert!(d.0.state.lock().records.is_empty(), "nothing was started");
    })
    .await;
}

/// What the person starts by hand on a held login waits for their yes, which
/// only their own Desk gives; on one that isn't held it starts as before.
#[tokio::test]
async fn a_start_by_hand_on_a_held_login_waits_for_the_yes_of_the_persons_own_desk() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", OTHER, false).await;
        assert!(d.hub_model_held(next, held_for_fable()));
        let app = crate::api::sessions_router(d.clone(), crate::testing::hub_token_alone());
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let uri = "/api/desk/sessions";
        let new = |account: Uuid, yes: bool| {
            serde_json::json!({
                "engine": "claude", "name": "web", "cwd": dir.path(), "goal": "Fix it",
                "account": account, "mayCost": yes,
            })
        };
        let count = || d.0.state.lock().records.len();

        // An app that sends nothing of a yes is told what to do instead.
        let mut silent = new(next, false);
        silent.as_object_mut().unwrap().remove("mayCost");
        for ask in [silent, new(next, false)] {
            let (code, said) = api(&app, "POST", uri, Some(ask)).await;
            assert_eq!((code, &said["code"]), (409, &"at_limit".into()), "{said}");
            let why = said["error"].as_str().unwrap();
            for part in [Desk::MAY_CHARGE, "Nothing was started.", "update Desk"] {
                assert!(why.contains(part), "{part}: {why}");
            }
        }
        let (code, said) = api(&app, "POST", uri, Some(new(next, true))).await;
        assert_eq!(code, 401, "{said}");
        let (code, said) = api(&person, "POST", uri, Some(new(next, false))).await;
        assert_eq!(code, 403, "{said}");
        // The yes lets in the person's own start alone: not what a plan's
        // ticket, or work handed on, carries.
        let mut carried = new(next, true);
        carried["deps"] = true.into();
        let (code, said) = api(&person, "POST", uri, Some(carried.clone())).await;
        assert_eq!(code, 403, "{said}");
        let (code, said) = api(&app, "POST", uri, Some(carried)).await;
        assert_eq!((code, &said["code"]), (409, &"at_limit".into()), "{said}");
        assert_eq!(count(), 0, "nothing was started");

        let (code, said) = api(&person, "POST", uri, Some(new(next, true))).await;
        assert_eq!(code, 200, "{said}");
        // Not held: nobody is asked.
        let (code, said) = api(&app, "POST", uri, Some(new(work, false))).await;
        assert_eq!(code, 200, "{said}");
        assert_eq!(count(), 2);
    })
    .await;
}

/// The person's Desk is let in with their yes only where a login is held: a
/// start, a ticket or a handoff there that nothing is to be agreed to for is
/// refused before anything of it is kept.
#[tokio::test]
async fn a_yes_with_no_login_held_starts_nothing_and_keeps_nothing() {
    use crate::board::TicketState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = None;
        let d = desk(pool, o).await;
        d.read_engine_now(Engine::Claude).await;
        let admin = crate::api::sessions_router(d.clone(), crate::testing::allow_all());
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let sessions = "/api/desk/sessions";
        let new = |env: &str, yes: bool| {
            serde_json::json!({
                "engine": "claude", "name": "web", "cwd": dir.path(), "goal": "Fix it",
                "env": { "DEMO": env }, "mayCost": yes,
            })
        };
        let kept = || d.0.state.lock().session_env.get("DEMO").cloned();
        // An administrator's start goes on as ever, with a yes or without.
        for yes in [false, true] {
            let (code, said) = api(&admin, "POST", sessions, Some(new("first", yes))).await;
            assert_eq!(code, 200, "{said}");
        }
        assert_eq!(kept().as_deref(), Some("first"));
        let id = d.list()[0].id;
        d.change(id, |r, _| r.state = SessionState::Idle);
        let board = d
            .create_board(crate::NewBoard {
                name: "Web".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap();
        let ticket = crate::NewTicket {
            board: board.id,
            title: "Not held".into(),
            body: String::new(),
            state: Some(TicketState::Todo),
            needs: vec![],
        };
        let ticket = d.create_ticket(ticket, &By::you()).await.unwrap().ticket.id;

        let handoff = serde_json::json!({
            "engine": "claude", "source": "keep", "goalOnly": true, "mayCost": true,
        });
        let asked = [
            (sessions.to_string(), new("second", true)),
            (
                format!("/api/desk/tickets/{ticket}/assign"),
                serde_json::json!({
                    "to": { "newSession": { "path": dir.path(), "engine": "claude" } },
                    "mayCost": true,
                }),
            ),
            (format!("/api/desk/sessions/{id}/handoff"), handoff.clone()),
            (
                format!(
                    "/api/desk/machines/devbox/sessions/{}/handoff",
                    Uuid::new_v4()
                ),
                handoff,
            ),
        ];
        for (uri, body) in &asked {
            let (code, said) = api(&person, "POST", uri, Some(body.clone())).await;
            assert_eq!(code, 409, "{uri}: {said}");
            assert!(said.get("code").is_none(), "{uri}: {said}");
            let why = said["error"].as_str().unwrap();
            assert!(why.contains("no longer held; start it again"), "{why}");
        }
        // Nor on one known to run a model that isn't the held one.
        d.hold_own_sign_in(held_for_fable());
        let mut opus = new("second", true);
        opus["model"] = "opus".into();
        let (code, said) = api(&person, "POST", sessions, Some(opus)).await;
        assert_eq!(code, 409, "{said}");
        assert_eq!(d.0.state.lock().records.len(), 2, "nothing was started");
        assert_eq!(kept().as_deref(), Some("first"));
        let t = d.ticket(ticket).await.unwrap().ticket;
        assert_eq!((t.state, t.assignee), (TicketState::Todo, None));

        // What a review's start names is an administrator's to ask for, and
        // no other device gives the yes: it is told where to.
        let mut review = new("second", true);
        review["reviewOf"] = serde_json::json!({
            "owner": "acme", "repo": "web", "number": 7,
            "headSha": "0123456789abcdef0123456789abcdef01234567",
        });
        let held = new("second", true);
        let phone = crate::api::sessions_router(d.clone(), crate::testing::other_device());
        for (uri, body) in &asked {
            let (code, said) = api(&phone, "POST", uri, Some(body.clone())).await;
            assert_eq!(code, 403, "{uri}: {said}");
            let why = said["error"].as_str().unwrap();
            assert!(why.contains("go ahead from Desk on your computer"), "{why}");
        }
        let unread = crate::api::sessions_router(d.clone(), crate::testing::not_looked_up());
        let (code, said) = api(&unread, "POST", sessions, Some(held.clone())).await;
        assert_eq!(code, 503, "{said}");
        let (code, said) = api(&person, "POST", sessions, Some(review)).await;
        assert_eq!(code, 403, "{said}");
        assert_eq!(kept().as_deref(), Some("first"));

        // Held: the yes is one, and what the start brings is kept.
        let (code, said) = api(&person, "POST", sessions, Some(held)).await;
        assert_eq!(code, 200, "{said}");
        assert_eq!(kept().as_deref(), Some("second"));
        assert_eq!(d.0.state.lock().records.len(), 3);
    })
    .await;
}

/// A ticket the person gives to a new session on a held login stays where it
/// is, with no one, until they say yes.
#[tokio::test]
async fn a_ticket_given_to_a_new_session_on_a_held_login_waits_for_the_persons_yes() {
    use crate::board::TicketState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = None;
        let d = desk(pool, o).await;
        d.read_engine_now(Engine::Claude).await;
        let board = d
            .create_board(crate::NewBoard {
                name: "Web".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap();
        let ticket = async |title: &str| {
            let new = crate::NewTicket {
                board: board.id,
                title: title.into(),
                body: String::new(),
                state: Some(TicketState::Todo),
                needs: vec![],
            };
            d.create_ticket(new, &By::you()).await.unwrap().ticket.id
        };
        let app = crate::api::sessions_router(d.clone(), crate::testing::hub_token_alone());
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let to_new = |yes: bool| {
            serde_json::json!({
                "to": { "newSession": { "path": dir.path(), "engine": "claude" } },
                "mayCost": yes,
            })
        };
        let give = |id: Uuid| format!("/api/desk/tickets/{id}/assign");

        // Not held: nobody is asked.
        let free = ticket("Before the hold").await;
        let (code, said) = api(&app, "POST", &give(free), Some(to_new(false))).await;
        assert_eq!(code, 200, "{said}");
        assert_eq!(d.0.state.lock().records.len(), 1);

        d.hold_own_sign_in(held_for_fable());
        let id = ticket("Under the hold").await;
        let (code, said) = api(&app, "POST", &give(id), Some(to_new(false))).await;
        assert_eq!((code, &said["code"]), (409, &"at_limit".into()), "{said}");
        let why = said["error"].as_str().unwrap();
        for part in [Desk::MAY_CHARGE, "Nothing was started.", "update Desk"] {
            assert!(why.contains(part), "{part}: {why}");
        }
        let (code, said) = api(&app, "POST", &give(id), Some(to_new(true))).await;
        assert_eq!(code, 401, "{said}");
        let (code, said) = api(&person, "POST", &give(id), Some(to_new(false))).await;
        assert_eq!(code, 403, "{said}");
        // A yes that goes with no new session lets nobody in.
        let off = serde_json::json!({ "to": null, "mayCost": true });
        let (code, said) = api(&person, "POST", &give(id), Some(off)).await;
        assert_eq!(code, 403, "{said}");
        let kept = d.ticket(id).await.unwrap().ticket;
        assert_eq!(kept.state, TicketState::Todo);
        assert!(kept.assignee.is_none());
        assert_eq!(d.0.state.lock().records.len(), 1, "nothing was started");

        let (code, said) = api(&person, "POST", &give(id), Some(to_new(true))).await;
        assert_eq!(code, 200, "{said}");
        let given = d.ticket(id).await.unwrap().ticket;
        assert_eq!(given.state, TicketState::Doing);
        assert!(given.assignee.is_some());
        assert_eq!(d.0.state.lock().records.len(), 2);
    })
    .await;
}

/// An app that can't ask for the person's yes gets the refusal too, in words
/// that say what became of the handoff and what else they can do. One that
/// can asks again with it, which only the person's own Desk may say.
#[tokio::test]
async fn an_app_that_sends_no_yes_is_told_nothing_was_started_and_what_to_do_instead() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", OTHER, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        assert!(d.hub_model_held(next, held_for_fable()));
        let app = crate::api::sessions_router(d.clone(), crate::testing::hub_token_alone());
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let uri = format!("/api/desk/sessions/{a}/handoff");
        let asked = serde_json::json!({
            "engine": "claude", "account": next, "source": "keep", "goalOnly": true,
        });
        let mut agreed = asked.clone();
        agreed["mayCost"] = true.into();

        let (code, said) = api(&app, "POST", &uri, Some(asked)).await;
        assert_eq!((code, &said["code"]), (409, &"at_limit".into()), "{said}");
        let why = said["error"].as_str().unwrap();
        assert!(why.starts_with("Next is held for Fable until "), "{why}");
        for part in [
            Desk::MAY_CHARGE,
            "Nothing was started.",
            "Choose another login or engine",
            "update Desk",
        ] {
            assert!(why.contains(part), "{part}: {why}");
        }
        // Nor does a yes from anyone but the person's own Desk.
        let (code, said) = api(&app, "POST", &uri, Some(agreed.clone())).await;
        assert_eq!(code, 401, "{said}");
        assert_eq!(d.0.state.lock().records.len(), 2, "nothing was started");

        // The person's own Desk, paired with them and no administrator, gives
        // it; without it that Desk is let in no more than before.
        let mut silent = agreed.clone();
        silent["mayCost"] = false.into();
        let (code, said) = api(&person, "POST", &uri, Some(silent)).await;
        assert_eq!(code, 403, "{said}");
        let (code, said) = api(&person, "POST", &uri, Some(agreed)).await;
        assert_eq!(code, 200, "{said}");
        assert_eq!(d.0.state.lock().records.len(), 3);
    })
    .await;
}

/// A new sign-in of this computer's Claude Code ends what its login is held
/// for of one model, for good, and leaves its plan's own stop. A new refusal
/// holds it again.
#[tokio::test]
async fn signing_this_computers_claude_code_in_again_ends_its_holds_and_not_its_plans_stop() {
    use crate::limit::LimitHit;
    use workforce_common::model_limit::ModelNotice;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool.clone(), dir.path(), Arc::new(Plans::default())).await;
        d.set_auto_switch(false).await.unwrap();
        let own = d
            .create(session(dir.path(), Some(None)), None)
            .await
            .unwrap()
            .id;
        started(dir.path(), own, 0).await;
        d.change(own, |r, _| {
            r.state = SessionState::Idle;
            r.model = Some("fable".into());
        });
        let held = |d: &Desk| -> Vec<String> {
            let standing = Desk::standing_of(&d.0.state.lock(), None);
            let now = chrono::Utc::now();
            standing.model_bars(now).map(|h| h.model.clone()).collect()
        };
        let mut events = d.events();
        let before = chrono::Utc::now();
        stops_on_fable(&d, own).await;
        settled(&d).await;
        assert_eq!(held(&d), ["fable"]);
        let said = told_full(&mut events);
        assert_eq!(said.len(), 1, "{said:?}");
        for says in [
            "type /login in one of these sessions",
            "if the hold was right it may be charged as extra usage",
        ] {
            assert!(said[0].contains(says), "{says}: {said:?}");
        }
        let raw = Desk::raw_of(&d.0.state.lock(), None);
        // Its plan has stopped too, which no sign-in ends.
        {
            let mut st = d.0.state.lock();
            let standing = Desk::standing_mut(&mut st, &raw);
            standing.hit_at = Some(before);
            standing.hit_until = Some(before + chrono::Duration::hours(2));
        }
        let full = |d: &Desk| {
            let standing = Desk::standing_of(&d.0.state.lock(), None);
            standing.full(chrono::Utc::now()).is_some()
        };
        assert!(full(&d));

        d.signed_in_inside(Uuid::new_v4()).await;
        assert!(held(&d).is_empty());
        assert!(full(&d), "its plan's stop stands after a /login");
        // Refusals from before it, told again or only read now.
        let resets = Some(before + chrono::Duration::days(2));
        for model in ["fable", "opus"] {
            let old = LimitHit {
                at: Some(before),
                model: Some(ModelNotice::Limit(model)),
                ..fable_stop(resets)
            };
            Desk::mark_session_hit(&mut d.0.state.lock(), own, &raw, Some(&old));
        }
        assert!(held(&d).is_empty());

        // As the next start of the hub reads it.
        let kept = super::accounts::KeptStanding::of(&d.0.state.lock());
        let kept: super::accounts::KeptStanding =
            serde_json::from_value(serde_json::to_value(&kept).unwrap()).unwrap();
        let (_, back, ..) = kept.into_state();
        let back = &back[&gmail().key];
        assert_eq!(back.model_bars(chrono::Utc::now()).count(), 0);
        assert!(back.model_holds_from.is_some());
        assert!(back.full(chrono::Utc::now()).is_some(), "and is kept");

        // Refused again since: held again. Signed out, then in, ends it too,
        // and leaves the plan's own stop.
        stops_on_fable(&d, own).await;
        assert_eq!(held(&d), ["fable"]);
        {
            let mut st = d.0.state.lock();
            let standing = Desk::standing_mut(&mut st, &raw);
            standing.hit_at = Some(before);
            standing.hit_until = Some(before + chrono::Duration::hours(2));
        }
        for said in ["out", "gmail"] {
            std::fs::write(dir.path().join("signed-out"), said).unwrap();
            d.read_engine_now(Engine::Claude).await;
        }
        assert!(held(&d).is_empty());
        let standing = Desk::standing_of(&d.0.state.lock(), None);
        assert!(standing.full(chrono::Utc::now()).is_some());
    })
    .await;
}

/// A desk signed in as [`gmail`], with a session on that sign-in stopped on
/// its limit for Fable, which stays there.
async fn held_on_own(pool: workforce_postgres::PostgresPool, dir: &Path) -> (Desk, Uuid) {
    let d = signed_in_as_gmail(pool, dir, Arc::new(Plans::default())).await;
    d.set_auto_switch(false).await.unwrap();
    let own = d.create(session(dir, Some(None)), None).await.unwrap().id;
    started(dir, own, 0).await;
    d.change(own, |r, _| {
        r.state = SessionState::Idle;
        r.model = Some("fable".into());
    });
    stops_on_fable(&d, own).await;
    settled(&d).await;
    (d, own)
}

/// Why a boss's words for session `id`, running, are refused now; its view
/// says it is held whenever they are.
fn boss_refused(d: &Desk, id: Uuid) -> Option<String> {
    let boss = By::manager("desk", "Desk", "");
    let refused = d.held_model_refuses(id, Some(&boss)).err();
    let shown = d.view(id).unwrap().model_held;
    assert_eq!(shown.is_some(), refused.is_some(), "{shown:?}");
    refused.map(|e| e.to_string())
}

/// After the hub starts, a hold it kept counts on this computer's own sign-in
/// until Claude Code says who that is: any login's may be on it.
#[tokio::test]
async fn a_kept_hold_counts_on_this_computers_sign_in_until_it_is_known_who_that_is() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, own) = held_on_own(pool, dir.path()).await;
        // As the next start has it before the first read, with no key kept.
        let unread = || {
            let mut st = d.0.state.lock();
            st.own_identity = None;
            st.own_known = false;
            st.own_keys.clear();
            st.live.get_mut(&own).unwrap().own_key = None;
        };
        let boss = By::manager("desk", "Desk", "");
        let starts = |model: Option<&str>| {
            d.only_the_person_starts_on_held(Some(&boss), Engine::Claude, Some(None), model)
        };
        let maybe = "This computer's sign-in may be held for Fable until ";

        // Taken back with its key kept: held for sure, with nothing said of
        // a sign-in that wasn't read yet.
        unread();
        d.0.state.lock().live.get_mut(&own).unwrap().own_key = Some(gmail().key);
        let said = boss_refused(&d, own).unwrap();
        let sure = "The sign-in this session runs on is held for Fable until ";
        assert!(said.starts_with(sure), "{said}");
        unread();
        let said = boss_refused(&d, own).unwrap();
        assert!(said.starts_with(maybe), "{said}");
        assert!(d.held_model_refuses_start(own, Some(&boss)).is_err());
        assert!(d.held_model_refuses(own, Some(&By::you())).is_ok());
        assert!(starts(None).is_err() && starts(Some("fable")).is_err());
        assert!(starts(Some("opus")).is_ok(), "known to run another model");
        // A read that says nothing leaves it so, to be read again soon.
        d.own_identity_read(None);
        assert!(boss_refused(&d, own).is_some());
        assert!(d.holds_wait_on_sign_in());
        // Signed out is known: the hold is on none it has.
        d.own_identity_read(Some(None));
        assert_eq!(boss_refused(&d, own), None);
        assert!(starts(None).is_ok() && !d.holds_wait_on_sign_in());
        // As the one that is held.
        unread();
        d.own_identity_read(Some(Some(gmail())));
        let said = boss_refused(&d, own).unwrap();
        assert!(said.contains("sign-in is held for Fable"), "{said}");
        assert!(starts(None).is_err() && !d.holds_wait_on_sign_in());

        // A stop before it was known is that sign-in's.
        d.0.state.lock().own_standing.clear();
        unread();
        assert_eq!(boss_refused(&d, own), None);
        stops_on_fable(&d, own).await;
        d.own_identity_read(Some(Some(gmail())));
        assert!(boss_refused(&d, own).is_some());
        let bars = d.0.state.lock().own_standing[&gmail().key]
            .model_bars(chrono::Utc::now())
            .count();
        assert_eq!(bars, 1);

        // One of the accounts kept here is held: the sign-in may be it.
        d.0.state.lock().own_standing.clear();
        let work = paste(&d, "Work", GOOD, false).await;
        assert!(d.hub_model_held(work, held_for_fable()));
        assert_eq!(boss_refused(&d, own), None);
        unread();
        assert!(boss_refused(&d, own).unwrap().starts_with(maybe));
        d.own_identity_read(Some(Some(gmail())));
        assert_eq!(boss_refused(&d, own), None);
    })
    .await;
}

/// Signed in as someone else, or out, this computer's earlier sign-in is what
/// a session started on it still runs on: its hold stands there.
#[tokio::test]
async fn a_sign_in_elsewhere_leaves_the_hold_of_the_one_a_session_started_on() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, own) = held_on_own(pool, dir.path()).await;
        let boss = By::manager("desk", "Desk", "");
        // One started in a terminal has no key until the next read.
        {
            let mut st = d.0.state.lock();
            st.live.get_mut(&own).unwrap().own_key = None;
            st.own_keys.clear();
        }
        for who in ["star", "out"] {
            cli_signs_in_as(&d, dir.path(), who).await;
            let said = boss_refused(&d, own).unwrap();
            assert!(
                said.starts_with("The sign-in this session runs on, "),
                "{who}: {said}"
            );
            // What starts now isn't on it.
            assert!(d
                .only_the_person_starts_on_held(Some(&boss), Engine::Claude, Some(None), None)
                .is_ok());
        }
        // Kept for the hub's next start, which takes the session back with it.
        let mut kept = None;
        for _ in 0..200 {
            let e = d.0.store.state(super::identities::OWN_KEYS).await.unwrap();
            kept = e.and_then(|e| e.value[own.to_string()].as_str().map(str::to_string));
            if kept.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(kept, Some(gmail().key));

        // Started afresh, it runs on the one there is now.
        cli_signs_in_as(&d, dir.path(), "star").await;
        assert!(boss_refused(&d, own).is_some());
        d.started_afresh(own);
        assert_eq!(boss_refused(&d, own), None);
        assert_eq!(d.0.state.lock().own_keys[&own], star().key);
    })
    .await;
}

/// A session on this computer's own sign-in as it is now, on Fable, whether
/// or not that is held.
async fn own_on_fable(d: &Desk, dir: &Path) -> Uuid {
    let new = session(dir, Some(None));
    let agreed = By::you().agreeing(true);
    let id = d.create(new, Some(agreed)).await.unwrap().id;
    started(dir, id, 0).await;
    d.change(id, |r, _| {
        r.state = SessionState::Idle;
        r.model = Some("fable".into());
    });
    id
}

/// This computer's sign-in `who` is held for Fable.
fn own_held(d: &Desk, who: &crate::identity::Identity) {
    let own = super::identities::Raw::Own(who.key.clone());
    Desk::standing_mut(&mut d.0.state.lock(), &own).model_holds = vec![held_for_fable()];
}

/// How many models the sign-in `who` is held for.
fn own_bars(d: &Desk, who: &crate::identity::Identity) -> usize {
    let st = d.0.state.lock();
    let standing = st.own_standing.get(&who.key).cloned().unwrap_or_default();
    standing.model_bars(chrono::Utc::now()).count()
}

/// Which model session `id` runs on isn't known, nor that its last turn
/// stopped: a yes for it ends no hold, and starts nothing again.
fn model_not_known(d: &Desk, id: Uuid) {
    d.0.state.lock().turn_failures.remove(&id);
    d.change(id, |r, _| r.model = None);
    d.model_heard(id, crate::transcript::LastModel::Changed);
}

/// The person tries session `id` on its login `on` anyway.
async fn says_yes(d: &Desk, id: Uuid, on: Option<Uuid>) -> Result<(), DeskError> {
    let yes = super::MayCost::PersonSaidYes;
    let done = d.switch_account_as(id, on, Some(By::you()), yes).await;
    done.map(drop)
}

/// Why session `id` isn't started again with words of Desk's.
async fn restart_refused(d: &Desk, id: Uuid) -> String {
    let pid = d.attach(id).unwrap().pid();
    let by = By::desk("it stopped");
    let refused = d.restart(id, Some("carry on".into()), by).await;
    let why = refused.unwrap_err().to_string();
    assert_eq!(d.attach(id).unwrap().pid(), pid, "nothing was stopped");
    why
}

/// What the view of session `id` says keeps a yes from being enough.
fn restart_for(d: &Desk, id: Uuid) -> Option<crate::model::RestartFor> {
    d.view(id).unwrap().model_held?.restart_for
}

/// Why the person's yes for session `id` on `on` isn't taken, as the app
/// shows it: it isn't told to ask for one.
async fn yes_refused(d: &Desk, id: Uuid, on: Option<Uuid>) -> String {
    let pid = d.attach(id).unwrap().pid();
    let kept = d.0.state.lock().kept_at_limit.clone();
    let DeskError::Conflict(why) = says_yes(d, id, on).await.unwrap_err() else {
        panic!("the app would ask for the same yes again");
    };
    assert_eq!(d.0.state.lock().kept_at_limit, kept, "as it was");
    assert_eq!(d.attach(id).unwrap().pid(), pid, "nothing was stopped");
    why
}

/// A session on the sign-in this computer had before: which of the two a turn
/// would use isn't known, so words that aren't the person's wait while either
/// is held. A yes covers the one it runs on; a restart puts it on the other.
#[tokio::test]
async fn words_wait_while_either_the_earlier_or_the_present_sign_in_is_held() {
    use crate::model::RestartFor;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, a) = held_on_own(pool, dir.path()).await;
        let b = own_on_fable(&d, dir.path()).await;
        // Not stopped itself, so a yes starts nothing again.
        d.0.state.lock().turn_failures.remove(&a);
        cli_signs_in_as(&d, dir.path(), "star").await;
        // Only the earlier one: a yes is enough, and ends no hold.
        assert!(boss_refused(&d, a).is_some());
        assert_eq!(restart_for(&d, a), None);
        says_yes(&d, a, None).await.unwrap();
        assert_eq!(boss_refused(&d, a), None);
        assert!(boss_refused(&d, b).is_some(), "it is for that session");
        assert_eq!(own_bars(&d, &gmail()), 1);
        // A refusal there spends it.
        stops_on_fable(&d, a).await;
        settled(&d).await;
        assert!(boss_refused(&d, a).is_some());
        d.0.state.lock().turn_failures.remove(&a);
        says_yes(&d, a, None).await.unwrap();
        assert_eq!(boss_refused(&d, a), None);

        // Both: that yes doesn't cover the present one, nor does another.
        own_held(&d, &star());
        let why = boss_refused(&d, a).unwrap();
        assert!(
            why.starts_with("This computer's sign-in is held for Fable"),
            "{why}"
        );
        assert_eq!(restart_for(&d, a), Some(RestartFor::OtherSignIn));
        assert!(d.held_model_refuses(a, Some(&By::you())).is_ok());
        let why = yes_refused(&d, a, None).await;
        for says in [
            "a yes for one isn't enough",
            "Restart the session: it then runs on the present sign-in",
            "a turn in progress is stopped",
            "messages that wait for it go in once you say yes",
            "It will start on the model fable.",
        ] {
            assert!(why.contains(says), "{says}: {why}");
        }
        assert!(!why.contains("may be better"), "{why}");
        assert_eq!((own_bars(&d, &gmail()), own_bars(&d, &star())), (1, 1));

        // Only the present one: a restart takes it there.
        d.0.state.lock().own_standing.remove(&gmail().key);
        assert!(boss_refused(&d, a).is_some());
        let why = yes_refused(&d, a, None).await;
        assert!(
            why.contains("moving it to another login may be better"),
            "{why}"
        );
        // Known to be on another model now, whatever it would start on.
        d.model_heard(a, crate::transcript::LastModel::On("opus"));
        assert_eq!(boss_refused(&d, a), None);
        d.model_heard(a, crate::transcript::LastModel::On("fable"));

        d.restart(a, None, By::you()).await.unwrap();
        started(dir.path(), a, 1).await;
        assert!(boss_refused(&d, a).is_some());
        assert_eq!(restart_for(&d, a), None);
        says_yes(&d, a, None).await.unwrap();
        assert_eq!(boss_refused(&d, a), None, "one yes is enough");
        let said = |r| serde_json::to_value(r).unwrap();
        assert_eq!(said(RestartFor::OtherSignIn), "other_sign_in");
        assert_eq!(said(RestartFor::SignInUnread), "sign_in_unread");
    })
    .await;
}

/// A refusal in a session on an earlier sign-in is that one's: the one there
/// is now gets no hold from it.
#[tokio::test]
async fn a_refusal_on_an_earlier_sign_in_holds_only_that_one() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        d.set_auto_switch(false).await.unwrap();
        let a = own_on_fable(&d, dir.path()).await;
        cli_signs_in_as(&d, dir.path(), "star").await;
        let b = own_on_fable(&d, dir.path()).await;
        stops_on_fable(&d, a).await;
        assert_eq!((own_bars(&d, &gmail()), own_bars(&d, &star())), (1, 0));
        assert!(boss_refused(&d, a).is_some());
        assert_eq!(boss_refused(&d, b), None);
    })
    .await;
}

/// Claude Code never says who this computer is signed in as: after a restart
/// one yes, to whoever that is, is enough for as long as it doesn't.
#[tokio::test]
async fn a_restart_and_one_yes_are_enough_where_the_sign_in_can_never_be_read() {
    use crate::model::{Origin, RestartFor};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, a) = held_on_own(pool, dir.path()).await;
        d.0.state.lock().turn_failures.remove(&a);
        cli_signs_in_as(&d, dir.path(), "garbled").await;
        assert_eq!(restart_for(&d, a), Some(RestartFor::SignInUnread));
        let why = yes_refused(&d, a, None).await;
        for says in [
            "Claude Code doesn't say who this computer is signed in as",
            "you can then say yes for whoever this computer is signed in as",
        ] {
            assert!(why.contains(says), "{says}: {why}");
        }
        // Desk can't restart one in a terminal of its own.
        d.change(a, |r, _| r.origin = Origin::External);
        assert!(d.view(a).unwrap().model_held.is_some());
        assert_eq!(restart_for(&d, a), None);
        d.change(a, |r, _| r.origin = Origin::Desk);

        d.restart(a, None, By::you()).await.unwrap();
        started(dir.path(), a, 1).await;
        d.change(a, |r, _| r.state = SessionState::Idle);
        assert!(boss_refused(&d, a).is_some());
        assert_eq!(restart_for(&d, a), None);
        says_yes(&d, a, None).await.unwrap();
        assert_eq!(own_bars(&d, &gmail()), 1);
        let boss = || By::manager("desk", "Desk", "");
        for _ in 0..2 {
            cli_signs_in_as(&d, dir.path(), "garbled").await;
            assert_eq!(boss_refused(&d, a), None);
        }
        d.prompt_for(a, "carry on", boss()).await.unwrap();
    })
    .await;
}

/// A message of a boss's for session `id`, sent.
async fn boss_tells(d: &Desk, id: Uuid, text: &str) -> crate::line::LineMessage {
    let tell = crate::line::Send::Tell {
        to: crate::line::Target::Session(id),
        text: text.into(),
        when: crate::line::When::Queue,
    };
    let boss = By::manager("desk", "Desk", "It should go on.");
    d.line_send(super::line::Sender::Overseer(boss), tell)
        .await
        .unwrap()
}

/// Whether message `m` waits still, as it is kept.
async fn still_waits(d: &Desk, m: &crate::line::LineMessage) -> bool {
    d.0.store.line_message(m.id).await.unwrap().unwrap().waits()
}

/// Until message `m` waits no more.
async fn goes_in(d: &Desk, m: &crate::line::LineMessage) {
    for _ in 0..400 {
        if !still_waits(d, m).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("it waits still: {:?}", m.text);
}

/// Until message `m` of a boss's, overtaken by the person's own words to its
/// session, is withdrawn: it never goes in.
async fn withdrawn(d: &Desk, m: &crate::line::LineMessage) {
    goes_in(d, m).await;
    let kept = d.0.store.line_message(m.id).await.unwrap().unwrap();
    assert_eq!(kept.delivery, crate::line::Delivery::Withdrawn);
}

/// Someone else signed in in a terminal, which no one told Desk of, on a login
/// held for the session's model: that is read just before a boss's words go
/// in, or start a session.
#[tokio::test]
async fn a_sign_in_made_in_a_terminal_is_read_before_a_bosss_words_go_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        d.set_auto_switch(false).await.unwrap();
        let a = own_on_fable(&d, dir.path()).await;
        own_held(&d, &star());
        let boss = || By::manager("desk", "Desk", "");
        let unseen = async |who: &str| {
            std::fs::write(dir.path().join("signed-out"), who).unwrap();
            // As if the last read were long ago.
            *d.0.engine_reads[&Engine::Claude].lock().await = None;
        };
        assert_eq!(boss_refused(&d, a), None);
        unseen("star").await;
        let sent = boss_tells(&d, a, "Go on 1.").await;
        d.line_pump(a).await;
        until(|| (Desk::own_key(&d.0.state.lock()) == star().key).then_some(())).await;
        assert!(boss_refused(&d, a).is_some());
        d.line_pump(a).await;
        assert!(still_waits(&d, &sent).await);
        let view = d.view(a).unwrap();
        assert_eq!(
            d.line_gate(&view, &sent),
            Some(crate::line::Wait::HeldModel)
        );

        // Seen signed in as the first again, it goes in, once.
        cli_signs_in_as(&d, dir.path(), "gmail").await;
        goes_in(&d, &sent).await;
        d.line_pump(a).await;
        until(|| {
            let shown = d.terminal_text(a, 4000).unwrap();
            shown.contains("Go on 1.").then_some(())
        })
        .await;
        let shown = d.terminal_text(a, 4000).unwrap();
        assert_eq!(shown.matches("Go on 1.").count(), 1, "{shown}");

        // Typed by a boss, and a start on that sign-in.
        unseen("star").await;
        assert!(d.prompt_for(a, "carry on", boss()).await.is_err());
        cli_signs_in_as(&d, dir.path(), "gmail").await;
        unseen("star").await;
        let new = NewSession {
            model: Some("fable".into()),
            ..session(dir.path(), Some(None))
        };
        let refused = d.create(new, Some(boss())).await.unwrap_err().to_string();
        assert!(refused.contains("is held for Fable"), "{refused}");
    })
    .await;
}

/// A read that hangs keeps back only words that aren't the person's own, in
/// sessions on this computer's sign-in, and is one for them all. Nothing is
/// taken off the line before it ends, and each message goes in once.
#[tokio::test]
async fn a_read_that_hangs_holds_up_no_other_words_and_is_shared() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", GOOD, true).await;
        let [on_work, _] = two_idle(&d, dir.path()).await;
        let a = own_on_fable(&d, dir.path()).await;
        let b = own_on_fable(&d, dir.path()).await;
        let plugin = own_on_fable(&d, dir.path()).await;
        let person = own_on_fable(&d, dir.path()).await;
        let both = own_on_fable(&d, dir.path()).await;
        own_held(&d, &star());
        *d.0.engine_reads[&Engine::Claude].lock().await = None;
        let reads = own_reads(dir.path());
        let waits = dir.path().join("own-waits");
        std::fs::write(&waits, "").unwrap();

        let mut sent = Vec::new();
        for (id, text) in [(a, "Go on 1."), (b, "Go on 2.")] {
            sent.push((id, text, boss_tells(&d, id, text).await));
        }
        let handed = boss_tells(&d, plugin, "Go on 3.").await;
        let theirs = boss_tells(&d, person, "Go on 4.").await;
        until(|| (own_reads(dir.path()) > reads).then_some(())).await;
        // Neither the person's own words nor another login's wait on it.
        let own = d
            .line_post(person, "Tag it.".into(), crate::line::When::Queue)
            .await
            .unwrap();
        goes_in(&d, &own).await;
        withdrawn(&d, &theirs).await;
        let work = boss_tells(&d, on_work, "Go on 5.").await;
        goes_in(&d, &work).await;
        // Looked at again and again meanwhile.
        for _ in 0..3 {
            for id in [a, b] {
                d.line_pump(id).await;
            }
        }
        let next = d.line_next(plugin, Duration::from_millis(300)).await;
        assert!(next.is_none(), "{next:?}");
        // Nor do they where the plugin waits for a boss's already.
        assert!(d.line_next(both, Duration::from_millis(50)).await.is_none());
        let kept_back = boss_tells(&d, both, "Go on 6.").await;
        let looks = d.clone();
        let asked =
            tokio::spawn(async move { looks.line_next(both, Duration::from_secs(10)).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!asked.is_finished());
        d.line_post(both, "Tag it.".into(), crate::line::When::Queue)
            .await
            .unwrap();
        let next = asked.await.unwrap().expect("handed while the read hangs");
        assert!(next["text"].as_str().unwrap().contains("Tag it."), "{next}");
        withdrawn(&d, &kept_back).await;
        assert!(waits.exists());
        for m in [&sent[0].2, &sent[1].2, &handed] {
            // As the next start of the hub would find it.
            let kept = d.0.store.line_message(m.id).await.unwrap().unwrap();
            assert_eq!(kept.delivery, crate::line::Delivery::Queued);
        }
        assert_eq!(own_reads(dir.path()), reads + 1);

        std::fs::remove_file(&waits).unwrap();
        for (id, text, m) in &sent {
            goes_in(&d, m).await;
            d.line_pump(*id).await;
            until(|| {
                let shown = d.terminal_text(*id, 4000).unwrap();
                shown.contains(text).then_some(())
            })
            .await;
            let shown = d.terminal_text(*id, 4000).unwrap();
            assert_eq!(shown.matches(text).count(), 1, "{shown}");
        }
        let next = d.line_next(plugin, Duration::from_secs(5)).await;
        assert!(next.is_some());
        let again = d.line_next(plugin, Duration::from_millis(300)).await;
        assert!(again.is_none(), "{again:?}");
    })
    .await;
}

/// Stopped on the sign-in this computer had before, a session would go on on
/// the present one, which the person wasn't warned about.
#[tokio::test]
async fn going_on_after_a_stop_on_an_earlier_sign_in_takes_a_yes_to_the_present_one() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, a) = held_on_own(pool, dir.path()).await;
        cli_signs_in_as(&d, dir.path(), "star").await;
        own_held(&d, &star());
        let pid = d.attach(a).unwrap().pid();
        let refused = says_yes(&d, a, None).await.unwrap_err();
        let DeskError::Conflict(why) = refused else {
            panic!("the app would ask for the same yes again: {refused}");
        };
        assert!(why.contains("Restart the session: "), "{why}");
        assert_eq!(d.attach(a).unwrap().pid(), pid, "nothing was stopped");
        assert_eq!(own_bars(&d, &star()), 1);

        d.restart(a, None, By::you()).await.unwrap();
        started(dir.path(), a, 1).await;
        assert!(boss_refused(&d, a).is_some());
        assert_eq!(d.0.state.lock().own_keys[&a], star().key);
        says_yes(&d, a, None).await.unwrap();
        assert_eq!(boss_refused(&d, a), None);
    })
    .await;
}

/// The person's yes to this computer's sign-in counts for as long as a read
/// says it is that one: set aside while none does, and never for another.
#[tokio::test]
async fn a_yes_is_set_aside_while_the_sign_in_cant_be_read_and_never_counts_for_another() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, a) = held_on_own(pool, dir.path()).await;
        model_not_known(&d, a);
        says_yes(&d, a, None).await.unwrap();
        assert_eq!(own_bars(&d, &gmail()), 1);
        let boss = By::manager("desk", "Desk", "");
        let starts = || d.held_model_refuses_start(a, Some(&boss)).is_ok();
        assert_eq!(boss_refused(&d, a), None);
        assert!(starts());

        // Read again as the same person.
        cli_signs_in_as(&d, dir.path(), "gmail").await;
        assert!(boss_refused(&d, a).is_none() && starts());
        // Not read: a turn there, or a start, may be on another.
        cli_signs_in_as(&d, dir.path(), "garbled").await;
        assert!(boss_refused(&d, a).is_some() && !starts());
        let why = restart_refused(&d, a).await;
        assert!(why.contains("held for Fable"), "{why}");
        d.0.state
            .lock()
            .turn_failures
            .insert(a, crate::limit::TurnFailure::Limit(fable_stop(None)));
        yes_refused(&d, a, None).await;
        d.0.state.lock().turn_failures.remove(&a);
        cli_signs_in_as(&d, dir.path(), "gmail").await;
        assert!(boss_refused(&d, a).is_none() && starts());
        // Someone else, held too.
        own_held(&d, &star());
        cli_signs_in_as(&d, dir.path(), "star").await;
        assert!(!starts());
        assert_eq!(own_bars(&d, &star()), 1);

        // One given while it isn't known is over once a read says, and stays
        // so when the next says nothing.
        cli_signs_in_as(&d, dir.path(), "garbled").await;
        let b = own_on_fable(&d, dir.path()).await;
        assert!(boss_refused(&d, b).is_some());
        says_yes(&d, b, None).await.unwrap();
        assert_eq!(boss_refused(&d, b), None);
        assert_eq!((own_bars(&d, &gmail()), own_bars(&d, &star())), (1, 1));
        for who in ["star", "garbled"] {
            cli_signs_in_as(&d, dir.path(), who).await;
            assert!(boss_refused(&d, b).is_some(), "{who}");
        }
        // Stopped, and asked to go on without a yes, by an app of before.
        let stopped = crate::limit::TurnFailure::Limit(fable_stop(None));
        d.0.state.lock().turn_failures.insert(a, stopped);
        let goes_on = d.switch_account(a, None, Some(By::you())).await;
        let why = goes_on.unwrap_err().to_string();
        assert!(why.contains("Desk can't tell whether"), "{why}");
    })
    .await;
}

/// Signed in as someone else in a terminal of its own, which no one told Desk
/// of: read before words of Desk's start a session on the yes to the last.
#[tokio::test]
async fn a_sign_in_made_in_a_terminal_is_read_before_a_start_goes_by_a_yes() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, a) = held_on_own(pool, dir.path()).await;
        model_not_known(&d, a);
        says_yes(&d, a, None).await.unwrap();
        own_held(&d, &star());
        std::fs::write(dir.path().join("signed-out"), "star").unwrap();
        // As if the last read were long ago.
        *d.0.engine_reads[&Engine::Claude].lock().await = None;
        let why = restart_refused(&d, a).await;
        assert!(why.contains("held for Fable"), "{why}");
        assert_eq!(Desk::own_key(&d.0.state.lock()), star().key);
        // It runs on the one before, which the yes covers: not this one.
        assert!(boss_refused(&d, a).is_some());
    })
    .await;
}

/// Until Desk has heard of a `/login` whose read hasn't ended.
async fn login_unread(d: &Desk) {
    until(|| d.0.state.lock().own_login_unread.then_some(())).await;
}

/// From when Desk hears of a `/login` until it has read who that is, any hold
/// counts in the session it was typed in; the others stay on the one before.
#[tokio::test]
async fn a_login_counts_as_no_one_known_until_it_is_read() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, a) = held_on_own(pool, dir.path()).await;
        model_not_known(&d, a);
        says_yes(&d, a, None).await.unwrap();
        let b = own_on_fable(&d, dir.path()).await;
        let work = paste(&d, "Work", GOOD, false).await;
        let new = session(dir.path(), Some(Some(work)));
        let on_work = d.create(new, None).await.unwrap().id;
        started(dir.path(), on_work, 0).await;
        assert_eq!(boss_refused(&d, a), None);
        assert_eq!(boss_refused(&d, on_work), None);
        // Started in a terminal, so not known to be on it before a read.
        d.0.state.lock().live.get_mut(&b).unwrap().own_key = None;

        let before = std::time::Instant::now();
        let waits = dir.path().join("own-waits");
        std::fs::write(&waits, "").unwrap();
        std::fs::write(dir.path().join("signed-out"), "star").unwrap();
        let desk = d.clone();
        let login = tokio::spawn(async move { desk.signed_in_inside(a).await });
        login_unread(&d).await;
        assert!(boss_refused(&d, a).is_some());
        assert_eq!(
            d.0.state.lock().live[&b].own_key,
            Some(gmail().key),
            "the others stay on the one there was"
        );
        // A read from before it says nothing of it.
        assert!(!d.own_identity_read_since(Some(Some(gmail())), before));
        assert!(boss_refused(&d, a).is_some());
        std::fs::remove_file(&waits).unwrap();
        login.await.unwrap();
        assert_eq!(d.0.state.lock().own_keys[&a], star().key);
        assert_eq!(boss_refused(&d, a), None, "that one isn't held");
        assert_eq!(own_bars(&d, &gmail()), 1);

        // One found in the transcript, in a session on an account.
        std::fs::write(&waits, "").unwrap();
        let desk = d.clone();
        let found = Some(("in-1".to_string(), chrono::Utc::now()));
        let login = tokio::spawn(async move { desk.login_in_transcript(on_work, found).await });
        login_unread(&d).await;
        assert!(d.0.state.lock().relogged.contains(&on_work));
        assert!(boss_refused(&d, on_work).is_some());
        std::fs::remove_file(&waits).unwrap();
        login.await.unwrap();
        assert_eq!(boss_refused(&d, on_work), None);
    })
    .await;
}

/// A session on an account that was signed in again inside runs on this
/// computer's sign-in, and so is its yes; one that stays on the account keeps
/// its yes whatever that sign-in becomes.
#[tokio::test]
async fn a_yes_on_an_account_goes_by_what_the_session_runs_on() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let [inside, stays] = two_idle(&d, dir.path()).await;
        d.change(inside, |r, _| r.model = Some("fable".into()));
        assert!(d.hub_model_held(work, held_for_fable()));
        own_held(&d, &star());
        model_not_known(&d, stays);
        says_yes(&d, stays, Some(work)).await.unwrap();
        assert_eq!(boss_refused(&d, stays), None);

        std::fs::write(dir.path().join("signed-out"), "star").unwrap();
        d.signed_in_inside(inside).await;
        // That ended the holds from before it: refused again since.
        own_held(&d, &star());
        assert!(boss_refused(&d, inside).is_some());
        says_yes(&d, inside, Some(work)).await.unwrap();
        assert_eq!(boss_refused(&d, inside), None);
        let now = chrono::Utc::now();
        assert_eq!(work_standing(&d, work).model_bars(now).count(), 1);
        assert_eq!(own_bars(&d, &star()), 1);
        for who in ["garbled", "gmail"] {
            cli_signs_in_as(&d, dir.path(), who).await;
            assert_eq!(boss_refused(&d, stays), None, "{who}");
        }
        // The present sign-in is held too: that is asked of the one signed in
        // inside, which a restart puts back on its account.
        own_held(&d, &gmail());
        assert!(boss_refused(&d, inside).is_some());
        let other = crate::model::RestartFor::OtherSignIn;
        assert_eq!(restart_for(&d, inside), Some(other));
        let why = yes_refused(&d, inside, Some(work)).await;
        assert!(why.contains("it then runs on Work again"), "{why}");
        // No yes is needed there.
        assert!(why.contains("may go in soon after"), "{why}");
        assert_eq!(boss_refused(&d, stays), None);
    })
    .await;
}

/// A hold heard while Claude Code doesn't say who it is signed in as goes to
/// whoever it next says, whatever the session did meanwhile, and a sign-in
/// heard of meanwhile ends no hold of the one before.
#[tokio::test]
async fn a_hold_heard_while_the_sign_in_cant_be_read_is_the_next_one_nameds() {
    use super::identities::NOT_KNOWN;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        d.set_auto_switch(false).await.unwrap();
        cli_signs_in_as(&d, dir.path(), "garbled").await;
        let s = own_on_fable(&d, dir.path()).await;
        stops_on_fable(&d, s).await;
        let ends = crate::claude::Hook::Stop {
            transcript: None,
            reply: Some("Done.".into()),
            background: None,
        };
        d.apply_hook(s, ends, None).await;
        assert!(boss_refused(&d, s).is_some());
        assert_eq!(own_bars(&d, &gmail()), 0, "not known to be that one's");
        let kept = super::accounts::KeptStanding::of(&d.0.state.lock());
        assert_eq!(kept.own[NOT_KNOWN].model_holds.len(), 1, "saved");
        cli_signs_in_as(&d, dir.path(), "star").await;
        assert_eq!((own_bars(&d, &gmail()), own_bars(&d, &star())), (0, 1));
        assert!(boss_refused(&d, s).is_some());
        assert!(!d.0.state.lock().own_standing.contains_key(NOT_KNOWN));

        // A `/login`, and the read after it says nothing.
        std::fs::write(dir.path().join("signed-out"), "garbled").unwrap();
        d.signed_in_inside(Uuid::new_v4()).await;
        assert!(own_bars(&d, &star()) == 1 && boss_refused(&d, s).is_some());
        cli_signs_in_as(&d, dir.path(), "gmail").await;
        assert!(own_bars(&d, &star()) == 1 && boss_refused(&d, s).is_some());
        assert!(d.0.state.lock().own_login_at.is_none());

        // The one it was typed as is no longer held for what came before.
        own_held(&d, &gmail());
        std::fs::write(dir.path().join("signed-out"), "garbled").unwrap();
        d.signed_in_inside(Uuid::new_v4()).await;
        assert_eq!(own_bars(&d, &gmail()), 1);
        cli_signs_in_as(&d, dir.path(), "gmail").await;
        assert_eq!(own_bars(&d, &gmail()), 0);
    })
    .await;
}

/// A `/login` in a session is told of twice, at once and by its transcript as
/// the turn ends: it stays on the sign-in made there, whoever is by then.
#[tokio::test]
async fn a_login_told_of_again_leaves_the_session_on_the_sign_in_made_in_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        d.set_auto_switch(false).await.unwrap();
        let a = own_on_fable(&d, dir.path()).await;
        let typed = chrono::Utc::now();
        std::fs::write(dir.path().join("signed-out"), "star").unwrap();
        d.signed_in_inside(a).await;
        cli_signs_in_as(&d, dir.path(), "gmail").await;
        stops_on_fable(&d, a).await;
        assert_eq!((own_bars(&d, &gmail()), own_bars(&d, &star())), (0, 1));
        // Dated as it was typed, or once it was done.
        let done = typed + chrono::Duration::seconds(1);
        for (line, at) in [("in-1", typed), ("in-1s", done)] {
            d.login_in_transcript(a, Some((line.into(), at))).await;
            assert_eq!(d.0.state.lock().own_keys[&a], star().key, "{line}");
            assert!(boss_refused(&d, a).is_some(), "{line}");
        }
        // One made since, which no one told of, is a new one.
        let since = chrono::Utc::now() + chrono::Duration::minutes(1);
        d.login_in_transcript(a, Some(("in-2".into(), since))).await;
        assert_eq!(d.0.state.lock().own_keys[&a], gmail().key);
    })
    .await;
}

/// Refused while Claude Code didn't say who it was signed in as, and then
/// someone signs in within another session: the hold isn't theirs, and theirs
/// isn't all that may count in the sessions from before.
#[tokio::test]
async fn a_hold_of_a_sign_in_never_named_isnt_ended_by_the_next_ones_login() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        d.set_auto_switch(false).await.unwrap();
        cli_signs_in_as(&d, dir.path(), "garbled").await;
        let a = own_on_fable(&d, dir.path()).await;
        let b = own_on_fable(&d, dir.path()).await;
        let c = own_on_fable(&d, dir.path()).await;
        stops_on_fable(&d, a).await;
        std::fs::write(dir.path().join("signed-out"), "star").unwrap();
        d.signed_in_inside(b).await;
        assert_eq!(own_bars(&d, &star()), 0);
        assert_eq!(boss_refused(&d, b), None);
        for before in [a, c] {
            let why = boss_refused(&d, before).unwrap();
            let maybe = "The sign-in this session runs on may be held for Fable until ";
            assert!(why.starts_with(maybe), "{why}");
        }
        // A yes covers that session alone, and a restart puts one on the
        // sign-in there is now.
        d.0.state.lock().turn_failures.remove(&a);
        says_yes(&d, a, None).await.unwrap();
        assert_eq!(boss_refused(&d, a), None);
        assert!(boss_refused(&d, c).is_some());
        d.restart(c, None, By::you()).await.unwrap();
        started(dir.path(), c, 1).await;
        assert_eq!(boss_refused(&d, c), None);
        assert_eq!(d.0.state.lock().own_keys[&c], star().key);
    })
    .await;
}

/// The computer signs in as someone else while a move onto its sign-in, or
/// a hand back to a session on it, is still being looked at: the yes that came
/// with it ends no hold of theirs.
#[tokio::test]
async fn a_yes_ends_no_hold_of_a_sign_in_made_while_it_was_looked_at() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, own) = held_on_own(pool, dir.path()).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        d.change(a, |r, _| r.model = Some("fable".into()));
        own_held(&d, &star());
        d.0.state.lock().verified.clear();
        let calls = probes_on_own(dir.path());
        let waits = dir.path().join("own-call-waits");
        std::fs::write(&waits, "").unwrap();
        let desk = d.clone();
        let moves = tokio::spawn(async move { says_yes(&desk, a, None).await });
        until(|| (probes_on_own(dir.path()) > calls).then_some(())).await;
        let was = Desk::login_as(&d.0.state.lock(), None);
        cli_signs_in_as(&d, dir.path(), "star").await;
        std::fs::remove_file(&waits).unwrap();
        assert!(moves.await.unwrap().is_err());
        assert_eq!(login_of(&d, a), Some(work), "it stayed");
        assert_eq!((own_bars(&d, &gmail()), own_bars(&d, &star())), (1, 1));

        let back = d.record(own).unwrap();
        d.hands_back_all_the_same(&back, was);
        assert_eq!(own_bars(&d, &star()), 1);
        let now = Desk::login_as(&d.0.state.lock(), None);
        d.stop(own, None).unwrap();
        until(|| (!d.view(own).unwrap().live).then_some(())).await;
        d.hands_back_all_the_same(&back, now);
        assert_eq!(own_bars(&d, &star()), 0, "a yes to that one does");
    })
    .await;
}

/// A move the person said yes to waits for a turn, which stops on its limit;
/// meanwhile someone else signed in in a terminal, held too. They are told it
/// wasn't made.
#[tokio::test]
async fn a_waiting_move_kept_off_a_sign_in_made_since_is_told() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = held_on_own(pool, dir.path()).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        d.change(a, |r, _| {
            r.model = Some("fable".into());
            r.state = SessionState::Working;
        });
        says_yes(&d, a, None).await.unwrap();
        assert_eq!(login_of(&d, a), Some(work), "it waits");
        own_held(&d, &star());
        std::fs::write(dir.path().join("signed-out"), "star").unwrap();
        // As if the last read were long ago.
        *d.0.engine_reads[&Engine::Claude].lock().await = None;
        let pid = d.attach(a).unwrap().pid();
        let mut events = d.events();
        stops_on_fable(&d, a).await;
        until(|| d.view(a).unwrap().switching_to.is_none().then_some(())).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let told = warnings(&mut events);
        let moved = |t: &&String| t.contains(" wasn't moved as you asked: ");
        assert_eq!(told.iter().filter(moved).count(), 1, "{told:?}");
        assert_eq!(login_of(&d, a), Some(work));
        assert_eq!(d.attach(a).unwrap().pid(), pid, "nothing was stopped");
        assert_eq!(own_bars(&d, &star()), 1);
    })
    .await;
}

/// The hub restarts while a session it keeps runs on the sign-in this
/// computer had before: the session is taken back on that one, held as it
/// was, and the person's yes is over.
#[tokio::test]
async fn a_session_on_an_earlier_sign_in_is_taken_back_on_it_after_a_hub_restart() {
    with_test_pool(build_pool, |pool| async move {
        let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
        let dir = tempfile::tempdir().unwrap();
        let mut o = signed_out_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.holder = Some(super::HolderOptions {
            socket,
            token: crate::holder::tests::TOKEN.into(),
        });
        std::fs::write(dir.path().join("signed-out"), "gmail").unwrap();
        DeskStore::migrate(&pool).await.unwrap();
        let hub = async |cancel: &CancellationToken| {
            let store = DeskStore::from_pool(pool.clone());
            Desk::start(store, o.clone(), Default::default(), cancel.clone())
                .await
                .unwrap()
        };
        let stops = CancellationToken::new();
        let first = hub(&stops).await;
        first.set_auto_switch(false).await.unwrap();
        first.read_engine_now(Engine::Claude).await;
        let a = own_on_fable(&first, dir.path()).await;
        let typed = chrono::Utc::now();
        first.signed_in_inside(a).await;
        own_held(&first, &gmail());
        first.keep_standing();
        model_not_known(&first, a);
        says_yes(&first, a, None).await.unwrap();
        cli_signs_in_as(&first, dir.path(), "star").await;
        assert_eq!(boss_refused(&first, a), None);
        let pid = first.attach(a).unwrap().pid();
        let mut saved = false;
        for _ in 0..200 {
            let store = &first.0.store;
            let keys = store.state(super::identities::OWN_KEYS).await.unwrap();
            let logins = store.state(super::identities::LOGINS_AT).await.unwrap();
            let kept = store.state(super::accounts::STANDING).await.unwrap();
            saved = keys.is_some_and(|e| e.value[a.to_string()] == gmail().key.as_str())
                && logins.is_some_and(|e| e.value[a.to_string()].is_string())
                && kept.is_some_and(|e| {
                    let holds = &e.value["own"][&gmail().key]["modelHolds"];
                    holds.as_array().is_some_and(|holds| holds.len() == 1)
                });
            if saved {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saved, "its key, its login and the hold");
        first.persisted().await;
        let port = first.0.hook_port;
        stops.cancel();
        until(|| {
            let released = first.0.holder.lock().is_none();
            let free = std::net::TcpListener::bind(("127.0.0.1", port)).is_ok();
            (released && free).then_some(())
        })
        .await;

        std::fs::write(dir.path().join("signed-out"), "garbled").unwrap();
        let second = hub(&CancellationToken::new()).await;
        for who in ["garbled", "star"] {
            cli_signs_in_as(&second, dir.path(), who).await;
            // Still in its transcript: handled before the restart.
            let login = Some(("in-1".to_string(), typed));
            second.login_in_transcript(a, login).await;
            assert_eq!(second.attach(a).unwrap().pid(), pid, "{who}");
            let key = second.0.state.lock().live[&a].own_key.clone();
            assert_eq!(key, Some(gmail().key), "{who}");
            assert!(boss_refused(&second, a).is_some(), "{who}");
        }
        assert!(second.0.state.lock().kept_at_limit.is_empty());
        second.stop(a, None).unwrap();
        holder_cancel.cancel();
    })
    .await;
}

/// On a hub that keeps no accounts, a start naming no login runs on this
/// computer's own sign-in, and goes by its hold as one naming it does.
#[tokio::test]
async fn a_start_on_a_hub_with_no_accounts_goes_by_the_sign_ins_own_hold() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = None;
        let d = desk(pool, o).await;
        d.read_engine_now(Engine::Claude).await;
        {
            let mut st = d.0.state.lock();
            let own = Desk::raw_of(&st, None);
            Desk::standing_mut(&mut st, &own).model_holds = vec![held_for_fable()];
        }
        let on = |model: Option<&str>| NewSession {
            model: model.map(str::to_string),
            ..session(dir.path(), None)
        };
        let boss = By::manager("desk", "Desk", "");
        for by in [Some(boss.clone()), None] {
            let refused = d.create(on(None), by).await.unwrap_err().to_string();
            assert!(
                refused.contains("is held for Fable")
                    && refused.contains("only the person can start it"),
                "{refused}"
            );
        }
        assert!(d.0.state.lock().records.is_empty(), "nothing was started");
        let mut events = d.events();
        d.create(on(Some("opus")), Some(boss)).await.unwrap();
        assert!(warnings(&mut events).is_empty());
        let refused = d.create(on(None), Some(By::you())).await.unwrap_err();
        assert!(
            matches!(&refused, DeskError::AtLimit(why) if why.contains("Choose another engine, or")),
            "{refused:?}"
        );
        let agreed = By::you().agreeing(true);
        d.create(on(None), Some(agreed)).await.unwrap();
        assert_eq!(warnings(&mut events).len(), 1);
    })
    .await;
}

/// A handoff naming no login while every one is held says so, and for which
/// model: told to sign in again, the person would end the hold. Logins the
/// provider turned away do need that.
#[tokio::test]
async fn a_handoff_with_every_login_held_says_so_and_not_that_none_is_signed_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", OTHER, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let ask = crate::handoff::Ask {
            engine: Some(Engine::Claude),
            source: Some(crate::handoff::After::Keep),
            goal_only: true,
            ..Default::default()
        };
        let there = Uuid::new_v4();
        let turned_away = |login: Uuid| {
            let now = chrono::Utc::now();
            d.0.state.lock().refused.insert(
                login,
                crate::engine_accounts::Refused {
                    reason: "its sign-in no longer works".into(),
                    recheck_at: now + chrono::Duration::hours(1),
                    at: now,
                },
            );
        };

        turned_away(work);
        turned_away(next);
        for refused in [
            d.handoff(a, &ask, By::you()).await.unwrap_err(),
            d.machine_handoff_preview("devbox", there, &ask)
                .await
                .unwrap_err(),
        ] {
            assert!(refused.to_string().contains("isn't signed in"), "{refused}");
        }

        d.0.state.lock().refused.clear();
        for login in [work, next] {
            assert!(d.hub_model_held(login, held_for_fable()));
        }
        for refused in [
            d.handoff(a, &ask, By::you()).await.unwrap_err(),
            d.machine_handoff_preview("devbox", there, &ask)
                .await
                .unwrap_err(),
        ] {
            assert!(matches!(refused, DeskError::Conflict(_)), "{refused:?}");
            let said = refused.to_string();
            assert!(
                said.contains("Work (held for Fable, resets ")
                    && said.contains("Next (held for Fable, resets ")
                    && !said.contains("signed in"),
                "{said}"
            );
        }
        // One named that isn't there is still told as before.
        let gone = crate::handoff::Ask {
            account: Some(Some(Uuid::new_v4())),
            ..ask
        };
        let refused = d.handoff(a, &gone, By::you()).await.unwrap_err();
        assert!(refused.to_string().contains("isn't signed in"), "{refused}");
    })
    .await;
}

/// A stop on one model's window that gives no reset: 16 minutes on, the hub
/// may try the model again, and still no session is moved or started there.
#[tokio::test]
async fn a_models_stop_with_no_reset_said_still_bars_moves_after_sixteen_minutes() {
    use workforce_common::model_limit::{ModelHold, INCLUDED_WINDOW};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", USAGE, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let at = chrono::Utc::now() - chrono::Duration::minutes(16);
        let hold = ModelHold {
            model: "fable".into(),
            window: Some(INCLUDED_WINDOW.into()),
            until: at + chrono::Duration::minutes(15),
            said: false,
            at,
            over_at: None,
        };
        assert!(d.hub_model_held(next, hold.clone()));
        assert!(d.pool_models(next).0.is_empty(), "the hub tries it again");
        let before = probes_on(dir.path(), USAGE);
        let moved = d.switch_account(a, Some(next), None).await;
        assert!(matches!(moved, Err(DeskError::AtLimit(_))), "{moved:?}");
        assert_eq!(probes_on(dir.path(), USAGE), before);
        assert!(d.hub_model_held(work, hold));
        assert!(d.create(session(dir.path(), None), None).await.is_err());
    })
    .await;
}

/// Changes what is kept of login `id`.
fn work_standing_mut(
    d: &Desk,
    id: Uuid,
    change: impl FnOnce(&mut crate::engine_accounts::Standing),
) {
    change(d.0.state.lock().standing.entry(Some(id)).or_default());
}

/// A refusal Claude Code wrote at `at`, on the weekly window resetting at
/// `resets`.
fn weekly_refusal(
    at: chrono::DateTime<chrono::Utc>,
    resets: chrono::DateTime<chrono::Utc>,
) -> crate::limit::LimitHit {
    crate::limit::LimitHit {
        window: Some("seven_day".into()),
        resets_at: Some(resets),
        at: Some(at),
        model: None,
    }
}

#[tokio::test]
async fn signing_in_again_ends_an_accounts_stop_here_and_in_the_hubs_pool() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, key_options(dir.path(), keys.clone())).await;
        let (work, _, a, _) = two_on_work(&d, dir.path()).await;
        let now = chrono::Utc::now();
        let week = now + chrono::Duration::days(3);
        // Refused this morning, by a session and by the hub's own call.
        let morning = now - chrono::Duration::hours(3);
        {
            let mut st = d.0.state.lock();
            let raw = Desk::raw_running(&st, a);
            Desk::mark_session_hit(&mut st, a, &raw, Some(&weekly_refusal(morning, week)));
        }
        d.hub_cooling(work, week, morning + chrono::Duration::minutes(1));
        assert_eq!(work_standing(&d, work).full(now), Some(Some(week)));
        assert_eq!(d.pool_accounts()[0], (work, Some(week), None));
        // Signed in again: the stop is over, and the hub's pool is told
        // since when, so its own cooldown from before ends too.
        let token = crate::engine_accounts::AccountToken::new(GOOD).unwrap();
        d.renew_account(keys.clone(), work, &token).await.unwrap();
        let after = chrono::Utc::now();
        assert_eq!(work_standing(&d, work).full(after), None);
        let (id, full, cleared) = d.pool_accounts()[0];
        assert_eq!((id, full), (work, None));
        assert!(
            cleared.is_some_and(|c| c >= now && c <= after),
            "{cleared:?}"
        );
        // What was heard before it, told again (the hub still cooling, the
        // transcript's line read again), locks nothing.
        d.hub_cooling(work, week, morning + chrono::Duration::minutes(1));
        {
            let mut st = d.0.state.lock();
            let raw = Desk::raw_running(&st, a);
            Desk::mark_session_hit(&mut st, a, &raw, Some(&weekly_refusal(morning, week)));
        }
        assert_eq!(work_standing(&d, work).full(chrono::Utc::now()), None);
        // A refusal since does.
        std::thread::sleep(std::time::Duration::from_millis(5));
        d.hub_cooling(work, week, chrono::Utc::now());
        assert_eq!(
            work_standing(&d, work).full(chrono::Utc::now()),
            Some(Some(week))
        );
    })
    .await;
}

#[tokio::test]
async fn a_call_that_succeeds_on_an_account_ends_its_stop() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let (work, _, a, _) = two_on_work(&d, dir.path()).await;
        let now = chrono::Utc::now();
        let week = now + chrono::Duration::days(3);
        d.hub_cooling(work, week, now - chrono::Duration::minutes(5));
        assert!(work_standing(&d, work).full(now).is_some());
        // The hub's own call on it succeeded.
        d.hub_served(work, chrono::Utc::now());
        assert_eq!(work_standing(&d, work).full(chrono::Utc::now()), None);
        assert!(d.pool_accounts()[0].2.is_some(), "the pool is told");
        // Refused again, then a session's turn on it ends well.
        std::thread::sleep(std::time::Duration::from_millis(5));
        let refused = chrono::Utc::now();
        d.hub_cooling(work, week, refused);
        assert!(work_standing(&d, work).full(chrono::Utc::now()).is_some());
        std::thread::sleep(std::time::Duration::from_millis(5));
        {
            let mut st = d.0.state.lock();
            let raw = Desk::raw_running(&st, a);
            // A reply written before that refusal, read late, ends nothing:
            // the refusal is newer.
            let earlier = refused - chrono::Duration::milliseconds(1);
            assert_eq!(Desk::mark_ok(&mut st, &raw, earlier), Some(false));
            assert_eq!(
                Desk::mark_ok(&mut st, &raw, chrono::Utc::now()),
                Some(true),
                "it ended a stop"
            );
        }
        assert_eq!(work_standing(&d, work).full(chrono::Utc::now()), None);
        // A transcript's refusal from before that success, read late, is over.
        {
            let mut st = d.0.state.lock();
            let raw = Desk::raw_running(&st, a);
            let before = now - chrono::Duration::minutes(1);
            Desk::mark_session_hit(&mut st, a, &raw, Some(&weekly_refusal(before, week)));
        }
        assert_eq!(work_standing(&d, work).full(chrono::Utc::now()), None);
    })
    .await;
}

async fn until_need(d: &Desk) -> crate::engine_accounts::AccountNeed {
    until(|| d.account_needs().into_iter().next()).await
}

/// A weekly window only, as Claude Code reports a plan now: `used`,
/// resetting at `resets`.
fn weekly(used: f64, resets: chrono::DateTime<chrono::Utc>) -> serde_json::Value {
    serde_json::json!([{ "used": used, "resets": resets.to_rfc3339(), "minutes": 10_080 }])
}

/// `secs` from now, to the second.
fn in_secs(secs: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp() + secs, 0).unwrap()
}

/// Work's session `a` (the only one on Work: `b` is on Personal), its
/// process started an hour ago and taken back since.
async fn one_on_work_started_an_hour_ago(d: &Desk, dir: &Path) -> (Uuid, Uuid, Uuid, Uuid) {
    let (work, personal, a, b) = two_on_work(d, dir).await;
    d.change(b, |r, _| r.account = Some(personal));
    d.0.state.lock().live.get_mut(&a).unwrap().started_at =
        chrono::Utc::now() - chrono::Duration::hours(1);
    (work, personal, a, b)
}

/// A `/login` in a session's whole transcript at `first`, and the weekly
/// limit it stopped on a minute before, resetting at `resets`.
fn login_at(
    first: chrono::DateTime<chrono::Utc>,
    resets: Option<chrono::DateTime<chrono::Utc>>,
) -> crate::transcript::SignedInAgain {
    crate::transcript::SignedInAgain {
        first_at: first,
        last_id: format!("login-{}", first.timestamp()),
        last_at: first,
        hit_before: resets.map(|r| {
            (
                first - chrono::Duration::minutes(1),
                crate::limit::LimitHit {
                    window: Some("seven_day".into()),
                    resets_at: Some(r),
                    at: None,
                    model: None,
                },
            )
        }),
    }
}

fn work_standing(d: &Desk, work: Uuid) -> crate::engine_accounts::Standing {
    Desk::standing_of(&d.0.state.lock(), Some(work))
}

#[tokio::test]
async fn a_login_found_after_the_fact_takes_back_what_was_filed_as_its_account_and_keeps_its_limit()
{
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, _) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        let now = chrono::Utc::now();
        let login = now - chrono::Duration::minutes(10);
        let work_resets = in_secs(4 * 86_400);
        // Signed in again inside ten minutes ago, unheard: what it reported
        // since, the sign-in's plan, was filed as Work's.
        d.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
        let read_at = work_standing(&d, work).read_at.unwrap();
        assert_eq!(
            plans.0.lock().last().unwrap().ids,
            vec![format!("desk-account:{work}")]
        );
        assert!(d
            .accounts()
            .iter()
            .any(|x| x.id == work && x.sessions == vec![a]));
        // Found as the hub takes it back: Work stopped on its weekly limit
        // just before.
        d.login_scan_done(a, Some(login_at(login, Some(work_resets))))
            .await;
        assert!(
            d.0.state.lock().relogged.contains(&a),
            "it runs on the sign-in"
        );
        let s = work_standing(&d, work);
        assert!(
            s.windows.is_empty(),
            "the sign-in's reading is no longer Work's"
        );
        assert_eq!(
            s.full(now),
            Some(Some(work_resets)),
            "Work is full until it resets"
        );
        assert_eq!(
            plans.1.lock().clone(),
            vec![(
                vec![format!("desk-account:{work}")],
                Some(read_at),
                Some(login - chrono::Duration::minutes(1))
            )],
            "only the reading it filed is forgotten, its limit kept instead"
        );
        assert!(
            d.accounts()
                .iter()
                .any(|x| x.id == work && x.sessions.is_empty()),
            "not on Work any more"
        );
        // Seen once: found again, nothing more is taken back.
        d.login_scan_done(a, Some(login_at(login, None))).await;
        assert_eq!(plans.1.lock().len(), 1);
        // What it reports now is the sign-in's.
        d.report_usage(weekly(27.0, in_secs(6 * 86_400)), Some(a));
        assert_eq!(plans.0.lock().last().unwrap().ids, vec![gmail().plan_id()]);
    })
    .await;
}

#[tokio::test]
async fn a_login_from_before_its_process_started_is_not_one_inside_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, _) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        d.report_usage(weekly(40.0, in_secs(86_400)), Some(a));
        d.login_scan_done(
            a,
            Some(login_at(
                chrono::Utc::now() - chrono::Duration::hours(2),
                None,
            )),
        )
        .await;
        assert!(!d.0.state.lock().relogged.contains(&a));
        assert_eq!(
            work_standing(&d, work).windows.len(),
            1,
            "Work's reading stands"
        );
        assert!(plans.1.lock().is_empty());
    })
    .await;
}

#[tokio::test]
async fn only_what_the_session_itself_wrote_of_its_account_is_taken_back() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, b) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        let login = chrono::Utc::now() - chrono::Duration::minutes(10);
        // Another session on Work too, running: it reports Work's own plan
        // last, then the pool finds Work at its limit.
        d.change(b, |r, _| r.account = Some(work));
        d.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
        d.report_usage(weekly(55.0, in_secs(2 * 86_400)), Some(b));
        let pool_until = in_secs(3600);
        d.hub_cooling(work, pool_until, chrono::Utc::now());
        d.login_scan_done(a, Some(login_at(login, None))).await;
        assert!(d.0.state.lock().relogged.contains(&a));
        let s = work_standing(&d, work);
        assert_eq!(s.windows[0].used_percent, 55.0, "b's reading stands");
        assert_eq!(s.hit_until, Some(pool_until), "the pool's stop stands");
        assert!(plans.1.lock().iter().all(|(_, exact, _)| exact.is_none()));
    })
    .await;
}

#[tokio::test]
async fn what_the_session_wrote_last_is_taken_back_though_another_runs_on_the_account() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, b) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        d.change(b, |r, _| r.account = Some(work));
        d.report_usage(weekly(55.0, in_secs(2 * 86_400)), Some(b));
        d.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
        let read_at = work_standing(&d, work).read_at;
        d.login_scan_done(
            a,
            Some(login_at(
                chrono::Utc::now() - chrono::Duration::minutes(10),
                None,
            )),
        )
        .await;
        assert!(work_standing(&d, work).windows.is_empty());
        assert_eq!(plans.1.lock()[0].1, read_at);
    })
    .await;
}

#[tokio::test]
async fn a_closed_sessions_reading_since_the_login_is_never_taken_back() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, b) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        d.change(b, |r, _| r.account = Some(work));
        d.report_usage(weekly(55.0, in_secs(2 * 86_400)), Some(b));
        // b is gone since: what it wrote is still its own.
        d.0.state.lock().live.remove(&b);
        d.login_scan_done(
            a,
            Some(login_at(
                chrono::Utc::now() - chrono::Duration::minutes(10),
                None,
            )),
        )
        .await;
        assert_eq!(work_standing(&d, work).windows[0].used_percent, 55.0);
        assert!(plans.1.lock().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_login_to_the_same_account_takes_nothing_back() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, _) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        // This computer's sign-in is Work: a /login to it again is Work still.
        d.link_own_sign_in(Some(work)).await.unwrap();
        d.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
        d.login_scan_done(
            a,
            Some(login_at(
                chrono::Utc::now() - chrono::Duration::minutes(10),
                None,
            )),
        )
        .await;
        assert_eq!(work_standing(&d, work).windows.len(), 1);
        assert!(plans.1.lock().is_empty());
        assert!(
            d.accounts()
                .iter()
                .any(|x| x.id == work && x.sessions == vec![a]),
            "it counts on Work, the account its sign-in is"
        );
    })
    .await;
}

#[tokio::test]
async fn a_login_seen_in_the_tail_keeps_the_stop_its_account_had_before_as_its_reading() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, _) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        let resets = in_secs(86_400);
        let hit_at = chrono::Utc::now() - chrono::Duration::minutes(20);
        {
            let mut st = d.0.state.lock();
            let raw = super::identities::Raw::Account(work);
            Desk::mark_session_hit_at(
                &mut st,
                a,
                &raw,
                Some(&crate::limit::LimitHit {
                    window: Some("seven_day".into()),
                    resets_at: Some(resets),
                    at: None,
                    model: None,
                }),
                hit_at,
            );
        }
        d.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
        let login = chrono::Utc::now() - chrono::Duration::minutes(10);
        d.login_in_transcript(a, Some(("tail-login".into(), login)))
            .await;
        assert_eq!(
            work_standing(&d, work).full(chrono::Utc::now()),
            Some(Some(resets))
        );
        assert_eq!(
            plans.1.lock()[0].2,
            Some(hit_at),
            "at its limit, never \"no reading yet\""
        );
    })
    .await;
}

#[tokio::test]
async fn what_a_session_reports_while_its_transcript_is_read_waits_and_is_filed_as_its_sign_ins() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, _) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        d.0.state.lock().scan_pending.insert(a);
        let reported = plans.0.lock().len();
        d.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
        stops_on_its_limit(&d, a).await;
        assert_eq!(plans.0.lock().len(), reported, "waits");
        assert!(
            work_standing(&d, work).hit_at.is_none(),
            "its stop waits too"
        );
        d.login_scan_done(
            a,
            Some(login_at(
                chrono::Utc::now() - chrono::Duration::minutes(10),
                None,
            )),
        )
        .await;
        assert!(d.0.state.lock().scan_pending.is_empty());
        assert_eq!(plans.0.lock().last().unwrap().ids, vec![gmail().plan_id()]);
        let st = d.0.state.lock();
        assert!(st
            .standing
            .get(&Some(work))
            .is_none_or(|s| s.read_at.is_none() && s.hit_at.is_none()));
        assert!(st
            .own_standing
            .get(&gmail().key)
            .is_some_and(|s| s.hit_at.is_some() && s.read_at.is_some()));
    })
    .await;
}

/// A `/login` handled before the hub restarted, told of again by its
/// session's transcript while that is still searched, is left for the search
/// to find: what was reported since is taken back.
#[tokio::test]
async fn a_login_handled_before_a_restart_is_still_found_by_the_scan_under_way() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        let (work, _, a, _) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        d.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
        assert!(work_standing(&d, work).read_at.is_some());
        let login = chrono::Utc::now() - chrono::Duration::minutes(10);
        {
            let mut st = d.0.state.lock();
            st.logins_at.insert(a, login);
            st.scan_pending.insert(a);
        }
        let found = login_at(login, None);
        d.login_in_transcript(a, Some((found.last_id.clone(), login)))
            .await;
        assert!(!d.0.state.lock().relogged.contains(&a), "left for the scan");
        d.login_scan_done(a, Some(found)).await;
        assert!(d.0.state.lock().relogged.contains(&a));
        assert_eq!(work_standing(&d, work).read_at, None, "taken back");
    })
    .await;
}

/// The hub stops after a `/login` is found inside a session and before what
/// the session reported since is taken back from its account. Nothing kept
/// says it was found, whatever else is saved meanwhile, so the next start
/// looks for it again and takes that back.
#[tokio::test]
async fn a_login_found_as_the_hub_stops_is_found_again_and_taken_back_at_its_next_start() {
    use super::identities::RELOGGED;
    for scanned in [true, false] {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut o = signed_out_options(dir.path(), Arc::new(MemoryKeys::default()));
            o.holder = Some(super::HolderOptions {
                socket,
                token: crate::holder::tests::TOKEN.into(),
            });
            std::fs::write(dir.path().join("signed-out"), "gmail").unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let plans = Arc::new(Plans::default());
            let hub = async |cancel: &CancellationToken| {
                let floor = super::Floor {
                    plans: Some(plans.clone()),
                    ..Default::default()
                };
                let store = DeskStore::from_pool(pool.clone());
                Desk::start(store, o.clone(), floor, cancel.clone())
                    .await
                    .unwrap()
            };
            // The sessions kept as signed in again, once `ready` says so.
            let kept = async |d: &Desk, ready: &dyn Fn(&[String]) -> bool| {
                for _ in 0..1600 {
                    let e = d.0.store.state(RELOGGED).await.unwrap();
                    let ids: Vec<String> = e
                        .map(|e| serde_json::from_value(e.value).unwrap())
                        .unwrap_or_default();
                    if ready(&ids) {
                        return ids;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                panic!("never kept so");
            };
            // The reading made since the `/login`, as Work's.
            let filed = |s: &crate::engine_accounts::Standing| {
                s.windows.iter().any(|w| w.used_percent == 26.0)
            };

            let stops = CancellationToken::new();
            let first = hub(&stops).await;
            first.set_auto_switch(false).await.unwrap();
            first.read_engine_now(Engine::Claude).await;
            let (work, _, a, b) = two_on_work(&first, dir.path()).await;
            // The other one signed in again inside, and is kept so.
            first.signed_in_inside(b).await;
            kept(&first, &|ids| ids == [b.to_string()]).await;

            // From here on no read of the sign-in ends on this hub.
            let gate = first.0.engine_reads[&Engine::Claude].clone();
            let reading = gate.lock().await;
            let typed = chrono::Utc::now();
            let at = typed.to_rfc3339();
            let line = |uuid: &str, said: &str| {
                serde_json::json!({
                    "type": "user", "uuid": uuid, "timestamp": at,
                    "message": { "role": "user", "content": said },
                })
                .to_string()
            };
            let lines = [
                line("in-1", "<command-name>/login</command-name>"),
                line(
                    "in-1s",
                    "<local-command-stdout>Login successful</local-command-stdout>",
                ),
            ];
            transcript_says(&first, dir.path(), a, &lines);
            first.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
            assert!(filed(&work_standing(&first, work)));
            let looking = tokio::spawn({
                let d = first.clone();
                async move {
                    let login = "in-1".to_string();
                    if scanned {
                        let found = crate::transcript::SignedInAgain {
                            first_at: typed,
                            last_id: login,
                            last_at: typed,
                            hit_before: None,
                        };
                        d.login_scan_done(a, Some(found)).await;
                    } else {
                        d.login_in_transcript(a, Some((login, typed))).await;
                    }
                }
            });
            until(|| first.0.state.lock().relogged.contains(&a).then_some(())).await;
            // Saved for another reason: the other one started afresh.
            first.started_afresh(b);
            let ids = kept(&first, &|ids| !ids.contains(&b.to_string())).await;
            assert!(ids.is_empty(), "found, not taken back: {ids:?}");
            assert!(filed(&work_standing(&first, work)));
            // That reading is saved as Work's, for the next start to read.
            first.standing_changed();
            assert!(first.write_standing().await);
            let standing = first.0.store.state(super::accounts::STANDING).await;
            let standing = standing.unwrap().unwrap().value;
            let read = &standing["standing"][&work.to_string()]["readAt"];
            assert!(read.is_string(), "{read}");
            first.persisted().await;
            looking.abort();
            let port = first.0.hook_port;
            stops.cancel();
            until(|| {
                let released = first.0.holder.lock().is_none();
                let free = std::net::TcpListener::bind(("127.0.0.1", port)).is_ok();
                (released && free).then_some(())
            })
            .await;
            assert!(plans.1.lock().is_empty(), "nothing taken back yet");

            let second = hub(&CancellationToken::new()).await;
            // Its turn may end, and its transcript be read, before that.
            second
                .login_in_transcript(a, Some(("in-1".into(), typed)))
                .await;
            let ids = kept(&second, &|ids| !ids.is_empty()).await;
            assert_eq!(ids, [a.to_string()], "found again");
            until(|| {
                let st = second.0.state.lock();
                (st.relogged.contains(&a) && st.scan_pending.is_empty()).then_some(())
            })
            .await;
            assert!(!filed(&work_standing(&second, work)), "taken back");
            assert!(!plans.1.lock().is_empty(), "from its card too");
            // Kept as signed in again only once that was written.
            let standing = second.0.store.state(super::accounts::STANDING).await;
            let standing = standing.unwrap().unwrap().value;
            let read = &standing["standing"][&work.to_string()]["readAt"];
            assert!(!read.is_string(), "{read}");
            for id in [a, b] {
                second.stop(id, None).unwrap();
            }
            drop(reading);
            holder_cancel.cancel();
        })
        .await;
    }
}

#[tokio::test]
async fn what_waited_on_a_scan_that_found_nothing_is_filed_as_it_was() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, _) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        d.0.state.lock().scan_pending.insert(a);
        d.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
        d.login_scan_done(a, None).await;
        assert_eq!(
            plans.0.lock().last().unwrap().ids,
            vec![format!("desk-account:{work}")]
        );
        assert!(!d.0.state.lock().relogged.contains(&a));
    })
    .await;
}

#[tokio::test]
async fn a_scan_that_ends_however_it_ends_files_what_waited_on_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let plans = Arc::new(Plans::default());
        let d = signed_in_as_gmail(pool, dir.path(), plans.clone()).await;
        let (work, _, a, _) = one_on_work_started_an_hour_ago(&d, dir.path()).await;
        d.0.state.lock().scan_pending.insert(a);
        d.report_usage(weekly(26.0, in_secs(6 * 86_400)), Some(a));
        // Its scan's task gone (timed out, or a panic): dropped, released.
        let task = tokio::spawn({
            let d = d.clone();
            async move {
                let _release = super::identities::ScanRelease::new(d, a);
                panic!("the scan failed");
            }
        });
        assert!(task.await.is_err());
        assert!(d.0.state.lock().scan_pending.is_empty());
        assert_eq!(
            plans.0.lock().last().unwrap().ids,
            vec![format!("desk-account:{work}")],
            "filed as it was"
        );
    })
    .await;
}

#[test]
fn a_sessions_waiting_drops_only_its_own_oldest_readings_never_a_stop() {
    use super::identities::{Waiting, WAITING_MAX};
    let mut st = super::State::default();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let at = |n: i64| chrono::DateTime::from_timestamp(1_794_000_000 + n, 0).unwrap();
    Waiting::Hit(a, None, at(0)).wait(&mut st);
    for n in 0..WAITING_MAX as i64 {
        Waiting::Usage(serde_json::Value::Null, b, at(n)).wait(&mut st);
    }
    for n in 1..=(WAITING_MAX as i64 + 5) {
        Waiting::Usage(serde_json::Value::Null, a, at(n)).wait(&mut st);
    }
    let of = |id: Uuid, hit: bool| {
        st.scan_waiting
            .iter()
            .filter(|w| match w {
                Waiting::Usage(_, s, _) => !hit && *s == id,
                Waiting::Hit(s, _, _) => hit && *s == id,
            })
            .count()
    };
    assert_eq!(of(a, true), 1, "its stop is kept");
    assert_eq!(of(a, false), WAITING_MAX);
    assert_eq!(of(b, false), WAITING_MAX, "another session's untouched");
    let oldest_a = st.scan_waiting.iter().find_map(|w| match w {
        Waiting::Usage(_, s, t) if *s == a => Some(*t),
        _ => None,
    });
    assert_eq!(oldest_a, Some(at(6)), "its oldest dropped first");
}

#[tokio::test]
async fn which_account_this_computers_sign_in_is_is_asked_while_unknown_with_no_switch_waiting() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        assert!(
            d.account_needs().is_empty(),
            "no account to be: nothing to ask"
        );
        let gmail_account = paste(&d, "Alex Gmail", GOOD, true).await;
        let need = until(|| d.account_needs().into_iter().next()).await;
        assert!(
            matches!(&need, AccountNeed::WhichSignIn { email: Some(e), .. } if e == "kim@example.com"),
            "{need:?}"
        );
        assert_eq!(
            need.id(),
            format!("which-sign-in:{}", gmail().key),
            "asked of this sign-in"
        );
        d.link_own_sign_in(Some(gmail_account)).await.unwrap();
        assert!(d.account_needs().is_empty(), "answered");
        assert_eq!(
            d.own_plan_key(),
            d.account_plan_key(gmail_account),
            "this computer's card is the account's"
        );
    })
    .await;
}

#[tokio::test]
async fn not_now_for_which_account_the_sign_in_is_outlives_a_restart_and_holds_for_that_sign_in_alone(
) {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool.clone(), dir.path(), Arc::new(Plans::default())).await;
        paste(&d, "Alex Gmail", GOOD, true).await;
        let need = until(|| d.account_needs().into_iter().next()).await;
        d.put_off(need.id());
        assert!(d.account_needs().is_empty());
        let mut kept = false;
        for _ in 0..200 {
            let e = d.0.store.state(super::accounts::PUT_OFF).await.unwrap();
            if e.is_some_and(|e| e.value.as_array().is_some_and(|v| v.len() == 1)) {
                kept = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(kept, "kept for the hub's next start");
        drop(d);
        let again = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        again.accounts_moved().await;
        assert!(
            !again
                .account_needs()
                .iter()
                .any(|n| matches!(n, AccountNeed::WhichSignIn { .. })),
            "not asked again after a restart"
        );
        // Signed in as another: asked of that one, and the last one's "Not
        // now" is gone with it.
        cli_signs_in_as(&again, dir.path(), "star").await;
        again.accounts_moved().await;
        assert!(
            !again
                .0
                .state
                .lock()
                .put_off
                .contains(&format!("which-sign-in:{}", gmail().key)),
            "a sign-in no longer had keeps no answer"
        );
        let need = until(|| {
            again
                .account_needs()
                .into_iter()
                .find(|n| matches!(n, AccountNeed::WhichSignIn { .. }))
        })
        .await;
        assert_eq!(need.id(), format!("which-sign-in:{}", star().key));
    })
    .await;
}

#[tokio::test]
async fn no_key_is_current_until_this_computers_sign_in_is_read() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = signed_in_as_gmail(pool, dir.path(), Arc::new(Plans::default())).await;
        assert!(d.current_plan_keys().is_some());
        d.0.state.lock().own_read = false;
        assert_eq!(
            d.current_plan_keys(),
            None,
            "not yet known: nothing dropped"
        );
    })
    .await;
}

#[tokio::test]
async fn with_no_claude_code_here_its_sign_in_is_read_as_none_and_keys_are_current() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        DeskStore::migrate(&pool).await.unwrap();
        let mut o = signed_out_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.programs.remove(&Engine::Claude);
        let d = Desk::start(
            DeskStore::from_pool(pool),
            o,
            super::Floor {
                plans: Some(Arc::new(Plans::default())),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        d.read_engine_now(Engine::Claude).await;
        assert!(d.0.state.lock().own_read);
        assert!(d.current_plan_keys().is_some(), "the filter is on");
    })
    .await;
}

#[tokio::test]
async fn an_account_whose_sign_in_is_gone_is_signed_in_again_and_keeps_everything_else() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, account_options(dir.path(), keys.clone())).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        // Its sign-in goes from the store: Desk finds out when it reads it.
        keys.delete(work).unwrap();
        d.change(s.id, |r, _| r.state = SessionState::Idle);
        assert!(d.switch_account(s.id, Some(work), None).await.is_err());
        assert_eq!(d.sign_in_problems().len(), 1);
        assert!(!d.accounts()[0].signed_in);

        // Through the engine's own sign-in: its token goes to the same account.
        let Added::SignIn { sign_in } = d
            .sign_in_again(
                work,
                SignInAgain {
                    token: None,
                    remote: false,
                },
            )
            .await
            .unwrap()
        else {
            panic!("no token: it signs in");
        };
        assert_eq!(sign_in.name, "Work");
        let state = || {
            d.account_sign_ins()
                .into_iter()
                .find(|x| x.id == sign_in.id)
                .map(|x| x.state)
        };
        for _ in 0..200 {
            if matches!(state(), Some(SignInState::Code { .. })) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        d.sign_in_code(sign_in.id, "c0de").unwrap();
        for _ in 0..200 {
            if matches!(state(), Some(SignInState::Done { .. })) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(state(), Some(SignInState::Done { account: work }));
        let views = d.accounts();
        assert_eq!(views.len(), 1, "no new account");
        assert!(
            views[0].id == work
                && views[0].name == "Work"
                && views[0].is_default
                && views[0].signed_in
        );
        assert!(d.sign_in_problems().is_empty());
        assert_eq!(
            keys.get(work).unwrap().map(|t| t.expose().to_string()),
            Some("sk-ant-oat01-good-c0de-0123456789012345678901234567890123".to_string())
        );

        // What Desk knew of which Anthropic account it was is forgotten
        // when it signs in again: the new sign-in may be another one.
        let link = crate::identity::Link {
            identity: crate::identity::Identity {
                key: "k-before".into(),
                email: Some("before@example.com".into()),
            },
            by: crate::identity::LinkedBy::Manual,
            at: chrono::Utc::now(),
        };
        d.0.store.put_account_link(work, Some(&link)).await.unwrap();
        {
            let mut st = d.0.state.lock();
            st.links.insert(work, link);
            st.standing.insert(Some(work), Default::default());
            st.prints
                .entry(super::identities::Raw::Account(work))
                .or_default();
        }

        // By a pasted token: checked, then kept for it.
        let refused = d
            .sign_in_again(
                work,
                SignInAgain {
                    token: Some("sk-ant-oat01-bad".into()),
                    remote: false,
                },
            )
            .await;
        assert!(refused.is_err());
        let Added::Account { account } = d
            .sign_in_again(
                work,
                SignInAgain {
                    token: Some(OTHER.into()),
                    remote: false,
                },
            )
            .await
            .unwrap()
        else {
            panic!("a pasted token signs in at once");
        };
        assert_eq!((account.id, account.name.as_str()), (work, "Work"));
        assert_eq!(
            keys.get(work).unwrap().map(|t| t.expose().to_string()),
            Some(OTHER.to_string())
        );
        {
            let st = d.0.state.lock();
            assert!(!st.links.contains_key(&work), "its link is forgotten");
            // What it knew of its plan goes; only when it was signed in
            // again stays, so a stop from before is over.
            let standing = &st.standing[&Some(work)];
            assert!(standing.signed_in_at.is_some());
            assert_eq!(
                standing,
                &crate::engine_accounts::Standing {
                    signed_in_at: standing.signed_in_at,
                    ..Default::default()
                }
            );
            assert!(!st
                .prints
                .contains_key(&super::identities::Raw::Account(work)));
        }
        assert!(
            !d.0.store.account_links().await.unwrap().contains_key(&work),
            "and forgotten in the store, so a restart doesn't bring it back"
        );
        assert!(matches!(
            d.sign_in_again(Uuid::new_v4(), SignInAgain::default())
                .await,
            Err(DeskError::Invalid(_))
        ));
    })
    .await;
}

#[tokio::test]
async fn one_models_limit_spent_never_fills_the_account_and_extra_usage_spent_does() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let (work, _, a, _) = two_on_work(&d, dir.path()).await;
        let now = chrono::Utc::now();
        let december = now + chrono::Duration::days(20);
        let week = now + chrono::Duration::days(3);
        // The session at 34% and the week at 41%.
        d.report_usage(both(34.0, 41.0, (3600, 86_400)), Some(a));
        {
            let mut st = d.0.state.lock();
            let raw = Desk::raw_running(&st, a);
            let hit = |window: &str, resets| crate::limit::LimitHit {
                window: Some(window.into()),
                resets_at: Some(resets),
                at: None,
                model: None,
            };
            // Opus's weekly window spent.
            Desk::mark_session_hit(&mut st, a, &raw, Some(&hit("seven_day_opus", week)));
        }
        let standing = work_standing(&d, work);
        assert_eq!(standing.full(now), None, "{standing:?}");
        assert_eq!(standing.hit_until, None);
        // A new session starts on the account.
        d.create(session(dir.path(), None), None).await.unwrap();
        // A turn Claude Code starts by itself is one too.
        let token = d.0.state.lock().live[&a].token.clone();
        let woken = serde_json::json!({
            "hook_event_name": "UserPromptSubmit",
            "prompt": "<task-notification>\n<status>completed</status>\n</task-notification>",
        });
        d.hook(a, &token, woken.to_string().as_bytes()).await;
        assert!(d.0.state.lock().turns_began.contains_key(&a));
        // Extra usage spent until December: nothing of the plan's while it is
        // known to have room, well below full in an older reading or below it
        // in this turn's own.
        let credit = |used: f64, this_turn: bool| {
            if this_turn {
                d.prompted(a, "Go on".into(), true);
            }
            let window = |minutes, resets_at| crate::usage::LimitWindow {
                used_percent: used,
                resets_at: Some(resets_at),
                minutes,
            };
            {
                let mut st = d.0.state.lock();
                let s = st.standing.get_mut(&Some(work)).unwrap();
                s.read_at = Some(chrono::Utc::now());
                s.windows = vec![
                    window(300, now + chrono::Duration::hours(1)),
                    window(10_080, week),
                ];
            }
            if !this_turn {
                d.prompted(a, "Go on".into(), true);
            }
            let mut st = d.0.state.lock();
            let raw = Desk::raw_running(&st, a);
            let hit = crate::limit::LimitHit {
                window: Some("overage".into()),
                resets_at: Some(december),
                at: None,
                model: None,
            };
            Desk::mark_session_hit(&mut st, a, &raw, Some(&hit));
        };
        for (used, this_turn) in [(41.0, false), (90.0, true)] {
            credit(used, this_turn);
            let standing = work_standing(&d, work);
            assert_eq!(standing.hit_at, None, "{used}: {standing:?}");
        }
        // Nearly full when last read, before this turn: it may be full now,
        // and no reset was said.
        credit(90.0, false);
        let standing = work_standing(&d, work);
        assert_eq!(standing.hit_until, None, "not December: {standing:?}");
        let (hours, days) = (chrono::Duration::hours, chrono::Duration::days);
        assert!(standing.at_limit(now + hours(6)).is_some());
        assert_eq!(standing.at_limit(now + days(8)), None);
        // Extra usage spent while a reading shows the weekly window at
        // 100%: the plan is full after all, until that window resets.
        {
            let mut st = d.0.state.lock();
            let s = st.standing.get_mut(&Some(work)).unwrap();
            s.read_at = Some(chrono::Utc::now());
            s.windows = vec![crate::usage::LimitWindow {
                used_percent: 100.0,
                resets_at: Some(week),
                minutes: 10_080,
            }];
            let raw = Desk::raw_running(&st, a);
            let hit = crate::limit::LimitHit {
                window: Some("overage".into()),
                resets_at: Some(december),
                at: None,
                model: None,
            };
            Desk::mark_session_hit(&mut st, a, &raw, Some(&hit));
        }
        let standing = work_standing(&d, work);
        assert_eq!(standing.hit_until, Some(week), "not December: {standing:?}");
        {
            let mut st = d.0.state.lock();
            let s = st.standing.get_mut(&Some(work)).unwrap();
            s.windows.clear();
            s.hit_at = None;
            s.hit_until = None;
            s.hit_window = None;
        }
        // The plan's own weekly window is a stop that fills it, and the
        // refusal says which and when.
        {
            let mut st = d.0.state.lock();
            let raw = Desk::raw_running(&st, a);
            let hit = crate::limit::LimitHit {
                window: Some("seven_day".into()),
                resets_at: Some(week),
                at: None,
                model: None,
            };
            Desk::mark_session_hit(&mut st, a, &raw, Some(&hit));
        }
        assert_eq!(work_standing(&d, work).full(now), Some(Some(week)));
    })
    .await;
}

/// A stop on Fable alone, resetting at `resets`.
fn fable_stop(resets: Option<chrono::DateTime<chrono::Utc>>) -> crate::limit::LimitHit {
    use workforce_common::model_limit::{ModelNotice, INCLUDED_WINDOW};
    crate::limit::LimitHit {
        window: Some(INCLUDED_WINDOW.into()),
        resets_at: resets,
        at: None,
        model: Some(ModelNotice::Limit("fable")),
    }
}

#[tokio::test]
async fn a_sessions_stop_on_one_model_holds_its_login_for_that_model_and_reaches_the_hub() {
    use crate::limit::{LimitHit, TurnFailure};
    use workforce_common::model_limit::ModelNotice;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let (work, _, a, _) = two_on_work(&d, dir.path()).await;
        let now = chrono::Utc::now();
        let resets = now + chrono::Duration::days(2);
        let raw = Desk::raw_running(&d.0.state.lock(), a);
        let stops = |failure: TurnFailure| {
            d.0.state.lock().turn_failures.insert(a, failure);
        };

        // Heard in words first, with no reset said.
        let words = LimitHit::in_words("You've hit your Fable limit");
        stops(TurnFailure::Limit(words.clone()));
        Desk::mark_session_hit(&mut d.0.state.lock(), a, &raw, Some(&words));
        let (holds, _) = d.pool_models(work);
        assert_eq!((holds.len(), holds[0].said), (1, false));
        assert_eq!(work_standing(&d, work).full(chrono::Utc::now()), None);

        // Then in its transcript, which says when it resets.
        d.failure_known(a, raw.clone(), TurnFailure::Limit(fable_stop(Some(resets))));
        let (holds, _) = d.pool_models(work);
        assert_eq!(holds.len(), 1);
        assert_eq!(
            (holds[0].model.as_str(), holds[0].until, holds[0].said),
            ("fable", resets, true)
        );

        // Its transcript says it was no limit after all: the hold goes.
        d.failure_known(a, raw.clone(), TurnFailure::Failed("rate_limit".into()));
        assert!(d.pool_models(work).0.is_empty());

        // A hold from before is as it was once a wrong one is taken back.
        assert!(d.hub_model_held(work, held_for_fable()));
        let kept = d.pool_models(work).0;
        let credits = LimitHit {
            model: Some(ModelNotice::Credits("opus")),
            ..LimitHit::in_words("")
        };
        stops(TurnFailure::Limit(credits.clone()));
        Desk::mark_session_hit(&mut d.0.state.lock(), a, &raw, Some(&credits));
        assert_eq!(d.pool_models(work).0.len(), 2);
        d.failure_known(a, raw, TurnFailure::Failed("rate_limit".into()));
        assert_eq!(d.pool_models(work).0, kept);
    })
    .await;
}

#[tokio::test]
async fn only_an_engine_whose_accounts_sign_in_by_token_is_signed_in_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, account_options(dir.path(), keys.clone())).await;
        let work = paste(&d, "Work", GOOD, true).await;
        // An account of an engine Desk can't sign accounts in for (none
        // can be added, but one may be in the list from elsewhere).
        let other = Uuid::new_v4();
        {
            let mut st = d.0.state.lock();
            let mut a = st.accounts.iter().find(|a| a.id == work).unwrap().clone();
            a.id = other;
            a.engine = Engine::Codex;
            st.accounts.push(a);
        }
        let refused = d
            .sign_in_again(
                other,
                SignInAgain {
                    token: Some(OTHER.into()),
                    remote: false,
                },
            )
            .await;
        assert!(
            matches!(&refused, Err(DeskError::Invalid(m)) if m.contains("can't sign")),
            "{refused:?}"
        );
        assert!(keys.get(other).unwrap().is_none(), "nothing kept for it");
    })
    .await;
}

/// Keys whose writing of a token is when the account is removed: what
/// Desk sees of a removal that lands while a sign-in again keeps its token.
struct RemovedWhileKept {
    keys: Arc<MemoryKeys>,
    desk: parking_lot::Mutex<Option<Desk>>,
}

impl crate::engine_accounts::Keys for RemovedWhileKept {
    fn get(&self, account: Uuid) -> eyre::Result<Option<crate::engine_accounts::AccountToken>> {
        self.keys.get(account)
    }
    fn set(&self, account: Uuid, token: &crate::engine_accounts::AccountToken) -> eyre::Result<()> {
        self.keys.set(account, token)?;
        if let Some(d) = self.desk.lock().take() {
            d.0.state.lock().accounts.retain(|a| a.id != account);
        }
        Ok(())
    }
    fn delete(&self, account: Uuid) -> eyre::Result<()> {
        self.keys.delete(account)
    }
    fn name(&self) -> &'static str {
        "the test store"
    }
}

#[tokio::test]
async fn an_account_removed_while_it_signs_in_again_leaves_no_sign_in_behind() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, account_options(dir.path(), keys.clone())).await;
        let work = paste(&d, "Work", GOOD, true).await;
        keys.delete(work).unwrap();
        let token = crate::engine_accounts::AccountToken::new(OTHER).unwrap();
        // Its removal takes it out of the list (as it does before it
        // deletes its sign-in) just as its sign-in again keeps the token.
        let racing = Arc::new(RemovedWhileKept {
            keys: keys.clone(),
            desk: parking_lot::Mutex::new(Some(d.clone())),
        });
        let renewed = d.renew_account(racing, work, &token).await;
        assert!(
            matches!(&renewed, Err(DeskError::Invalid(m)) if m.contains("removed")),
            "it isn't signed in again: it's gone ({renewed:?})"
        );
        assert!(
            keys.get(work).unwrap().is_none(),
            "the token it kept went with it"
        );
        assert!(d.accounts().is_empty(), "nor is it back in the list");
    })
    .await;
}

/// 14:12 on 11/15: a call of the hub's own found Work turned away by its
/// organisation. The Floor says so once, naming who it is and what Desk
/// uses meanwhile; an hourly re-check refused again says nothing new, and a
/// call that serves on it again clears it.
#[tokio::test]
async fn an_account_the_provider_turned_away_is_told_once_by_name() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let (work, personal, _, _) = two_on_work(&d, dir.path()).await;
        let reason = "its organisation has turned off Claude Code access";
        let recheck = chrono::Utc::now() + chrono::Duration::hours(1);
        d.hub_refused(work, reason, recheck, true);
        let refused = |d: &Desk| {
            d.account_needs()
                .into_iter()
                .filter(|n| matches!(n, AccountNeed::Refused { .. }))
                .collect::<Vec<_>>()
        };
        let needs = refused(&d);
        assert!(
            matches!(
                &needs[..],
                [AccountNeed::Refused { account, reason: r, using: Some(using), .. }]
                    if account.id == Some(work) && r == reason && using.id == Some(personal)
            ),
            "{needs:?}"
        );
        let first = needs[0].id().to_string();
        let view = d.accounts();
        let shown = view.iter().find(|a| a.id == work).unwrap();
        assert_eq!(
            shown.refused.as_ref().map(|r| r.reason.as_str()),
            Some(reason)
        );
        // The hourly re-check refused again: the same need, never a new one.
        d.hub_refused(work, reason, recheck + chrono::Duration::hours(1), false);
        assert_eq!(refused(&d)[0].id(), first);
        // It serves again: nothing is said of it any more.
        d.hub_served(work, chrono::Utc::now());
        assert!(refused(&d).is_empty());
        assert!(d.accounts().iter().all(|a| a.refused.is_none()));
    })
    .await;
}

/// The hub restarts and its first call finds Work still turned away: news
/// to the hub, which forgot, but the refusal the person was already told
/// of, so its need stays the one they saw (and put off). Another reason,
/// or one after it served, is news.
#[tokio::test]
async fn a_refusal_told_before_a_restart_is_not_told_again() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let o = || key_options(dir.path(), Arc::new(MemoryKeys::default()));
        let d = desk(pool.clone(), o()).await;
        let (work, _, _, _) = two_on_work(&d, dir.path()).await;
        let reason = "its organisation has turned off Claude Code access";
        let recheck = chrono::Utc::now() + chrono::Duration::hours(1);
        d.hub_refused(work, reason, recheck, true);
        let refused = |d: &Desk| {
            d.account_needs()
                .into_iter()
                .filter(|n| matches!(n, AccountNeed::Refused { .. }))
                .map(|n| n.id().to_string())
                .collect::<Vec<_>>()
        };
        let first = refused(&d);
        assert_eq!(first.len(), 1);
        let mut kept = false;
        for _ in 0..200 {
            let e =
                d.0.store
                    .state(super::accounts::REFUSED_TOLD)
                    .await
                    .unwrap();
            if e.is_some_and(|e| e.value[work.to_string()]["reason"] == reason) {
                kept = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(kept, "the refusal the person was told of is kept");
        drop(d);

        let d = desk(pool.clone(), o()).await;
        d.hub_refused(work, reason, recheck + chrono::Duration::hours(1), true);
        assert_eq!(refused(&d), first, "the same need, not news again");
        // Another reason is news. (A need's id names its second.)
        tokio::time::sleep(Duration::from_millis(1100)).await;
        d.hub_refused(work, "its bill is unpaid", recheck, true);
        let other = refused(&d);
        assert_eq!(other.len(), 1);
        assert_ne!(other, first);
        // Served since: the next refusal is news too.
        d.hub_served(work, chrono::Utc::now());
        tokio::time::sleep(Duration::from_millis(1100)).await;
        d.hub_refused(work, reason, recheck, true);
        let again = refused(&d);
        assert_eq!(again.len(), 1);
        assert_ne!(again, first);
    })
    .await;
}

/// 19 Nov, 18:32: an account reached its limit and Desk moved its
/// sessions, restarting seven within twenty seconds, each recorded as the
/// person's, which stopped their CI watchers and sub-agents; they then sat
/// idle, still said to wait on them. A move waits for work still running;
/// it is said to be by whoever asked; and a session restarted over work it
/// had running is told what stopped, first, and never counts it again.
#[tokio::test]
async fn a_move_waits_for_running_work_and_a_restart_tells_what_it_stopped() {
    use crate::background::{Background, Reported, TaskKind};
    use crate::crew::{By, Kind, PartyKind};
    use crate::model::DeskEvent;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let d = desk(pool, account_options(dir.path(), keys)).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let personal = paste(&d, "Personal", OTHER, false).await;
        let mut events = d.0.events.subscribe();
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        let agent = |id: &str, label: &str| Reported {
            id: id.into(),
            kind: TaskKind::Agent,
            label: Some(label.into()),
        };
        // Interrupted, two sub-agents it started still run.
        let (a1, a2) = (
            agent("a1", "Watch CI on #450"),
            agent("a2", "Review the diff"),
        );
        d.change(s.id, |r, l| {
            r.state = SessionState::Interrupted;
            let l = l.expect("it runs");
            l.background = Background::default().reported(Some(vec![a1, a2]), chrono::Utc::now());
        });
        assert_eq!(d.view(s.id).unwrap().background.map(|b| b.count), Some(2));

        // Desk moves it off a full account: not while that runs.
        let moved = By::desk("Work reached its plan's limit");
        let v = d
            .switch_account(s.id, Some(personal), Some(moved))
            .await
            .unwrap();
        assert!(v.live, "not restarted over its work");
        assert_eq!(v.account.as_ref().map(|a| a.id), Some(work));
        assert_eq!(v.switching_to.as_ref().map(|a| a.id), Some(personal));
        // Its work ends: it moves now, as Desk's doing.
        d.change(s.id, |_, l| {
            let l = l.expect("it runs");
            let now = chrono::Utc::now();
            l.background = std::mem::take(&mut l.background)
                .ended("a1", now)
                .ended("a2", now);
        });
        let (env, args) = started(dir.path(), s.id, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(
            !args.contains("was restarted"),
            "nothing ran to be stopped: {args}"
        );

        // The person restarts it over a sub-agent still running: it is told
        // first, by name, and counts nothing it ran before.
        for _ in 0..200 {
            if d.view(s.id).unwrap().live {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let a3 = agent("a3", "Watch CI on #451");
        d.change(s.id, |r, l| {
            r.state = SessionState::Done;
            let l = l.expect("it runs");
            l.background = Background::default().reported(Some(vec![a3]), chrono::Utc::now());
        });
        d.restart(s.id, None, By::you()).await.unwrap();
        let (_, args) = started(dir.path(), s.id, 2).await;
        assert!(args.contains("This session was restarted at"), "{args}");
        assert!(args.contains("the subagent “Watch CI on #451”"), "{args}");
        let v = d.view(s.id).unwrap();
        assert_eq!(v.background, None, "nothing it ran before");
        assert_eq!(v.restarted.map(|r| r.stopped), Some(1));
        // The note is not what it was last asked.
        let last = d.record(s.id).unwrap().last_prompt;
        d.prompted(
            s.id,
            "This session was restarted at 18:32. Background tasks and subagents started before \
             then were stopped. Check what each was doing, and restart any you still need."
                .into(),
            false,
        );
        assert_eq!(d.record(s.id).unwrap().last_prompt, last);
        // The resumed CLI still reports it at its turn's end, which a new
        // sub-agent of its own keeps open: what was stopped is not counted,
        // what runs now is, and the turn that looked at it is over.
        d.change(s.id, |_, l| {
            let l = l.expect("it runs");
            l.background = std::mem::take(&mut l.background).started(
                "a4",
                TaskKind::Agent,
                chrono::Utc::now(),
            );
        });
        d.turn_ended(
            s.id,
            None,
            Some("Restarted the CI watch.".into()),
            Some(vec![
                agent("a3", "Watch CI on #451"),
                agent("a4", "Watch CI again"),
            ]),
            None,
        )
        .await;
        let v = d.view(s.id).unwrap();
        assert_eq!((v.waiting_on(), v.restarted), (1, None));

        // Who did each: Desk's move, the person's restart, never the other.
        let mut restarts = Vec::new();
        while let Ok(e) = events.try_recv() {
            if let DeskEvent::Activity { event } = e {
                if event.kind == Kind::Restarted {
                    restarts.push(event);
                }
            }
        }
        let by: Vec<PartyKind> = restarts.iter().map(|e| e.actor.kind).collect();
        assert_eq!(by, vec![PartyKind::Desk, PartyKind::You], "{restarts:?}");
        assert!(
            restarts[1].text.contains("stopped 1 background task"),
            "{}",
            restarts[1].text
        );
        assert_eq!(
            restarts[1].detail.as_ref().and_then(|d| d.get("stopped")),
            Some(&serde_json::json!(1))
        );
    })
    .await;
}

/// Whether a restarted session's prompt is Desk's note of its own move:
/// why it moved, then carry on.
fn told_desk_moved_it(args: &str) -> bool {
    args.contains("-- Desk moved this session from ")
        && args.trim_end().to_lowercase().ends_with("carry on.")
}

/// The `LoginMoved` and `LoginsFull` events Desk said so far, from `rx`.
fn login_events(
    rx: &mut tokio::sync::broadcast::Receiver<crate::model::DeskEvent>,
    seen: &mut Vec<crate::crew::Event>,
) {
    while let Ok(e) = rx.try_recv() {
        if let crate::model::DeskEvent::Activity { event } = e {
            if matches!(
                event.kind,
                crate::crew::Kind::LoginMoved | crate::crew::Kind::LoginsFull
            ) {
                seen.push(*event);
            }
        }
    }
}

/// Claude Code's `StopFailure` for a turn its provider turned away: the
/// login's organisation turned Claude Code off.
fn turned_away(transcript: &Path) -> crate::claude::Hook {
    crate::claude::parse_hook(
        serde_json::json!({
            "session_id": "s1",
            "transcript_path": transcript,
            "cwd": "/w",
            "hook_event_name": "StopFailure",
            "error": "unknown",
            "last_assistant_message": "Your organization has disabled Claude subscription access for Claude Code · Use an Anthropic API key instead, or ask your admin to enable access",
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap()
}

#[tokio::test]
async fn a_login_is_named_by_its_id_or_its_name_case_aside_and_never_guessed_between_two() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let apple = paste(&d, "Alex Apple", GOOD, true).await;
        let gmail = paste(&d, "Alex Gmail", OTHER, false).await;
        let work = paste(&d, "Gmail Work", REFUSED, false).await;
        assert_eq!(d.login_named(None, "alex gmail").unwrap(), gmail);
        assert_eq!(d.login_named(None, "  Alex Apple ").unwrap(), apple);
        assert_eq!(d.login_named(None, &work.to_string()).unwrap(), work);
        // Part of a name: offered, never taken, and two are both said.
        let DeskError::Invalid(why) = d.login_named(Some(Engine::Claude), "apple").unwrap_err()
        else {
            panic!("a part of a name was taken");
        };
        assert!(why.contains("did you mean Alex Apple"), "{why}");
        let DeskError::Invalid(why) = d.login_named(None, "gmail").unwrap_err() else {
            panic!("guessed between two");
        };
        assert!(
            why.contains("Alex Gmail") && why.contains("Gmail Work"),
            "{why}"
        );
        // None of them: the ones there are, said.
        let DeskError::Invalid(why) = d.login_named(None, "Personal").unwrap_err() else {
            panic!("not refused");
        };
        assert!(why.contains("there is no login called Personal"), "{why}");
        assert!(why.contains("Alex Apple"), "{why}");
        assert!(d.login_named(None, &Uuid::new_v4().to_string()).is_err());
        assert!(d.login_named(Some(Engine::Codex), "Alex Gmail").is_err());
    })
    .await;
}

#[tokio::test]
async fn switching_a_session_to_another_login_resumes_its_own_conversation_there() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        paste(&d, "Alex Apple", GOOD, true).await;
        let gmail = paste(&d, "Alex Gmail", OTHER, false).await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        let cli = d
            .record(s.id)
            .unwrap()
            .cli_session_id
            .expect("its conversation");
        d.change(s.id, |r, _| r.state = SessionState::Idle);
        let by = crate::crew::By::desk("the boss moved it");
        d.switch_account(s.id, Some(gmail), Some(by)).await.unwrap();
        let (env, args) = started(dir.path(), s.id, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER, "on the other login");
        assert!(
            args.starts_with(&format!("--resume {cli}")),
            "the same conversation: {args}"
        );
        assert_eq!(d.record(s.id).unwrap().cli_session_id, Some(cli));
        assert_eq!(
            d.view(s.id).unwrap().account.map(|a| a.name),
            Some("Alex Gmail".into())
        );
        // It was probed before anything stopped.
        let probes = std::fs::read_to_string(dir.path().join("probes")).unwrap_or_default();
        assert!(probes.lines().any(|t| t == OTHER), "{probes}");
    })
    .await;
}

#[tokio::test]
async fn a_switch_never_goes_to_a_login_the_provider_turns_away() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let apple = paste(&d, "Alex Apple", GOOD, true).await;
        let spare = paste(&d, "Alex Spare", REFUSED, false).await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| r.state = SessionState::Idle);
        let DeskError::Conflict(why) = d.switch_account(s.id, Some(spare), None).await.unwrap_err()
        else {
            panic!("moved onto a login that refuses");
        };
        assert!(why.contains("turned away"), "{why}");
        assert_eq!(d.view(s.id).unwrap().account.map(|a| a.id), Some(apple));
        assert!(
            d.0.state.lock().refused.contains_key(&spare),
            "marked turned away"
        );
    })
    .await;
}

#[tokio::test]
async fn a_login_at_its_limit_fails_over_past_one_turned_away_and_the_person_is_told_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        assert!(d.auto_switch(), "on unless the person turns it off");
        let apple = paste(&d, "Alex Apple", GOOD, true).await;
        let spare = paste(&d, "Alex Spare", REFUSED, false).await;
        let gmail = paste(&d, "Alex Gmail", OTHER, false).await;
        let (_, mut rx) = d.subscribe();
        let a = d.create(session(dir.path(), None), None).await.unwrap().id;
        let b = d.create(session(dir.path(), None), None).await.unwrap().id;
        started(dir.path(), a, 0).await;
        started(dir.path(), b, 0).await;
        d.change(b, |r, _| r.state = SessionState::Idle);
        // Apple's plan stops a's turn: Spare comes next, but a probe
        // finds it turned away, so both move to Gmail.
        stops_on_its_limit(&d, a).await;
        let (env, args) = started(dir.path(), a, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        assert!(
            args.contains("Desk moved this session from Alex Apple to Alex Gmail"),
            "{args}"
        );
        assert!(
            args.contains("background"),
            "told its background work stopped: {args}"
        );
        let (env, _) = started(dir.path(), b, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER);
        for s in [a, b] {
            assert_eq!(d.view(s).unwrap().account.map(|x| x.id), Some(gmail));
        }
        assert!(d.0.state.lock().refused.contains_key(&spare));
        // Desk's move, said once, naming both logins and the sessions.
        let mut said = Vec::new();
        until(|| {
            login_events(&mut rx, &mut said);
            (!said.is_empty()).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        login_events(&mut rx, &mut said);
        let [moved] = &said[..] else {
            panic!("{said:?}")
        };
        assert_eq!(moved.kind, crate::crew::Kind::LoginMoved);
        assert!(
            moved.text.starts_with("Alex Apple hit its "),
            "{}",
            moved.text
        );
        assert!(
            moved.text.ends_with(&format!(
                "I moved auth-fix [{}] and auth-fix [{}] to Alex Gmail.",
                &a.to_string()[..8],
                &b.to_string()[..8]
            )) || moved.text.ends_with(&format!(
                "I moved auth-fix [{}] and auth-fix [{}] to Alex Gmail.",
                &b.to_string()[..8],
                &a.to_string()[..8]
            )),
            "{}",
            moved.text
        );
        assert_eq!(moved.actor.kind, crate::crew::PartyKind::Desk);
        // Activity says the restart was Desk's, never the person's.
        let restarted = d
            .store()
            .events_since(
                chrono::Utc::now() - chrono::Duration::hours(1),
                &[a.to_string()],
                50,
                None,
            )
            .await
            .unwrap();
        let r = restarted
            .iter()
            .find(|e| e.kind == crate::crew::Kind::Restarted)
            .expect("restarted");
        assert_ne!(r.actor.kind, crate::crew::PartyKind::You, "{r:?}");
        let _ = apple;

        // Gmail turns a away too: with Apple full and Spare turned
        // away, nothing has room, and that is said once.
        let transcript = dir.path().join("a.jsonl");
        std::fs::write(&transcript, "").unwrap();
        d.apply_hook(a, crate::claude::Hook::Prompt("go on".into()), None)
            .await;
        d.apply_hook(a, turned_away(&transcript), None).await;
        until(|| d.0.state.lock().refused.contains_key(&gmail).then_some(())).await;
        let mut said = Vec::new();
        until(|| {
            login_events(&mut rx, &mut said);
            (!said.is_empty()).then_some(())
        })
        .await;
        d.accounts_moved().await;
        d.accounts_moved().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        login_events(&mut rx, &mut said);
        let [full] = &said[..] else {
            panic!("{said:?}")
        };
        assert_eq!(full.kind, crate::crew::Kind::LoginsFull);
        assert!(full.text.contains("Alex Apple"), "{}", full.text);
        assert!(
            full.text.contains("Alex Gmail is turned away"),
            "{}",
            full.text
        );
        // And a is where it was: never onto a login that can't serve.
        assert_eq!(d.view(a).unwrap().account.map(|x| x.id), Some(gmail));
        // The turn's stop is said against the login it happened on.
        let failed = d
            .store()
            .events_since(
                chrono::Utc::now() - chrono::Duration::hours(1),
                &[a.to_string()],
                50,
                None,
            )
            .await
            .unwrap();
        assert!(
            failed.iter().any(|e| e.kind == crate::crew::Kind::Failed
                && e.text.starts_with("was turned away on Alex Gmail")),
            "{failed:?}"
        );
        assert!(
            failed
                .iter()
                .any(|e| e.kind == crate::crew::Kind::Limit
                    && e.text.starts_with("hit Alex Apple's")),
            "{failed:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn with_moves_turned_off_a_login_at_its_limit_moves_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let (apple, _, a, _) = two_on_work(&d, dir.path()).await;
        stops_on_its_limit(&d, a).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(d.view(a).unwrap().account.map(|x| x.id), Some(apple));
    })
    .await;
}

/// Sessions whose link to the holder ended before their processes did, deaf
/// to a hang-up: some wait at their login's limit (one's record already
/// names the login it is moved to), others were cut off mid-turn. Moved,
/// each process is ended and the same conversation goes on on that login,
/// told to carry on only when its login stopped it.
#[tokio::test]
async fn a_switch_ends_the_process_the_holder_kept_and_goes_on_there() {
    with_test_pool(build_pool, |pool| async move {
        let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
        let dir = tempfile::tempdir().unwrap();
        let mut o = account_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.holder = Some(super::HolderOptions {
            socket,
            token: crate::holder::tests::TOKEN.into(),
        });
        o.env.insert("IGNORE_HUP".into(), "1".into());
        let d = desk(pool, o).await;
        paste(&d, "Alex Gmail", GOOD, true).await;
        let spare = paste(&d, "Alex Spare", OTHER, false).await;
        let limit = "You’ve hit your weekly limit · resets 4pm (Europe/London)";
        // The last says whether Claude Code marked the reply as its error:
        // the same words as an answer stopped nothing.
        for (state, reply, named_there, marked) in [
            (SessionState::Stopped, Some(limit), false, true),
            (SessionState::Stopped, Some(limit), true, true),
            (SessionState::Stopped, Some(limit), false, false),
            (SessionState::Interrupted, None, false, false),
            (SessionState::Working, None, false, false),
        ] {
            let s = d.create(session(dir.path(), None), None).await.unwrap();
            started(dir.path(), s.id, 0).await;
            let pid = d.attach(s.id).unwrap().pid().unwrap();
            let cli = d
                .record(s.id)
                .unwrap()
                .cli_session_id
                .expect("its conversation");
            let transcript = dir.path().join(format!("{}.jsonl", s.id));
            let line = match marked {
                true => error_line(true),
                false => answer_line(reply.unwrap_or("On it.")),
            };
            std::fs::write(&transcript, line).unwrap();
            d.change(s.id, |r, _| {
                r.state = state;
                r.last_reply = reply.map(Into::into);
                r.transcript = Some(transcript.display().to_string());
                if named_there {
                    r.account = Some(spare);
                }
            });
            drop(d.0.state.lock().live.remove(&s.id));
            assert!(d.held_untaken(s.id).await);

            d.switch_account(
                s.id,
                Some(spare),
                Some(crate::crew::By::desk("the boss moved it")),
            )
            .await
            .unwrap();
            let (env, args) = started(dir.path(), s.id, 1).await;
            assert_eq!(env["TOKEN_ON_FD"], OTHER, "on the other login");
            assert!(args.starts_with(&format!("--resume {cli}")), "{args}");
            assert_eq!(
                d.record(s.id).unwrap().last_prompt.as_deref()
                    == Some(crate::engine_accounts::CONTINUE),
                marked,
                "{state:?}"
            );
            // SAFETY: kill with no signal only asks.
            assert_ne!(
                unsafe { libc::kill(pid as i32, 0) },
                0,
                "the kept process ended"
            );
            assert!(!d.held_untaken(s.id).await);
            let v = d.view(s.id).unwrap();
            assert_eq!((v.account.map(|a| a.id), v.live), (Some(spare), true));
        }
        holder_cancel.cancel();
    })
    .await;
}

/// A switch whose restart fails leaves the session on the login its
/// process ran on, never named for the one it was moving to.
#[tokio::test]
async fn a_switch_that_cant_start_it_again_keeps_it_on_its_own_login() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let gmail = paste(&d, "Alex Gmail", GOOD, true).await;
        let spare = paste(&d, "Alex Spare", OTHER, false).await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| {
            r.state = SessionState::Idle;
            r.cli_session_id = None;
        });
        assert!(d.switch_account(s.id, Some(spare), None).await.is_err());
        let v = d.view(s.id).unwrap();
        assert_eq!(
            (v.account.map(|a| a.id), v.switching_to),
            (Some(gmail), None)
        );
    })
    .await;
}

/// Keeps every reading the desk passes on, its windows read as the hub
/// reads them.
#[derive(Default)]
struct Readings(parking_lot::Mutex<Vec<(crate::usage::LocalPlan, serde_json::Value)>>);

impl crate::usage::PlanSink for Readings {
    fn local(
        &self,
        plan: crate::usage::LocalPlan,
        payload: serde_json::Value,
        _: crate::usage::LocalAccount,
    ) {
        self.0.lock().push((plan, payload));
    }

    fn windows(
        &self,
        _: crate::usage::LocalPlan,
        payload: &serde_json::Value,
    ) -> Vec<crate::usage::LimitWindow> {
        workforce_common::usage::claude_mod_usage(payload)
            .into_iter()
            .map(|w| crate::usage::LimitWindow {
                used_percent: w.used_percent,
                resets_at: w.resets_at,
                minutes: w.minutes,
            })
            .collect()
    }
}

/// A Desk keeping accounts, whose readings go to the sink it returns.
async fn reading_desk(pool: workforce_postgres::PostgresPool, o: Options) -> (Desk, Arc<Readings>) {
    DeskStore::migrate(&pool).await.unwrap();
    let readings = Arc::new(Readings::default());
    let asked = std::time::Instant::now();
    let d = Desk::start(
        DeskStore::from_pool(pool),
        o,
        super::Floor {
            plans: Some(readings.clone()),
            ..Default::default()
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    // Its first read of the sign-in is over: until then a hold on any login
    // counts on this computer's own.
    d.read_engine_since(Engine::Claude, asked, super::Since::Ended)
        .await;
    (d, readings)
}

/// What a check found of the login called `name`.
fn checked<'a>(checks: &'a [crate::usage::UsageCheck], name: &str) -> &'a crate::usage::UsageCheck {
    checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("{name} wasn't checked: {checks:?}"))
}

/// How many calls were made on `token` to read or check its login.
fn probes_on(dir: &Path, token: &str) -> usize {
    std::fs::read_to_string(dir.join("probes"))
        .unwrap_or_default()
        .lines()
        .filter(|t| *t == token)
        .count()
}

/// A session's turn on `account` is served, and reports `five` and `week`
/// percent used of its windows.
fn reports(d: &Desk, account: Uuid, five: f64, week: f64) {
    let raw = super::identities::Raw::Account(account);
    let at = chrono::Utc::now();
    let window = |kind: &str, used: f64, hours: i64| {
        serde_json::json!({
            "kind": kind,
            "percentUsed": used,
            "resetsAt": (at + chrono::Duration::hours(hours)).to_rfc3339(),
        })
    };
    let limits = serde_json::json!([window("five_hour", five, 2), window("seven_day", week, 72)]);
    let ids = Desk::plan_ids(&d.0.state.lock(), &raw);
    let plans = d.0.plans.as_ref().expect("a Desk that keeps readings");
    d.ok_seen(&raw, at);
    d.report_usage_on(
        plans,
        &raw,
        ids,
        limits,
        at,
        super::identities::Writer::Pool,
    );
}

#[tokio::test]
async fn a_login_at_its_limit_is_never_called_and_check_now_says_it_wasnt_checked() {
    use super::usage_reads::ReadOf;
    use crate::usage::CheckState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        // Extra usage on, its call served; whether it is on unknown, its
        // session served.
        let extra = paste(&d, "Extra", EXTRA, true).await;
        let work = paste(&d, "Work", USAGE, false).await;
        reports(&d, extra, 100.0, 50.0);
        reports(&d, work, 100.0, 50.0);
        // Read a while ago: Check now would read them again.
        let read = chrono::Utc::now() - chrono::Duration::minutes(20);
        for id in [extra, work] {
            let mut st = d.0.state.lock();
            st.standing.get_mut(&Some(id)).unwrap().read_at = Some(read);
        }
        let checks = d.check_usage(None).await;
        for name in ["Extra", "Work"] {
            let c = checked(&checks, name);
            assert_eq!(c.state, CheckState::Full, "{checks:?}");
            assert!(c.until.is_some(), "{c:?}");
            assert!(
                c.said
                    .starts_with(&format!("{name} is at its 5-hour limit until "))
                    && c.said.contains("Desk didn't check it now")
                    && c.said.contains("Its plan was last read "),
                "{}",
                c.said
            );
        }
        assert_eq!(probes_on(dir.path(), EXTRA), 0);
        assert_eq!(probes_on(dir.path(), USAGE), 0);
        {
            let st = d.0.state.lock();
            assert!(!st.usage_tries.contains_key(&ReadOf::Claude(Some(work))));
            assert_eq!(
                st.standing[&Some(work)].read_at,
                Some(read),
                "its figures stay as old as they are"
            );
        }
        // Its window reset: read again.
        for w in &mut d
            .0
            .state
            .lock()
            .standing
            .get_mut(&Some(work))
            .unwrap()
            .windows
        {
            if w.minutes == 300 {
                w.resets_at = Some(chrono::Utc::now() - chrono::Duration::minutes(2));
            }
        }
        let checks = d.check_usage(None).await;
        assert_eq!(
            checked(&checks, "Work").said,
            "Work has room: 5-hour 12%, weekly 40%"
        );
        assert_eq!(probes_on(dir.path(), USAGE), 1);
        assert_eq!(probes_on(dir.path(), EXTRA), 0);
    })
    .await;
}

#[tokio::test]
async fn a_read_served_on_extra_usage_is_the_last_until_the_reset() {
    use crate::usage::CheckState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        // Never read, so nothing says it is at its limit until it is.
        let extra = paste(&d, "Extra", EXTRA, true).await;
        let checks = d.check_usage(None).await;
        assert_eq!(checked(&checks, "Extra").state, CheckState::Full);
        assert_eq!(probes_on(dir.path(), EXTRA), 1);
        {
            let mut st = d.0.state.lock();
            st.usage_tries.clear();
            let s = st.standing.get_mut(&Some(extra)).unwrap();
            s.read_at = Some(chrono::Utc::now() - chrono::Duration::minutes(20));
        }
        let checks = d.check_usage(None).await;
        assert_eq!(checked(&checks, "Extra").state, CheckState::Full);
        assert_eq!(probes_on(dir.path(), EXTRA), 1, "never read again");
    })
    .await;
}

#[tokio::test]
async fn a_switch_never_calls_a_login_at_its_limit_to_check_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        reports(&d, extra, 100.0, 50.0);
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| r.state = SessionState::Idle);
        let DeskError::AtLimit(why) = d.switch_account(s.id, Some(extra), None).await.unwrap_err()
        else {
            panic!("moved onto a login at its limit");
        };
        assert!(
            why.starts_with("Extra is at its 5-hour limit until ")
                && why.contains("may use extra usage, which is charged"),
            "{why}"
        );
        assert_eq!(probes_on(dir.path(), EXTRA), 0);
        assert_eq!(d.view(s.id).unwrap().account.map(|a| a.id), Some(work));
        assert!(
            why.contains("Its plan was last read at "),
            "when it was heard of: {why}"
        );
        assert!(
            !Desk::unchecked_now(&d.0.state.lock(), Some(extra)),
            "it was never asked, so nobody says it didn't answer"
        );
    })
    .await;
}

/// `account` stopped on a limit six hours ago, neither its window nor its
/// reset said.
fn stopped_with_no_reset_said(d: &Desk, account: Uuid) {
    let mut st = d.0.state.lock();
    let s = st.standing.entry(Some(account)).or_default();
    *s = crate::engine_accounts::Standing {
        hit_at: Some(chrono::Utc::now() - chrono::Duration::hours(6)),
        ..Default::default()
    };
}

#[tokio::test]
async fn the_person_warned_moves_a_session_to_a_login_at_its_limit_and_it_stays_there() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        assert!(d.auto_switch());
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        reports(&d, extra, 100.0, 50.0);
        // Known as full, so Desk would move what runs on it.
        d.0.state
            .lock()
            .standing
            .get_mut(&Some(extra))
            .unwrap()
            .ok_at = None;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| r.state = SessionState::Idle);
        // The app moves sessions with the hub's own token, and says the
        // person's yes as the Desk paired with them.
        let app = crate::api::sessions_router(d.clone(), crate::testing::hub_token_alone());
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let other = crate::api::sessions_router(d.clone(), crate::testing::not_holder());
        let uri = format!("/api/desk/sessions/{}/account", s.id);
        let asked = serde_json::json!({ "account": extra, "warnsOfCost": true });
        let agreed = serde_json::json!({ "account": extra, "mayCost": true, "warnsOfCost": true });

        // Warned first: nothing moves until they say yes.
        let (code, said) = api(&app, "POST", &uri, Some(asked)).await;
        assert_eq!((code, &said["code"]), (409, &"at_limit".into()), "{said}");
        assert!(
            said["error"]
                .as_str()
                .is_some_and(|w| w.contains("may use extra usage, which is charged")),
            "{said}"
        );
        // Nobody else's yes counts, the hub's own token included.
        let all = serde_json::json!({ "from": work, "to": extra, "mayCost": true });
        let phone = crate::api::sessions_router(d.clone(), crate::testing::other_device());
        let check = serde_json::json!({ "account": extra, "mayCost": true });
        for (who, refused) in [(&other, 403), (&app, 401), (&phone, 403)] {
            let checks = "/api/desk/accounts/check";
            let (code, said) = api(who, "POST", checks, Some(check.clone())).await;
            assert_eq!(code, refused, "{said}");
            let why = said["error"].as_str().unwrap();
            assert!(why.contains("go ahead from Desk on your computer"), "{why}");
            let (code, said) = api(who, "POST", &uri, Some(agreed.clone())).await;
            assert_eq!(code, refused, "{said}");
            let switch_all = "/api/desk/accounts/switch-all";
            let (code, said) = api(who, "POST", switch_all, Some(all.clone())).await;
            assert_eq!(code, refused, "{said}");
        }
        assert_eq!(d.view(s.id).unwrap().account.map(|a| a.id), Some(work));

        let (code, said) = api(&person, "POST", &uri, Some(agreed)).await;
        assert_eq!(code, 200, "{said}");
        let (env, _) = started(dir.path(), s.id, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], EXTRA);
        assert_eq!(
            probes_on(dir.path(), EXTRA),
            0,
            "nothing called to check it"
        );
        until(|| d.view(s.id).ok().filter(|v| v.live).map(drop)).await;
        d.change(s.id, |r, _| r.state = SessionState::Idle);

        // Work has room, but Desk leaves it where the person put it, until
        // the limit they knew of has reset.
        {
            let mut st = d.0.state.lock();
            st.unchecked.clear();
            let s = st.standing.get_mut(&Some(extra)).unwrap();
            (s.ok_at, s.started_at) = (None, None);
            assert!(s.full(chrono::Utc::now()).is_some());
        }
        d.fail_over().await;
        assert_eq!(d.view(s.id).unwrap().account.map(|a| a.id), Some(extra));
        {
            let st = d.0.state.lock();
            let now = chrono::Utc::now();
            assert!(Desk::kept_at_limit(&st, s.id, now));
            assert!(!Desk::kept_at_limit(
                &st,
                s.id,
                now + chrono::Duration::hours(3)
            ));
        }
    })
    .await;
}

#[tokio::test]
async fn nothing_but_the_persons_yes_moves_or_reads_a_login_at_its_limit() {
    use crate::crew::By;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.read_usage_every = Some(Duration::from_millis(50));
        let (d, _) = reading_desk(pool, o).await;
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        // Its first read is served at its limit.
        until(|| {
            let st = d.0.state.lock();
            st.standing.get(&Some(extra)).and_then(|s| s.read_at)
        })
        .await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| r.state = SessionState::Idle);
        // A limit whose reset is known, then one with none said: the ways
        // the person has past each are nobody else's.
        for reset_said in [true, false] {
            if !reset_said {
                stopped_with_no_reset_said(&d, extra);
            }
            {
                let mut st = d.0.state.lock();
                st.usage_tries.clear();
                st.unchecked.clear();
                st.verified.clear();
                let s = st.standing.get_mut(&Some(extra)).unwrap();
                s.read_at = Some(chrono::Utc::now() - chrono::Duration::hours(1));
            }
            // The timer, and Desk coming back in front of the person.
            d.attended(false);
            d.attended(true);
            tokio::time::sleep(Duration::from_millis(300)).await;
            // A boss's move, and Desk's own.
            for by in [
                By::manager("boss", "Boss", "it has room"),
                By::desk("a move"),
            ] {
                let one = d.switch_account(s.id, Some(extra), Some(by.clone())).await;
                assert!(matches!(one, Err(DeskError::AtLimit(_))), "{one:?}");
                let all = d
                    .switch_all(Engine::Claude, Some(work), Some(extra), by)
                    .await;
                assert!(matches!(all, Err(DeskError::AtLimit(_))), "{all:?}");
            }
            // Desk's own way off a full login.
            d.0.state.lock().unchecked.clear();
            stops_on_its_limit(&d, s.id).await;
            d.fail_over().await;
            assert_eq!(d.view(s.id).unwrap().account.map(|a| a.id), Some(work));
            d.change(s.id, |r, _| r.state = SessionState::Idle);
            // Check now, with no yes to a charge.
            d.check_usage(None).await;
            assert_eq!(probes_on(dir.path(), EXTRA), 1, "only its first read");
        }
    })
    .await;
}

#[tokio::test]
async fn a_move_whose_check_is_served_on_extra_usage_is_refused() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        let s = d.create(session(dir.path(), None), None).await.unwrap();
        started(dir.path(), s.id, 0).await;
        d.change(s.id, |r, _| r.state = SessionState::Idle);
        // Nothing known of it: checked once, never again.
        for _ in 0..2 {
            let moved = d.switch_account(s.id, Some(extra), None).await;
            assert!(matches!(moved, Err(DeskError::AtLimit(_))), "{moved:?}");
            assert_eq!(probes_on(dir.path(), EXTRA), 1);
        }
        assert_eq!(d.view(s.id).unwrap().account.map(|a| a.id), Some(work));
    })
    .await;
}

/// Two sessions, idle on the default login of `d`.
async fn two_idle(d: &Desk, dir: &Path) -> [Uuid; 2] {
    let mut ids = [Uuid::nil(); 2];
    for id in &mut ids {
        *id = d.create(session(dir, None), None).await.unwrap().id;
        started(dir, *id, 0).await;
        d.change(*id, |r, _| r.state = SessionState::Idle);
    }
    ids
}

/// The login session `id` is on.
fn login_of(d: &Desk, id: Uuid) -> Option<Uuid> {
    d.view(id).unwrap().account.map(|a| a.id)
}

#[tokio::test]
async fn desks_own_move_whose_check_is_served_on_extra_usage_goes_to_the_next_login() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        assert!(d.auto_switch());
        paste(&d, "Work", GOOD, true).await;
        // Never read, so it is the first tried.
        paste(&d, "Extra", EXTRA, false).await;
        let spare = paste(&d, "Spare", OTHER, false).await;
        let [a, b] = two_idle(&d, dir.path()).await;
        stops_on_its_limit(&d, a).await;
        for id in [a, b] {
            let (env, _) = started(dir.path(), id, 1).await;
            assert_eq!(env["TOKEN_ON_FD"], OTHER, "never on extra usage");
            assert_eq!(login_of(&d, id), Some(spare));
        }
        assert_eq!(probes_on(dir.path(), EXTRA), 1, "checked the once");
    })
    .await;
}

#[tokio::test]
async fn an_older_apps_move_by_hand_is_checked_once_and_desks_own_never_follow_it() {
    use crate::crew::By;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        let spare = paste(&d, "Spare", OTHER, false).await;
        reports(&d, extra, 100.0, 50.0);
        let moved = two_idle(&d, dir.path()).await;
        let app = crate::api::sessions_router(d.clone(), crate::testing::hub_token_alone());
        let other = crate::api::sessions_router(d.clone(), crate::testing::not_holder());
        let uri = "/api/desk/accounts/switch-all";
        let older = serde_json::json!({ "from": work, "to": extra });
        let warns = serde_json::json!({ "from": work, "to": extra, "warnsOfCost": true });
        // One that can show the warning has it to show, and nobody else gets
        // the older app's move by leaving that out.
        for (who, body) in [(&app, &warns), (&other, &older), (&other, &warns)] {
            let (code, said) = api(who, "POST", uri, Some(body.clone())).await;
            assert_eq!((code, &said["code"]), (409, &"at_limit".into()), "{said}");
        }
        assert_eq!(probes_on(dir.path(), EXTRA), 0);

        let mut events = d.events();
        let (code, said) = api(&app, "POST", uri, Some(older)).await;
        assert_eq!(code, 200, "{said}");
        // What it may cost, in Desk's own words: once for them all.
        let warned = warnings(&mut events);
        assert_eq!(warned.len(), 1, "{warned:?}");
        let words = &warned[0];
        assert!(words.contains(" to Extra, which is at its "), "{words}");
        assert!(words.ends_with("extra usage, which is charged."), "{words}");
        for id in moved {
            let (env, _) = started(dir.path(), id, 1).await;
            assert_eq!(env["TOKEN_ON_FD"], EXTRA);
        }
        assert_eq!(probes_on(dir.path(), EXTRA), 1, "one check for them all");

        // That check served moments ago, and still no move but the
        // person's goes there: not a boss's, nor Desk's own.
        let [a, b] = two_idle(&d, dir.path()).await;
        for by in [By::manager("boss", "Boss", "it serves"), By::desk("a move")] {
            let one = d.switch_account(a, Some(extra), Some(by)).await;
            assert!(matches!(one, Err(DeskError::AtLimit(_))), "{one:?}");
        }
        d.set_auto_switch(true).await.unwrap();
        stops_on_its_limit(&d, a).await;
        for id in [a, b] {
            let (env, _) = started(dir.path(), id, 1).await;
            assert_eq!(env["TOKEN_ON_FD"], OTHER);
            assert_eq!(login_of(&d, id), Some(spare));
        }
        assert_eq!(probes_on(dir.path(), EXTRA), 1);
    })
    .await;
}

#[tokio::test]
async fn an_older_app_moves_one_session_as_before_and_others_still_move_where_there_is_room() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", GOOD, true).await;
        let full = paste(&d, "Full", FULL_READ, false).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        let spare = paste(&d, "Spare", OTHER, false).await;
        reports(&d, full, 100.0, 50.0);
        reports(&d, extra, 100.0, 50.0);
        let [a, b] = two_idle(&d, dir.path()).await;
        let app = crate::api::sessions_router(d.clone(), crate::testing::hub_token_alone());
        let other = crate::api::sessions_router(d.clone(), crate::testing::not_holder());
        let uri = |id: Uuid| format!("/api/desk/sessions/{id}/account");
        // Refused by its provider, extra usage being off: in the words an
        // older app shows, with no code it doesn't know.
        let to = serde_json::json!({ "account": full });
        let (code, said) = api(&app, "POST", &uri(a), Some(to)).await;
        assert_eq!(
            (code, &said["error"]),
            (
                409,
                &"Full is at its plan's limit too: nothing was moved to it".into()
            )
        );
        assert!(said.get("code").is_none(), "{said}");
        let to = serde_json::json!({ "account": extra });
        let mut events = d.events();
        let (code, said) = api(&app, "POST", &uri(a), Some(to)).await;
        assert_eq!(code, 200, "{said}");
        assert_eq!(warnings(&mut events).len(), 1);
        assert_eq!(started(dir.path(), a, 1).await.0["TOKEN_ON_FD"], EXTRA);
        assert_eq!(probes_on(dir.path(), EXTRA), 1);
        // Who isn't the person moves to a login with room as ever.
        let to = serde_json::json!({ "account": spare });
        let (code, said) = api(&other, "POST", &uri(b), Some(to)).await;
        assert_eq!(code, 200, "{said}");
        assert_eq!(started(dir.path(), b, 1).await.0["TOKEN_ON_FD"], OTHER);
        assert!(warnings(&mut events).is_empty(), "it has room");
    })
    .await;
}

/// What Desk said of moves between logins since `events` was last read.
fn warnings(events: &mut tokio::sync::broadcast::Receiver<crate::model::DeskEvent>) -> Vec<String> {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut said = Vec::new();
    loop {
        match events.try_recv() {
            Ok(crate::model::DeskEvent::Activity { event })
                if event.kind == crate::crew::Kind::LoginMoved =>
            {
                said.push(event.text.clone())
            }
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(_) => return said,
        }
    }
}

#[tokio::test]
async fn the_persons_yes_moves_every_session_and_calls_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        // Between hour 5 and day 7 of a stop that said no reset.
        stopped_with_no_reset_said(&d, extra);
        let ids = two_idle(&d, dir.path()).await;
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let agreed = serde_json::json!({ "from": work, "to": extra, "mayCost": true });
        let uri = "/api/desk/accounts/switch-all";
        let (code, said) = api(&person, "POST", uri, Some(agreed)).await;
        assert_eq!(code, 200, "{said}");
        for id in ids {
            assert_eq!(started(dir.path(), id, 1).await.0["TOKEN_ON_FD"], EXTRA);
            let st = d.0.state.lock();
            assert!(Desk::kept_at_limit(&st, id, chrono::Utc::now()));
        }
        assert_eq!(probes_on(dir.path(), EXTRA), 0);
    })
    .await;
}

/// Login `account` is known as full now: what runs on it is moved off,
/// unless the person chose to leave it there.
fn known_as_full(d: &Desk, account: Uuid) {
    reports(d, account, 100.0, 50.0);
    let mut st = d.0.state.lock();
    let s = st.standing.get_mut(&Some(account)).unwrap();
    (s.ok_at, s.started_at) = (None, None);
    assert!(s.full(chrono::Utc::now()).is_some());
}

/// Each of `ids` has restarted, and waits for the person.
async fn idle_again(d: &Desk, ids: &[Uuid]) {
    for id in ids {
        until(|| d.view(*id).ok().filter(|v| v.live).map(drop)).await;
        d.change(*id, |r, _| r.state = SessionState::Idle);
    }
}

#[tokio::test]
async fn desks_own_move_leaves_the_session_the_person_kept_until_its_login_is_turned_away() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        // Desk's own moves are made here by hand, one at a time.
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        reports(&d, extra, 100.0, 50.0);
        let [kept, other] = two_idle(&d, dir.path()).await;
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let agreed = serde_json::json!({ "from": work, "to": extra, "mayCost": true });
        let uri = "/api/desk/accounts/switch-all";
        let (code, said) = api(&person, "POST", uri, Some(agreed)).await;
        assert_eq!(code, 200, "{said}");
        for id in [kept, other] {
            assert_eq!(started(dir.path(), id, 1).await.0["TOKEN_ON_FD"], EXTRA);
        }
        idle_again(&d, &[kept, other]).await;
        // The yes was for one of them only.
        d.0.state.lock().kept_at_limit.remove(&other);
        known_as_full(&d, extra);

        d.fail_over().await;
        assert_eq!(started(dir.path(), other, 2).await.0["TOKEN_ON_FD"], GOOD);
        assert_eq!(login_of(&d, other), Some(work));
        assert_eq!(login_of(&d, kept), Some(extra), "left where they put it");
        assert_eq!(d.view(kept).unwrap().switching_to, None);

        // Turned away, that login serves it no more, whatever it may cost.
        let recheck = chrono::Utc::now() + chrono::Duration::hours(1);
        d.hub_refused(extra, "its organisation turned it off", recheck, true);
        d.fail_over().await;
        assert_eq!(started(dir.path(), kept, 2).await.0["TOKEN_ON_FD"], GOOD);
        assert_eq!(login_of(&d, kept), Some(work));
        assert_eq!(probes_on(dir.path(), EXTRA), 0);
    })
    .await;
}

#[tokio::test]
async fn a_yes_given_mid_turn_outlasts_a_stop_on_the_login_it_leaves() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        assert!(d.auto_switch());
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        let spare = paste(&d, "Spare", OTHER, false).await;
        reports(&d, extra, 100.0, 50.0);
        let [a, b] = two_idle(&d, dir.path()).await;
        d.change(a, |r, _| r.state = SessionState::Working);
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let uri = format!("/api/desk/sessions/{a}/account");
        let agreed = serde_json::json!({ "account": extra, "mayCost": true });
        let (code, said) = api(&person, "POST", &uri, Some(agreed)).await;
        assert_eq!(code, 200, "{said}");
        assert_eq!(login_of(&d, a), Some(work), "once its turn ends");

        // Another session stops on Work first: Desk's own move takes that
        // one, and not the one the person sent elsewhere.
        stops_on_its_limit(&d, b).await;
        assert_eq!(started(dir.path(), b, 1).await.0["TOKEN_ON_FD"], OTHER);
        assert_eq!(login_of(&d, b), Some(spare));
        let going = d.view(a).unwrap().switching_to.map(|to| to.id);
        assert_eq!(going, Some(extra));

        // Its turn ends on Work's limit: it goes where the person said.
        stops_on_its_limit(&d, a).await;
        assert_eq!(started(dir.path(), a, 1).await.0["TOKEN_ON_FD"], EXTRA);
        idle_again(&d, &[a, b]).await;
        assert!(Desk::kept_at_limit(
            &d.0.state.lock(),
            a,
            chrono::Utc::now()
        ));
        known_as_full(&d, extra);
        d.fail_over().await;
        assert_eq!(login_of(&d, a), Some(extra), "and stays there");
        assert_eq!(probes_on(dir.path(), EXTRA), 0);

        // A stop on the login the yes was for ends it.
        stops_on_its_limit(&d, a).await;
        assert_eq!(started(dir.path(), a, 2).await.0["TOKEN_ON_FD"], OTHER);
        assert_eq!(login_of(&d, a), Some(spare));
    })
    .await;
}

/// A Desk with Work, Next and Spare, the last two with room, and a session
/// of Work's that Desk moves to Next once the turn it is in ends.
async fn moving_to_next(
    pool: workforce_postgres::PostgresPool,
    dir: &Path,
    keys: Arc<MemoryKeys>,
) -> (Desk, [Uuid; 3], Uuid) {
    let (d, _) = reading_desk(pool, key_options(dir, keys)).await;
    assert!(d.auto_switch());
    let work = paste(&d, "Work", GOOD, true).await;
    let next = paste(&d, "Next", USAGE, false).await;
    let spare = paste(&d, "Spare", OTHER, false).await;
    let id = d.create(session(dir, None), None).await.unwrap().id;
    started(dir, id, 0).await;
    d.change(id, |r, _| r.state = SessionState::Working);
    let by = crate::crew::By::desk("a move");
    let v = d.switch_account(id, Some(next), Some(by)).await.unwrap();
    assert_eq!(v.switching_to.map(|to| to.id), Some(next));
    (d, [work, next, spare], id)
}

#[tokio::test]
async fn a_waiting_move_never_lands_on_a_login_that_filled_up_meanwhile() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let (d, [_, next, spare], id) = moving_to_next(pool, dir.path(), keys).await;
        reports(&d, next, 100.0, 50.0);
        let calls = probes_on(dir.path(), USAGE);
        stops_on_its_limit(&d, id).await;
        let (env, _) = started(dir.path(), id, 1).await;
        assert_eq!(env["TOKEN_ON_FD"], OTHER, "to another with room");
        assert_eq!(login_of(&d, id), Some(spare));
        assert_eq!(probes_on(dir.path(), USAGE), calls);
    })
    .await;
}

#[tokio::test]
async fn a_waiting_move_no_login_has_room_for_stays_until_one_does() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let (d, [work, next, spare], id) = moving_to_next(pool, dir.path(), keys).await;
        reports(&d, next, 100.0, 50.0);
        reports(&d, spare, 100.0, 50.0);
        stops_on_its_limit(&d, id).await;
        until(|| d.view(id).unwrap().switching_to.is_none().then_some(())).await;
        assert_eq!(login_of(&d, id), Some(work), "left where it was");
        assert_eq!(starts(dir.path(), id), 1);
        // Next is heard to have room again.
        reports(&d, next, 10.0, 50.0);
        assert_eq!(started(dir.path(), id, 1).await.0["TOKEN_ON_FD"], USAGE);
        assert_eq!(login_of(&d, id), Some(next));
    })
    .await;
}

#[tokio::test]
async fn a_waiting_move_whose_sign_in_is_gone_goes_to_another_login() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeys::default());
        let (d, [_, next, spare], id) = moving_to_next(pool, dir.path(), keys.clone()).await;
        keys.delete(next).unwrap();
        stops_on_its_limit(&d, id).await;
        assert_eq!(started(dir.path(), id, 1).await.0["TOKEN_ON_FD"], OTHER);
        assert_eq!(login_of(&d, id), Some(spare));
        let problems = d.sign_in_problems();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].account, next);
        // Looked at again the once, not over and over.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(starts(dir.path(), id), 2);
    })
    .await;
}

#[tokio::test]
async fn an_older_apps_waiting_move_lands_only_past_the_limit_it_was_checked_at() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        let next = paste(&d, "Next", USAGE, false).await;
        reports(&d, extra, 100.0, 50.0);
        let [a, b] = two_idle(&d, dir.path()).await;
        let app = crate::api::sessions_router(d.clone(), crate::testing::hub_token_alone());
        for (id, to) in [(a, extra), (b, next)] {
            d.change(id, |r, _| r.state = SessionState::Working);
            let uri = format!("/api/desk/sessions/{id}/account");
            let to = serde_json::json!({ "account": to });
            let (code, said) = api(&app, "POST", &uri, Some(to)).await;
            assert_eq!(code, 200, "{said}");
        }
        // Next had room when it was asked for, and none now.
        reports(&d, next, 100.0, 50.0);
        for id in [a, b] {
            d.change(id, |r, _| {
                r.state = SessionState::Done;
                r.last_reply = Some("Fixed the race.".into());
            });
        }
        assert_eq!(started(dir.path(), a, 1).await.0["TOKEN_ON_FD"], EXTRA);
        until(|| d.view(b).unwrap().switching_to.is_none().then_some(())).await;
        assert_eq!(login_of(&d, b), Some(work));
        assert_eq!(starts(dir.path(), b), 1);
    })
    .await;
}

#[tokio::test]
async fn a_removed_accounts_session_waits_for_a_login_with_room() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        let old = paste(&d, "Old", OTHER, false).await;
        let on_old = session(dir.path(), Some(Some(old)));
        let id = d.create(on_old, None).await.unwrap().id;
        started(dir.path(), id, 0).await;
        d.change(id, |r, _| r.state = SessionState::Working);
        reports(&d, work, 100.0, 50.0);
        let mut events = d.events();
        d.remove_account(old).await.unwrap();
        d.change(id, |r, _| {
            r.state = SessionState::Done;
            r.last_reply = Some("Fixed the race.".into());
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(starts(dir.path(), id), 1, "Work is at its limit");
        let waits_for = d.view(id).unwrap().switching_to.map(|to| to.id);
        assert_eq!(waits_for, Some(work));
        // The person is told why, once, however often it is looked at again.
        let told = warnings(&mut events);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(
            told[0]
                .contains(" still runs on a login that was removed: Work is at its 5-hour limit"),
            "{told:?}"
        );
        d.accounts_moved().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(warnings(&mut events).is_empty());
        // Another is signed in, and its first read shows room: it goes there.
        let spare = paste(&d, "Spare", USAGE, false).await;
        reports(&d, spare, 10.0, 50.0);
        assert_eq!(started(dir.path(), id, 1).await.0["TOKEN_ON_FD"], USAGE);
        assert_eq!(login_of(&d, id), Some(spare));
    })
    .await;
}

#[tokio::test]
async fn a_session_goes_on_at_its_own_logins_limit_only_on_the_persons_yes() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        stops_on_its_limit(&d, a).await;
        let by = crate::crew::By::manager("boss", "Boss", "carry on");
        let again = d.switch_account(a, Some(work), Some(by)).await;
        assert!(matches!(again, Err(DeskError::AtLimit(_))), "{again:?}");
        assert_eq!(starts(dir.path(), a), 1);
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let uri = format!("/api/desk/sessions/{a}/account");
        let agreed = serde_json::json!({ "account": work, "mayCost": true });
        let (code, said) = api(&person, "POST", &uri, Some(agreed)).await;
        assert_eq!(code, 200, "{said}");
        let (_, args) = started(dir.path(), a, 1).await;
        assert!(args.trim_end().ends_with("Continue"), "{args}");
    })
    .await;
}

#[tokio::test]
async fn a_read_on_focus_that_finds_a_login_full_moves_its_sessions_past_one_at_its_limit() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        // Read as each is signed in and on focus, not by the timer.
        o.read_usage_every = Some(Duration::from_secs(3600));
        let (d, _) = reading_desk(pool, o).await;
        assert!(d.auto_switch());
        let work = paste(&d, "Work", FULL_READ, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        let spare = paste(&d, "Spare", OTHER, false).await;
        until(|| {
            let st = d.0.state.lock();
            let read = |id| {
                st.usage_tries
                    .contains_key(&super::usage_reads::ReadOf::Claude(Some(id)))
            };
            [work, extra, spare].into_iter().all(read).then_some(())
        })
        .await;
        // Work was nearly full when last read, twenty minutes ago.
        {
            let mut st = d.0.state.lock();
            st.usage_tries.clear();
            let now = chrono::Utc::now();
            let ago = Some(now - chrono::Duration::minutes(20));
            let s = st.standing.get_mut(&Some(work)).unwrap();
            *s = crate::engine_accounts::Standing {
                windows: vec![crate::usage::LimitWindow {
                    used_percent: 85.0,
                    resets_at: Some(now + chrono::Duration::hours(2)),
                    minutes: 300,
                }],
                read_at: ago,
                ok_at: ago,
                ..Default::default()
            };
        }
        let ids = two_idle(&d, dir.path()).await;
        let calls = |token| probes_on(dir.path(), token);
        let (on_work, on_extra) = (calls(FULL_READ), calls(EXTRA));
        assert_eq!(on_extra, 1, "its first read, which found it at its limit");

        d.attended(true);
        for id in ids {
            assert_eq!(started(dir.path(), id, 1).await.0["TOKEN_ON_FD"], OTHER);
            assert_eq!(login_of(&d, id), Some(spare));
        }
        assert_eq!(calls(FULL_READ), on_work + 1, "read once, on focus");
        assert_eq!(calls(EXTRA), on_extra, "never called to move there");
    })
    .await;
}

#[tokio::test]
async fn a_login_turned_away_is_never_said_to_be_replaced_by_one_at_its_limit() {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        let recheck = chrono::Utc::now() + chrono::Duration::hours(1);
        d.hub_refused(work, "its organisation turned it off", recheck, true);
        let using = |d: &Desk| {
            d.account_needs().into_iter().find_map(|n| match n {
                AccountNeed::Refused { using, .. } => Some(using.and_then(|u| u.id)),
                _ => None,
            })
        };
        assert_eq!(using(&d), Some(Some(extra)));
        reports(&d, extra, 100.0, 50.0);
        assert_eq!(using(&d), Some(None));
    })
    .await;
}

/// Keeps sign-ins as [`MemoryKeys`] does, and does `then` once, while the
/// next one is being read.
#[derive(Default)]
struct SlowKeys {
    keys: MemoryKeys,
    then: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Keys for SlowKeys {
    fn get(&self, account: Uuid) -> eyre::Result<Option<crate::engine_accounts::AccountToken>> {
        let then = self.then.lock().take();
        if let Some(then) = then {
            then();
        }
        self.keys.get(account)
    }
    fn set(&self, account: Uuid, token: &crate::engine_accounts::AccountToken) -> eyre::Result<()> {
        self.keys.set(account, token)
    }
    fn delete(&self, account: Uuid) -> eyre::Result<()> {
        self.keys.delete(account)
    }
    fn has(&self, account: Uuid) -> eyre::Result<bool> {
        self.keys.has(account)
    }
    fn name(&self) -> &'static str {
        self.keys.name()
    }
}

#[tokio::test]
async fn a_stop_heard_while_a_sign_in_is_read_ends_the_check() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(SlowKeys::default());
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.account_keys = Some(keys.clone());
        let (d, _) = reading_desk(pool, o).await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", GOOD, true).await;
        let extra = paste(&d, "Extra", EXTRA, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let heard = d.clone();
        *keys.then.lock() = Some(Box::new(move || stopped_with_no_reset_said(&heard, extra)));
        let moved = d.switch_account(a, Some(extra), None).await;
        assert!(matches!(moved, Err(DeskError::AtLimit(_))), "{moved:?}");
        assert!(keys.then.lock().is_none(), "its sign-in was being read");
        assert_eq!(probes_on(dir.path(), EXTRA), 0);
    })
    .await;
}

#[tokio::test]
async fn a_read_served_that_says_no_windows_ends_no_limit() {
    use crate::usage::CheckState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", GOOD, true).await;
        stopped_with_no_reset_said(&d, work);
        let read = d.check_anyway(Some(work)).await.unwrap();
        assert_eq!(read.state, CheckState::Full, "{read:?}");
        assert!(read.ask_anyway.is_some(), "{read:?}");
        assert_eq!(probes_on(dir.path(), GOOD), 1);
        d.0.state.lock().usage_tries.clear();
        let checks = d.check_usage(None).await;
        assert_eq!(checked(&checks, "Work").state, CheckState::Full);
        assert_eq!(probes_on(dir.path(), GOOD), 1, "extra usage may have paid");
    })
    .await;
}

/// A Desk keeping readings, on a computer whose Claude Code is signed in
/// (kim@example.com) and served at its limit on extra usage, and that keeps
/// accounts in `keys` when given.
async fn own_on_extra_usage(
    pool: workforce_postgres::PostgresPool,
    dir: &Path,
    keys: Option<Arc<dyn Keys>>,
) -> Desk {
    let mut o = signed_out_options(dir, Arc::new(MemoryKeys::default()));
    o.account_keys = keys;
    std::fs::write(dir.join("signed-out"), "gmail").unwrap();
    std::fs::write(dir.join("own-extra"), "").unwrap();
    let (d, _) = reading_desk(pool, o).await;
    d.read_engine_now(Engine::Claude).await;
    d
}

/// How many calls were made on the CLI's own sign-in to read or check it.
fn probes_on_own(dir: &Path) -> usize {
    probes_on(dir, "")
}

#[tokio::test]
async fn this_computers_sign_in_at_its_limit_is_never_called_nor_said_not_to_answer() {
    use crate::engine_accounts::OWN_SIGN_IN;
    use crate::usage::CheckState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = own_on_extra_usage(pool, dir.path(), Some(Arc::new(MemoryKeys::default()))).await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        // Never read: its one read shows the limit.
        let checks = d.check_usage(None).await;
        assert_eq!(checked(&checks, OWN_SIGN_IN).state, CheckState::Full);
        assert_eq!(probes_on_own(dir.path()), 1);
        let DeskError::AtLimit(why) = d.switch_account(a, None, None).await.unwrap_err() else {
            panic!("moved onto a sign-in at its limit");
        };
        assert!(
            why.starts_with("This computer's sign-in is at its 5-hour limit until "),
            "{why}"
        );
        assert_eq!(login_of(&d, a), Some(work));
        assert!(!Desk::unchecked_now(&d.0.state.lock(), None));
        d.0.state.lock().usage_tries.clear();
        for s in d.0.state.lock().own_standing.values_mut() {
            s.read_at = Some(chrono::Utc::now() - chrono::Duration::hours(1));
        }
        let checks = d.check_usage(None).await;
        let c = checked(&checks, OWN_SIGN_IN);
        assert!(c.said.contains("Desk didn't check it now"), "{}", c.said);
        assert_eq!(probes_on_own(dir.path()), 1);
        // Named as `null`, it is read on the person's yes; never when no
        // login is named.
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let uri = "/api/desk/accounts/check";
        let unnamed = serde_json::json!({ "mayCost": true });
        let (code, said) = api(&person, "POST", uri, Some(unnamed)).await;
        assert_eq!(code, 400, "{said}");
        assert_eq!(probes_on_own(dir.path()), 1);
        let agreed = serde_json::json!({ "account": null, "mayCost": true });
        let (code, said) = api(&person, "POST", uri, Some(agreed)).await;
        assert_eq!((code, &said["state"]), (200, &"full".into()), "{said}");
        assert_eq!(probes_on_own(dir.path()), 2);
    })
    .await;
}

#[tokio::test]
async fn a_limit_read_outlives_a_restart_on_a_desk_that_keeps_no_accounts() {
    use super::accounts::{KeptStanding, STANDING};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = own_on_extra_usage(pool.clone(), dir.path(), None).await;
        d.check_usage(None).await;
        assert_eq!(probes_on_own(dir.path()), 1);
        // Written by the read itself: nothing else here would.
        let mut written = false;
        for _ in 0..200 {
            let kept = d.0.store.state(STANDING).await.unwrap();
            written = kept.is_some_and(|e| {
                serde_json::from_value::<KeptStanding>(e.value)
                    .unwrap()
                    .own
                    .values()
                    .any(|s| s.read_at.is_some())
            });
            if written {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(written, "the reading was kept");
        drop(d);

        let back = own_on_extra_usage(pool, dir.path(), None).await;
        {
            let mut st = back.0.state.lock();
            for s in st.own_standing.values_mut() {
                s.read_at = s.read_at.map(|t| t - chrono::Duration::hours(1));
            }
            assert!(Desk::standing_of(&st, None)
                .at_limit(chrono::Utc::now())
                .is_some());
        }
        back.check_usage(None).await;
        assert_eq!(probes_on_own(dir.path()), 1, "never read again");
    })
    .await;
}

#[tokio::test]
async fn a_login_at_its_limit_is_read_again_only_on_the_persons_yes() {
    use crate::usage::CheckState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", USAGE, true).await;
        stopped_with_no_reset_said(&d, work);
        let checks = d.check_usage(None).await;
        let c = checked(&checks, "Work");
        assert_eq!(c.state, CheckState::Full, "{c:?}");
        assert_eq!(
            serde_json::to_value(c).unwrap()["askAnyway"],
            serde_json::json!({ "account": work }),
            "the person can be asked"
        );
        assert_eq!(probes_on(dir.path(), USAGE), 0);

        assert!(
            c.said.contains("It stopped on a limit at ")
                && c.said.ends_with("Its plan was never read"),
            "{}",
            c.said
        );

        let app = crate::api::sessions_router(d.clone(), crate::testing::hub_token_alone());
        let person = crate::api::sessions_router(d.clone(), crate::testing::paired_desk());
        let other = crate::api::sessions_router(d.clone(), crate::testing::not_holder());
        let uri = "/api/desk/accounts/check";
        let agreed = serde_json::json!({ "account": work, "mayCost": true });
        for (who, refused) in [(&other, 403), (&app, 401)] {
            let (code, said) = api(who, "POST", uri, Some(agreed.clone())).await;
            assert_eq!(code, refused, "{said}");
        }
        let unsaid = serde_json::json!({ "account": work });
        let (code, said) = api(&person, "POST", uri, Some(unsaid)).await;
        assert_eq!(code, 400, "{said}");
        assert_eq!(probes_on(dir.path(), USAGE), 0);

        let (code, said) = api(&person, "POST", uri, Some(agreed.clone())).await;
        assert_eq!((code, &said["state"]), (200, &"room".into()), "{said}");
        assert_eq!(probes_on(dir.path(), USAGE), 1);
        assert_eq!(work_standing(&d, work).at_limit(chrono::Utc::now()), None);

        // So is one whose reset is known: its provider may have reset it
        // early, or its plan have grown.
        reports(&d, work, 100.0, 40.0);
        let checks = d.check_usage(None).await;
        assert!(checked(&checks, "Work").until.is_some(), "{checks:?}");
        assert!(checked(&checks, "Work").ask_anyway.is_some(), "{checks:?}");
        assert_eq!(probes_on(dir.path(), USAGE), 1);
        let (code, said) = api(&person, "POST", uri, Some(agreed)).await;
        assert_eq!((code, &said["state"]), (200, &"room".into()), "{said}");
        assert!(said.get("askAnyway").is_none(), "{said}");
        assert_eq!(probes_on(dir.path(), USAGE), 2, "one read for each yes");
    })
    .await;
}

#[tokio::test]
async fn a_read_with_room_ends_a_stop_whose_reset_never_moved_here_and_in_the_hubs_pool() {
    use crate::usage::CheckState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, readings) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", USAGE, true).await;
        let refused_at = chrono::Utc::now() - chrono::Duration::hours(1);
        let until = chrono::Utc::now() + chrono::Duration::days(3);
        d.hub_cooling(work, until, refused_at);
        assert_eq!(
            d.pool_accounts()[0].1,
            Some(until),
            "full until its old reset"
        );
        d.check_usage(None).await;
        assert_eq!(probes_on(dir.path(), USAGE), 0, "stopped: never called");
        // Read as the person asked, which may be charged.
        let c = d.check_anyway(Some(work)).await.unwrap();
        assert_eq!(
            (c.state, c.said.as_str()),
            (CheckState::Room, "Work has room: 5-hour 12%, weekly 40%"),
            "{c:?}"
        );
        let (_, full_until, cleared) = d.pool_accounts()[0];
        assert_eq!(full_until, None, "the hub's pool takes it again");
        assert!(
            cleared.is_some_and(|c| c > refused_at),
            "its cooldown ends there too"
        );
        let kept = readings.0.lock().clone();
        assert!(
            kept.iter()
                .any(|(plan, payload)| *plan == crate::usage::LocalPlan::Claude
                    && payload[0]["kind"] == "five_hour"),
            "the reading reaches the plan cards: {kept:?}"
        );
        let st = d.0.state.lock();
        let s = &st.standing[&Some(work)];
        assert_eq!(s.windows.len(), 2);
        assert!(s.read_at.is_some() && s.ok_at.is_some());
    })
    .await;
}

#[tokio::test]
async fn a_read_at_the_limit_keeps_the_account_full_until_the_window_said() {
    use crate::usage::CheckState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", FULL_READ, true).await;
        let checks = d.check_usage(None).await;
        let c = checked(&checks, "Work");
        assert_eq!(c.state, CheckState::Full, "{checks:?}");
        let until = c.until.expect("when it resets");
        assert!(
            c.said.starts_with("Work is at its 5-hour limit until "),
            "{}",
            c.said
        );
        assert_eq!(d.pool_accounts()[0], (work, Some(until), None));
    })
    .await;
}

#[tokio::test]
async fn a_read_that_taught_nothing_is_never_repeated_until_the_login_is_heard_of() {
    use super::usage_reads::ReadOf;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        *d.0.probe_wait.lock() = Duration::from_secs(5);
        // One served and said no windows, one didn't answer in time, and one
        // said nothing at all.
        let silent = paste(&d, "Silent", GOOD, true).await;
        let hung = paste(&d, "Hung", HANG, false).await;
        let mute = paste(&d, "Mute", MUTE, false).await;
        d.check_usage(None).await;
        for token in [GOOD, HANG, MUTE] {
            assert_eq!(probes_on(dir.path(), token), 1);
        }
        // Whether the timer reads it, Desk in front of the person.
        let due = |id: Uuid, after: chrono::Duration| {
            let at = chrono::Utc::now() + after;
            let mut st = d.0.state.lock();
            st.attended_at = Some(at);
            Desk::read_due(&st, ReadOf::Claude(Some(id)), at)
        };
        for id in [silent, hung, mute] {
            for after in [chrono::Duration::minutes(31), chrono::Duration::days(8)] {
                assert!(!due(id, after), "{after}");
            }
            // A session on it reports its plan: read as any login is.
            reports(&d, id, 10.0, 50.0);
            assert!(due(id, chrono::Duration::minutes(31)));
        }
    })
    .await;
}

#[tokio::test]
async fn a_moves_check_and_a_read_at_once_make_one_call() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", USAGE, true).await;
        let later = paste(&d, "Later", LATER, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let (_, moved) = tokio::join!(d.check_usage(None), d.switch_account(a, Some(later), None));
        moved.unwrap();
        assert_eq!(login_of(&d, a), Some(later));
        assert_eq!(probes_on(dir.path(), LATER), 1);
    })
    .await;
}

#[tokio::test]
async fn a_plan_known_as_an_account_and_this_computers_sign_in_is_called_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = own_on_extra_usage(pool, dir.path(), Some(Arc::new(MemoryKeys::default()))).await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", USAGE, true).await;
        let home = paste(&d, "Home", LATER_EXTRA, false).await;
        d.link_own_sign_in(Some(home)).await.unwrap();
        let [a, _] = two_idle(&d, dir.path()).await;
        // The move waits for the read, which finds the plan at its limit.
        let (_, moved) = tokio::join!(d.check_usage(None), d.switch_account(a, None, None));
        assert!(matches!(moved, Err(DeskError::AtLimit(_))), "{moved:?}");
        assert_eq!(probes_on(dir.path(), LATER_EXTRA), 1);
        assert_eq!(probes_on_own(dir.path()), 0);
    })
    .await;
}

#[tokio::test]
async fn a_read_that_fails_is_said_plainly_and_waits_longer_each_time() {
    use super::usage_reads::ReadOf;
    use crate::usage::CheckState;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", BROKEN, true).await;
        let gone = paste(&d, "Old", GOOD, false).await;
        d.0.state
            .lock()
            .sign_in_problems
            .insert(gone, crate::engine_accounts::SignInProblem::Gone);
        let checks = d.check_usage(None).await;
        let c = checked(&checks, "Work");
        assert_eq!(
            (c.state, c.said.as_str()),
            (
                CheckState::Unread,
                "Desk couldn't read Work's plan just now: API Error: 500"
            )
        );
        assert_eq!(
            checked(&checks, "Old").said,
            "Old isn't signed in: sign it in again in Settings → Engines"
        );
        let tried = |d: &Desk| d.0.state.lock().usage_tries[&ReadOf::Claude(Some(work))];
        let first = tried(&d);
        assert_eq!(first.failures, 1);
        let due = |at| Desk::read_due(&d.0.state.lock(), ReadOf::Claude(Some(work)), at);
        assert!(!due(first.at + chrono::Duration::minutes(14)));
        assert!(due(first.at + chrono::Duration::minutes(15)));
        d.check_usage(None).await;
        let second = tried(&d);
        assert_eq!(second.failures, 2);
        assert!(
            !due(second.at + chrono::Duration::minutes(29)),
            "it waits longer"
        );
        assert!(due(second.at + chrono::Duration::minutes(30)));
    })
    .await;
}

#[tokio::test]
async fn desk_reads_a_login_once_signed_in_and_not_again_until_its_cadence() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        o.read_usage_every = Some(Duration::from_millis(50));
        let (d, _) = reading_desk(pool, o).await;
        let work = paste(&d, "Work", USAGE, true).await;
        until(|| {
            d.0.state
                .lock()
                .standing
                .get(&Some(work))
                .and_then(|s| s.read_at)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let probes = std::fs::read_to_string(dir.path().join("probes")).unwrap_or_default();
        assert_eq!(
            probes.lines().filter(|t| *t == USAGE).count(),
            1,
            "read once, then not again until its cadence: {probes}"
        );
    })
    .await;
}

/// Work stopped on its weekly limit for `stopped_for`, its sessions moved to
/// Personal: a read of Work with room, as the person asked for, asks to switch
/// back, once, told to every Desk.
async fn a_read_with_room_asks_to_switch_back(stopped_for: chrono::Duration) {
    use crate::engine_accounts::AccountNeed;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            account_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let (work, personal, a, b) = two_on(&d, dir.path(), USAGE).await;
        stops_on_its_limit(&d, a).await;
        {
            let mut st = d.0.state.lock();
            let s = st.standing.get_mut(&Some(work)).unwrap();
            s.hit_until = Some(chrono::Utc::now() + stopped_for);
            s.hit_window = Some(10_080);
        }
        until_need(&d).await;
        d.switch_all(
            Engine::Claude,
            Some(work),
            Some(personal),
            crate::crew::By::you(),
        )
        .await
        .unwrap();
        until(|| d.view(a).ok().filter(|v| v.live).map(drop)).await;
        until(|| d.view(b).ok().filter(|v| v.live).map(drop)).await;
        for id in [a, b] {
            d.change(id, |r, _| r.state = SessionState::Idle);
        }
        assert!(d.account_needs().is_empty(), "{:?}", d.account_needs());
        let mut told = d.events();
        let read = d.check_anyway(Some(work)).await.unwrap();
        assert_eq!(read.state, crate::usage::CheckState::Room, "{read:?}");
        let asked = |needs: &[AccountNeed]| {
            needs
                .iter()
                .filter(|n| {
                    matches!(n, AccountNeed::Reset { account, from, sessions, .. }
                        if account.id == Some(work) && from.id == Some(personal) && sessions.len() == 2)
                })
                .count()
        };
        assert_eq!(asked(&d.account_needs()), 1, "{:?}", d.account_needs());
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(crate::model::DeskEvent::Accounts { needs, .. }) = told.recv().await {
                    if asked(&needs) == 1 {
                        return;
                    }
                }
            }
        })
        .await
        .expect("every Desk is told to ask");
    })
    .await;
}

#[tokio::test]
async fn a_read_with_room_whose_reset_never_moved_asks_to_switch_back() {
    a_read_with_room_asks_to_switch_back(chrono::Duration::days(5)).await;
}

#[tokio::test]
async fn a_read_with_its_window_begun_again_asks_to_switch_back() {
    a_read_with_room_asks_to_switch_back(chrono::Duration::days(2)).await;
}

#[tokio::test]
async fn a_read_that_fails_never_holds_a_login_back_from_moves() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        let work = paste(&d, "Work", MUTE, true).await;
        let checks = d.check_usage(None).await;
        assert_eq!(
            checked(&checks, "Work").state,
            crate::usage::CheckState::Unread
        );
        let st = d.0.state.lock();
        assert!(!Desk::unchecked_now(&st, Some(work)));
        assert!(!st.sign_in_problems.contains_key(&work));
    })
    .await;
}

#[tokio::test]
async fn check_now_of_one_kind_reads_only_its_logins() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        paste(&d, "Work", USAGE, true).await;
        assert!(d
            .check_usage(Some(workforce_common::usage::PlanKind::Chatgpt))
            .await
            .is_empty());
        let probes = std::fs::read_to_string(dir.path().join("probes")).unwrap_or_default();
        assert!(!probes.contains(USAGE), "{probes}");
        let checks = d
            .check_usage(Some(workforce_common::usage::PlanKind::Claude))
            .await;
        assert_eq!(
            checked(&checks, "Work").state,
            crate::usage::CheckState::Room
        );
    })
    .await;
}

#[tokio::test]
async fn a_login_passed_over_is_held_till_then_and_a_stop_heard_meanwhile_for_as_long_as_ever() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", USAGE, false).await;
        let full = paste(&d, "Full", FULL, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let now = chrono::Utc::now();
        let mins = chrono::Duration::minutes;
        let six_hours = now + chrono::Duration::hours(6);
        for id in [work, next, full] {
            d.hub_passes_over(id, now + mins(15), now);
            let standing = work_standing(&d, id);
            assert_eq!(standing.full(now), None, "no stop: {standing:?}");
            assert!(standing.at_limit(now + mins(14)).is_some());
            assert_eq!(standing.at_limit(now + mins(16)), None);
        }
        let moved = d.switch_account(a, Some(next), None).await;
        assert!(matches!(moved, Err(DeskError::AtLimit(_))), "{moved:?}");
        d.check_usage(None).await;
        for token in [GOOD, USAGE, FULL] {
            assert_eq!(probes_on(dir.path(), token), 0);
        }
        // A session's stop, the hub's own and a check's, no reset said.
        {
            let mut st = d.0.state.lock();
            let raw = Desk::raw_running(&st, a);
            let hit = crate::limit::LimitHit {
                window: None,
                resets_at: None,
                at: None,
                model: None,
            };
            Desk::mark_session_hit(&mut st, a, &raw, Some(&hit));
        }
        d.hub_cooling_unsaid(next, now + mins(15), chrono::Utc::now());
        d.check_anyway(Some(full)).await.unwrap();
        for id in [work, next, full] {
            let standing = work_standing(&d, id);
            assert_eq!(standing.hit_until, None, "{standing:?}");
            assert!(standing.at_limit(six_hours).is_some(), "{standing:?}");
        }
    })
    .await;
}

#[tokio::test]
async fn extra_usage_spent_holds_a_login_until_its_full_window_resets_else_as_a_stop_with_none_said(
) {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let known = paste(&d, "Known", GOOD, true).await;
        let unknown = paste(&d, "Unknown", OTHER, false).await;
        let checked = paste(&d, "Checked", CREDIT, false).await;
        // Served since they were read at their 5-hour limit: on extra usage.
        for id in [known, checked] {
            reports(&d, id, 100.0, 50.0);
            let raw = super::identities::Raw::Account(id);
            d.ok_seen(&raw, chrono::Utc::now());
        }
        // Then it is spent, as the hub's calls and a check find.
        let now = chrono::Utc::now();
        let hours = chrono::Duration::hours;
        for id in [known, unknown] {
            d.hub_credit_spent(id, now + chrono::Duration::minutes(15), chrono::Utc::now());
        }
        // One last read well below full is only passed over.
        let roomy = paste(&d, "Roomy", USAGE, false).await;
        reports(&d, roomy, 20.0, 50.0);
        d.hub_credit_spent(
            roomy,
            now + chrono::Duration::minutes(15),
            chrono::Utc::now(),
        );
        let standing = work_standing(&d, roomy);
        assert_eq!(standing.hit_at, None, "{standing:?}");
        assert!(standing.at_limit(chrono::Utc::now()).is_some());
        assert_eq!(standing.at_limit(now + hours(1)), None);
        d.check_anyway(Some(checked)).await.unwrap();
        for id in [known, checked] {
            let standing = work_standing(&d, id);
            let resets = standing.windows.iter().find(|w| w.minutes == 300).unwrap();
            assert!(standing.hit_at.is_some(), "{standing:?}");
            assert_eq!(standing.hit_until, resets.resets_at, "{standing:?}");
            assert!(standing.at_limit(now + hours(1)).is_some());
            assert_eq!(standing.at_limit(now + hours(3)), None);
        }
        let standing = work_standing(&d, unknown);
        assert!(standing.at_limit(now + hours(6)).is_some(), "{standing:?}");
    })
    .await;
}

#[tokio::test]
async fn a_persons_waiting_move_that_is_dropped_is_told_once_and_desks_own_isnt() {
    use crate::crew::By;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", USAGE, false).await;
        let [a, b] = two_idle(&d, dir.path()).await;
        let mut events = d.events();
        for (id, by) in [(a, By::you()), (b, By::desk("a move"))] {
            d.change(id, |r, _| r.state = SessionState::Working);
            d.switch_account(id, Some(next), Some(by)).await.unwrap();
        }
        reports(&d, next, 100.0, 50.0);
        for id in [a, b] {
            d.change(id, |r, _| {
                r.state = SessionState::Done;
                r.last_reply = Some("Fixed the race.".into());
            });
            until(|| d.view(id).unwrap().switching_to.is_none().then_some(())).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let told = warnings(&mut events);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(
            told[0].contains(" wasn't moved as you asked: Next is at its 5-hour limit")
                && told[0].ends_with(", so it stayed on Work."),
            "{told:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn desk_checks_a_login_that_didnt_answer_less_often_each_time_until_it_is_heard_of() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", GOOD, true).await;
        // It prints nothing at all, at once.
        let mute = paste(&d, "Mute", MUTE, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        // Whether it is left out of moves `after` minutes from now.
        let left_out = |id: Uuid, after: i64| {
            let at = chrono::Utc::now() + chrono::Duration::minutes(after);
            Desk::unchecked_at(&d.0.state.lock(), Some(id), at)
        };
        for (calls, wait) in [(1, 10), (2, 20), (3, 40)] {
            let check = || d.verify_for_desk(Engine::Claude, Some(mute));
            assert!(check().await.is_err());
            assert_eq!(probes_on(dir.path(), MUTE), calls);
            assert!(left_out(mute, wait - 1), "{wait}");
            assert!(!left_out(mute, wait + 1), "{wait}");
            // Not again while it waits, and said why.
            let Err(DeskError::Conflict(why)) = check().await else {
                panic!("checked while it waits")
            };
            assert!(
                why.starts_with("Mute didn't answer Desk's last check"),
                "{why}"
            );
            assert_eq!(probes_on(dir.path(), MUTE), calls);
            wait_is_over(&d, mute);
        }
        // The person's own move and Check now call it, and make no wait of
        // Desk's longer.
        assert!(d.switch_account(a, Some(mute), None).await.is_err());
        assert_eq!(probes_on(dir.path(), MUTE), 4);
        assert!(left_out(mute, 9) && !left_out(mute, 11));
        d.check_usage(None).await;
        assert_eq!(untaught(&d, mute).hung, 3);
        untaught_as(&d, mute, |u| u.hung = 40);
        wait_is_over(&d, mute);
        assert!(d.verify_for_desk(Engine::Claude, Some(mute)).await.is_err());
        assert!(
            left_out(mute, 239) && !left_out(mute, 241),
            "never over 4 hours"
        );
        // A turn served there ends the wait and the count.
        let raw = super::identities::Raw::Account(mute);
        d.ok_seen(&raw, chrono::Utc::now());
        assert!(!left_out(mute, 0));
        assert!(d.verify_for_desk(Engine::Claude, Some(mute)).await.is_err());
        assert!(left_out(mute, 9) && !left_out(mute, 11));
        // A reading ends it too.
        reports(&d, mute, 10.0, 50.0);
        assert!(!left_out(mute, 0));
        // One cut off for taking too long waits as well, however little of
        // its call was made by then.
        let hung = paste(&d, "Hung", HANG, false).await;
        untaught_as(&d, hung, |u| u.hung = 1);
        wait_is_over(&d, hung);
        *d.0.probe_wait.lock() = Duration::ZERO;
        assert!(d.verify_for_desk(Engine::Claude, Some(hung)).await.is_err());
        assert!(left_out(hung, 19) && !left_out(hung, 21));
    })
    .await;
}

#[tokio::test]
async fn desk_moves_on_an_answer_with_no_windows_for_15_minutes_and_repeats_its_check_less_often() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", GOOD, true).await;
        let quiet = paste(&d, "Quiet", OTHER, false).await;
        let at = |after: i64| chrono::Utc::now() + chrono::Duration::minutes(after);
        let stands = |after| Desk::answer_stands(&d.0.state.lock(), Some(quiet), at(after));
        let left_out = |after| Desk::unchecked_at(&d.0.state.lock(), Some(quiet), at(after));
        let check = || d.verify_for_desk(Engine::Claude, Some(quiet));
        for (calls, wait) in [(1, 10), (2, 20), (3, 40)] {
            check().await.unwrap();
            assert_eq!(probes_on(dir.path(), OTHER), calls);
            assert!(stands(14) && !stands(16), "{wait}");
            // Too old to go by, it is left out until its next check is due.
            assert!(!left_out(14));
            assert_eq!(left_out(16), wait > 16, "{wait}");
            assert!(!left_out(wait + 1), "{wait}");
            verified_long_ago(&d, quiet);
            check().await.unwrap();
            assert_eq!(probes_on(dir.path(), OTHER), calls, "moved to unchecked");
            wait_is_over(&d, quiet);
        }
        // Old, and its next check not due: refused, and not called.
        let old = chrono::Utc::now() - chrono::Duration::minutes(16);
        untaught_as(&d, quiet, |u| (u.at, u.until) = (old, at(20)));
        let Err(DeskError::Conflict(why)) = check().await else {
            panic!("moved to on an old answer")
        };
        assert!(why.starts_with("Quiet didn't say how much"), "{why}");
        assert_eq!(probes_on(dir.path(), OTHER), 3);
        // Each way is counted alone: one that didn't answer after many that
        // did waits 10 minutes, and so does the next that does.
        for (hangs, before) in [(true, (9, 0)), (false, (0, 9))] {
            untaught_as(&d, quiet, |u| (u.answered, u.hung) = before);
            wait_is_over(&d, quiet);
            d.0.state.lock().verified.clear();
            *d.0.probe_wait.lock() = match hangs {
                true => Duration::ZERO,
                false => super::failover::PROBE_WAIT,
            };
            assert_eq!(check().await.is_err(), hangs);
            let left = untaught(&d, quiet);
            assert_eq!(left.until - left.at, chrono::Duration::minutes(10));
        }
        assert!(stands(1));
        // At its limit since: it stands no longer, nor once it is read.
        stopped_with_no_reset_said(&d, quiet);
        assert!(!stands(1));
        reports(&d, quiet, 10.0, 50.0);
        assert!(!stands(1));
    })
    .await;
}

/// What the last call on `account` that taught nothing left.
fn untaught(d: &Desk, account: Uuid) -> super::failover::Untaught {
    d.0.state.lock().told_nothing[&super::identities::Raw::Account(account)]
}

/// The same, changed by `f`; from a check a minute ago when there is none.
fn untaught_as(d: &Desk, account: Uuid, f: impl FnOnce(&mut super::failover::Untaught)) {
    let now = chrono::Utc::now();
    let mut st = d.0.state.lock();
    let raw = super::identities::Raw::Account(account);
    f(st.told_nothing
        .entry(raw)
        .or_insert(super::failover::Untaught {
            at: now,
            served: false,
            until: now + chrono::Duration::minutes(10),
            answered: 0,
            hung: 0,
            for_move: true,
            woken: false,
        }));
}

/// Desk may check `account` again, and its last answer is too old to go by.
fn wait_is_over(d: &Desk, account: Uuid) {
    let now = chrono::Utc::now();
    let mut st = d.0.state.lock();
    // Its readings and sign-in are as old, or the call would be from before.
    let s = st.standing.entry(Some(account)).or_default();
    let ago = |hours| Some(now - chrono::Duration::hours(hours));
    s.signed_in_at = s.signed_in_at.and(ago(9));
    s.ok_at = s.ok_at.and(ago(8));
    drop(st);
    untaught_as(d, account, |u| {
        u.at = now - chrono::Duration::hours(5);
        u.until = now - chrono::Duration::minutes(1);
    });
    d.0.state.lock().verified.remove(&Some(account));
}

/// `account`'s check is older than what a move by hand goes by.
fn verified_long_ago(d: &Desk, account: Uuid) {
    if let Some(then) = std::time::Instant::now().checked_sub(Duration::from_secs(360)) {
        d.0.state.lock().verified.insert(Some(account), then);
    }
}

#[tokio::test]
async fn desks_own_move_of_two_sessions_goes_by_one_answer_with_no_windows() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let quiet = paste(&d, "Quiet", OTHER, false).await;
        let sessions = two_idle(&d, dir.path()).await;
        d.verify_for_desk(Engine::Claude, Some(quiet))
            .await
            .unwrap();
        verified_long_ago(&d, quiet);
        known_as_full(&d, work);
        d.fail_over().await;
        for id in sessions {
            until(|| (login_of(&d, id) == Some(quiet)).then_some(())).await;
        }
        assert_eq!(probes_on(dir.path(), OTHER), 1);
    })
    .await;
}

#[tokio::test]
async fn a_bosss_move_waits_as_desks_own_does_and_the_persons_doesnt() {
    use crate::crew::By;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let mute = paste(&d, "Mute", MUTE, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        let boss = || By::manager("boss", "Boss", "more room there");
        for (by, calls) in [(boss(), 1), (boss(), 1), (By::you(), 2)] {
            let moved = d.switch_account(a, Some(mute), Some(by)).await;
            assert!(matches!(moved, Err(DeskError::Conflict(_))), "{moved:?}");
            assert_eq!(probes_on(dir.path(), MUTE), calls);
        }
        let all = d.switch_all(Engine::Claude, Some(work), Some(mute), boss());
        assert!(all.await.is_err());
        assert_eq!(probes_on(dir.path(), MUTE), 2);
        assert_eq!(login_of(&d, a), Some(work));
    })
    .await;
}

#[tokio::test]
async fn desk_looks_again_once_when_a_wait_ends_with_every_session_stopped() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", OTHER, false).await;
        let sessions = two_idle(&d, dir.path()).await;
        known_as_full(&d, work);
        // It didn't answer Desk's check: nothing moves there while it waits.
        untaught_as(&d, next, |_| {});
        d.set_auto_switch(true).await.unwrap();
        d.attended(true);
        d.look_after_waits(chrono::Utc::now()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(probes_on(dir.path(), OTHER), 0);
        assert!(sessions.iter().all(|id| login_of(&d, *id) == Some(work)));
        // Its wait ends, and nothing else happens.
        wait_is_over(&d, next);
        d.look_after_waits(chrono::Utc::now()).await;
        for id in sessions {
            until(|| (login_of(&d, id) == Some(next)).then_some(())).await;
        }
        assert_eq!(probes_on(dir.path(), OTHER), 1);
    })
    .await;
}

#[tokio::test]
async fn a_wait_that_ends_is_told_once_whatever_ended_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let next = paste(&d, "Next", OTHER, true).await;
        let over = |after: i64| {
            let at = chrono::Utc::now() + chrono::Duration::minutes(after);
            Desk::waits_over(&mut d.0.state.lock(), at)
        };
        assert!(!over(0), "nothing waits");
        untaught_as(&d, next, |_| {});
        assert!(!over(9));
        assert!(over(11));
        assert!(!over(11) && !over(600), "once");
        // The next call that teaches nothing makes a wait of its own, ended
        // here by a turn served there.
        untaught_as(&d, next, |u| u.woken = false);
        assert!(!over(1));
        d.ok_seen(&super::identities::Raw::Account(next), chrono::Utc::now());
        assert!(over(1));
        assert!(!over(1), "once");
        // One that served leaves the login out only once it is too old.
        untaught_as(&d, next, |u| {
            (u.served, u.woken) = (true, false);
            u.until = u.at + chrono::Duration::minutes(40);
        });
        assert!(!over(1) && !over(20));
        assert!(over(41));
        assert!(!over(41), "once");
        // A read holds no move back, but the timer doesn't repeat it, whether
        // it said nothing or only none of the windows.
        let mute = paste(&d, "Mute", MUTE, false).await;
        d.0.state.lock().told_nothing.clear();
        for (id, served) in [(next, true), (mute, false)] {
            let read = d.read_claude(Some(id), super::failover::Probing::Usage);
            read.await.unwrap();
            let left = untaught(&d, id);
            assert_eq!((left.served, left.for_move), (served, false));
            assert!(!over(9));
            assert!(over(11));
            assert!(!over(11), "once");
        }
    })
    .await;
}

#[tokio::test]
async fn a_wait_that_ends_while_its_login_is_held_is_told_once_the_hold_ends() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let next = paste(&d, "Next", OTHER, true).await;
        let mins = chrono::Duration::minutes;
        let week = 7 * 24 * 60;
        // Whether one is told `after` minutes from now.
        let over = |after: i64| {
            let at = chrono::Utc::now() + mins(after);
            Desk::waits_over(&mut d.0.state.lock(), at)
        };
        // Passed over for longer than it waits.
        untaught_as(&d, next, |_| {});
        let now = chrono::Utc::now();
        d.hub_passes_over(next, now + mins(30), now);
        assert!(!over(11) && !over(29));
        assert!(over(31));
        assert!(!over(31), "once");
        // Stopped six hours ago, with no reset said: held for a week.
        untaught_as(&d, next, |u| u.woken = false);
        stopped_with_no_reset_said(&d, next);
        assert!(!over(11) && !over(week - 7 * 60));
        assert!(over(week));
        assert!(!over(week), "once");
    })
    .await;
}

#[tokio::test]
async fn a_printed_error_after_a_call_that_taught_nothing_waits_longer_each_time_and_wakes_desk() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        let broken = paste(&d, "Broken", BROKEN, true).await;
        let over = |after: i64| {
            let at = chrono::Utc::now() + chrono::Duration::minutes(after);
            Desk::waits_over(&mut d.0.state.lock(), at)
        };
        // It didn't answer Desk's check, and Desk looked again since.
        untaught_as(&d, broken, |u| (u.hung, u.woken) = (1, true));
        for (calls, wait) in [(1, 20), (2, 40)] {
            wait_is_over(&d, broken);
            let check = d.verify_for_desk(Engine::Claude, Some(broken));
            assert!(check.await.is_err());
            assert_eq!(probes_on(dir.path(), BROKEN), calls);
            assert!(!over(wait - 1), "{wait}");
            assert!(over(wait + 1), "{wait}");
            assert!(!over(wait + 1), "once");
        }
    })
    .await;
}

#[tokio::test]
async fn a_wait_that_ended_with_nobody_there_wakes_desk_once_somebody_is_back() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut o = key_options(dir.path(), Arc::new(MemoryKeys::default()));
        // Looked at when kicked, not by the timer.
        o.read_usage_every = Some(Duration::from_secs(3600));
        let (d, _) = reading_desk(pool, o).await;
        d.set_auto_switch(false).await.unwrap();
        let work = paste(&d, "Work", GOOD, true).await;
        let next = paste(&d, "Next", OTHER, false).await;
        // Each is read once as it is signed in.
        until(|| {
            let st = d.0.state.lock();
            let read = |id| {
                let raw = super::identities::Raw::Account(id);
                st.told_nothing.contains_key(&raw)
            };
            [work, next].into_iter().all(read).then_some(())
        })
        .await;
        drop(d.0.usage_reads.lock().await);
        let sessions = two_idle(&d, dir.path()).await;
        known_as_full(&d, work);
        untaught_as(&d, next, |u| {
            (u.at, u.served, u.for_move, u.woken) = (chrono::Utc::now(), false, true, false);
            u.until = u.at + chrono::Duration::minutes(10);
        });
        // What that set going is done before moves are on, so that nothing but
        // the wait's end can have Desk look.
        tokio::time::sleep(Duration::from_millis(300)).await;
        d.0.state.lock().auto_switch = true;
        let calls = probes_on(dir.path(), OTHER);
        // Its wait ends with nobody there: no check, however often it looks.
        wait_is_over(&d, next);
        d.0.usage_kick.notify_one();
        d.look_after_waits(chrono::Utc::now()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(probes_on(dir.path(), OTHER), calls);
        assert!(!untaught(&d, next).woken, "kept for when somebody is back");
        assert!(sessions.iter().all(|id| login_of(&d, *id) == Some(work)));
        // Back: the loop looks by itself, and its one check moves them both.
        d.attended(true);
        for id in sessions {
            until(|| (login_of(&d, id) == Some(next)).then_some(())).await;
        }
        assert_eq!(probes_on(dir.path(), OTHER), calls + 1);
    })
    .await;
}

#[tokio::test]
async fn a_plan_whose_call_just_taught_nothing_isnt_called_on_its_other_sign_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = own_on_extra_usage(pool, dir.path(), Some(Arc::new(MemoryKeys::default()))).await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", USAGE, true).await;
        // It serves after a second, and says no windows.
        let home = paste(&d, "Home", LATER, false).await;
        d.link_own_sign_in(Some(home)).await.unwrap();
        let [a, _] = two_idle(&d, dir.path()).await;
        let (_, moved) = tokio::join!(d.check_usage(None), d.switch_account(a, None, None));
        assert!(matches!(moved, Err(DeskError::Conflict(_))), "{moved:?}");
        assert_eq!(probes_on(dir.path(), LATER), 1);
        assert_eq!(probes_on_own(dir.path()), 0);
    })
    .await;
}

#[tokio::test]
async fn signing_this_computers_claude_code_in_again_as_who_it_was_starts_its_reads_again() {
    use super::usage_reads::ReadOf;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = own_on_extra_usage(pool, dir.path(), None).await;
        // It serves, and says no windows.
        std::fs::remove_file(dir.path().join("own-extra")).unwrap();
        let due = || {
            let at = chrono::Utc::now() + chrono::Duration::minutes(31);
            let mut st = d.0.state.lock();
            st.attended_at = Some(at);
            Desk::read_due(&st, ReadOf::Claude(None), at)
        };
        d.check_usage(None).await;
        assert_eq!(probes_on_own(dir.path()), 1);
        assert!(!due());
        // Only looked at again, it is who it was.
        d.read_engine_now(Engine::Claude).await;
        assert!(!due());
        // Signed in again inside a session.
        d.signed_in_inside(Uuid::new_v4()).await;
        assert!(due());
        {
            // As it falls due, no sooner than before the sign-in.
            let st = d.0.state.lock();
            let now = chrono::Utc::now();
            assert!(!Desk::read_due(&st, ReadOf::Claude(None), now));
        }
        d.0.state.lock().usage_tries.clear();
        d.check_usage(None).await;
        assert_eq!(probes_on_own(dir.path()), 2);
        assert!(!due());
        // Signed out, then in, as Desk's looks find.
        for said in ["out", "gmail"] {
            std::fs::write(dir.path().join("signed-out"), said).unwrap();
            d.read_engine_now(Engine::Claude).await;
        }
        assert!(due());
    })
    .await;
}

#[tokio::test]
async fn a_check_that_fails_after_an_old_wait_is_over_leaves_the_login_out_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = reading_desk(
            pool,
            key_options(dir.path(), Arc::new(MemoryKeys::default())),
        )
        .await;
        d.set_auto_switch(false).await.unwrap();
        paste(&d, "Work", GOOD, true).await;
        let broken = paste(&d, "Broken", BROKEN, false).await;
        let [a, _] = two_idle(&d, dir.path()).await;
        // It didn't answer an hour ago, and prints an error now.
        wait_is_over(&d, broken);
        assert!(!Desk::unchecked_now(&d.0.state.lock(), Some(broken)));
        assert!(d.switch_account(a, Some(broken), None).await.is_err());
        assert!(Desk::unchecked_now(&d.0.state.lock(), Some(broken)));
    })
    .await;
}
