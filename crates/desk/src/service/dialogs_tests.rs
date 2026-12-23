//! A session held at its CLI's own dialog before it starts: said, in the
//! person's Needs you list, untouched by Desk, its bosses and agents, and
//! back where it was once the person answers it.

use std::path::PathBuf;

use serde_json::json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;

use super::tests::{eventually, fake_cli, new_session, options, post};
use super::*;
use crate::open_item::{dialog_key, ClosedBy};
use crate::store::{build_pool, DeskStore};

const BOSS: &str = "sarah";

/// A computer's home whose Claude Code asks "Trust this repository?" of
/// `repo` as it starts, and goes on once `answered` is made beside it (or
/// exits once `refused` is), keeping every byte typed into it in `typed`.
struct Home {
    _dir: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let repo = home.join("dev/projects/infra");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            home.join(".claude.json"),
            json!({ "hasCompletedOnboarding": true, "theme": "dark", "projects": {} }).to_string(),
        )
        .unwrap();
        let cli = format!(
            "#!/bin/sh\n\
             case \"$1\" in --version) echo '2.1.300 (Claude Code)'; exit 0 ;; esac\n\
             stty raw -echo 2>/dev/null\n\
             cat > {h}/typed &\n\
             printf '\\033[2J\\033[H\\033[1mTrust this repository?\\033[m\\r\\n\\r\\n{r}\\r\\n\\r\\n'\n\
             printf '\\033[36m\\342\\235\\257 1. Yes, I trust this repository\\033[m\\r\\n  2. No, exit\\r\\n\\r\\n'\n\
             printf 'Enter to confirm \\302\\267 Esc to exit\\r\\n'\n\
             while [ ! -e {h}/answered ]; do [ -e {h}/refused ] && exit 1; sleep 0.02; done\n\
             printf '\\033[2J\\033[H\\342\\225\\255\\342\\224\\200\\342\\225\\256\\r\\n\\342\\224\\202 > \\342\\224\\202\\r\\n'\n\
             exec sleep 60\n",
            h = home.display(),
            r = repo.display(),
        );
        workforce_common::executable::write(&home.join("claude"), &cli).unwrap();
        Self {
            _dir: dir,
            home,
            repo,
        }
    }

    async fn desk(&self, pool: workforce_postgres::PostgresPool, cli: PathBuf) -> Desk {
        let d = self.bossless(pool, cli).await;
        d.set_bosses(vec![crate::service::Boss {
            agent: BOSS.into(),
            name: "Sarah".into(),
            scope: crate::scope::Scope::Ungrouped,
            level: "act".into(),
            takes_questions: true,
        }]);
        d
    }

    async fn bossless(&self, pool: workforce_postgres::PostgresPool, cli: PathBuf) -> Desk {
        DeskStore::migrate(&pool).await.unwrap();
        let mut o = options(&self.home);
        o.programs.insert(Engine::Claude, cli);
        o.env
            .insert("HOME".into(), self.home.to_string_lossy().into_owned());
        Desk::start(
            DeskStore::from_pool(pool),
            o,
            Default::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap()
    }

    fn cli(&self) -> PathBuf {
        self.home.join("claude")
    }

    fn typed(&self) -> String {
        std::fs::read_to_string(self.home.join("typed")).unwrap_or_default()
    }

    fn config(&self) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(self.home.join(".claude.json")).unwrap())
            .unwrap()
    }
}

async fn waiting(d: &Desk, id: Uuid) -> SessionView {
    eventually("the session waits on its dialog", async || {
        d.view(id)
            .ok()
            .filter(|v| v.state == SessionState::Blocked && v.pending.is_some())
    })
    .await
}

async fn items(d: &Desk, id: Uuid) -> Vec<crate::open_item::OpenItem> {
    items_of(d, BOSS, id).await
}

async fn items_of(d: &Desk, boss: &str, id: Uuid) -> Vec<crate::open_item::OpenItem> {
    d.0.store
        .items_not_closed(Some(boss))
        .await
        .unwrap()
        .into_iter()
        .filter(|i| i.dedupe_key == dialog_key(id))
        .collect()
}

fn refused<T: std::fmt::Debug>(r: Result<T, DeskError>) {
    match r {
        Err(DeskError::Conflict(why)) => assert_eq!(why, dialogs::DIALOG_REFUSED),
        other => panic!("not refused: {other:?}"),
    }
}

#[tokio::test]
async fn a_session_held_at_trusting_its_folder_waits_on_the_person_until_they_answer() {
    with_test_pool(build_pool, |pool| async move {
        let home = Home::new();
        let d = home.desk(pool, home.cli()).await;
        let s = new_session(&d, &home.repo).await;

        let v = waiting(&d, s.id).await;
        let p = v.pending.clone().unwrap();
        assert_eq!((p.tool.as_str(), p.answerable), ("Trust", false));
        assert_eq!(p.detail, home.repo.to_string_lossy());
        assert_eq!(
            p.why.as_deref(),
            Some("Waiting for you to trust this folder")
        );
        assert_eq!(v.untrusted, None, "its dialog says it now");
        assert!(d.waits_on_dialog(s.id));

        let item = eventually("its item opens", async || items(&d, s.id).await.pop()).await;
        assert_eq!(
            item.text,
            format!(
                "auth-fix is waiting for you to trust {}",
                home.repo.display()
            )
        );
        assert_eq!(item.session, Some(s.id));
        assert!(crate::needs_you::blocks(&item));

        // Nothing of Desk's, its boss's or an agent's reaches the dialog.
        refused(d.interrupt(s.id, None));
        refused(d.interrupt(s.id, Some(By::manager(BOSS, "Sarah", "Stuck?"))));
        refused(d.type_prompt(s.id, "carry on", None));
        refused(
            d.restart(s.id, None, By::manager(BOSS, "Sarah", "Stuck?"))
                .await,
        );
        assert!(d
            .clear_dialog(s.id, p.id, By::manager(BOSS, "Sarah", "Stuck?"))
            .is_err());
        assert!(d.line_draft(s.id, "1").is_err());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(home.typed(), "", "no key was sent");
        assert_eq!(d.view(s.id).unwrap().state, SessionState::Blocked);

        std::fs::write(home.home.join("answered"), "").unwrap();
        let back = eventually("it goes back to starting", async || {
            d.view(s.id).ok().filter(|v| v.pending.is_none())
        })
        .await;
        assert_eq!(back.state, SessionState::Starting);
        assert!(!d.waits_on_dialog(s.id));
        eventually("its item settles", async || {
            items(&d, s.id).await.is_empty().then_some(())
        })
        .await;
        assert!(d
            .0
            .store
            .item_ever_keyed(BOSS, &dialog_key(s.id))
            .await
            .unwrap());
        assert_eq!(
            home.config()["projects"]
                .get(home.repo.to_string_lossy().as_ref())
                .and_then(|p| p.get("hasTrustDialogAccepted")),
            None,
            "Desk never writes the person's answer"
        );
    })
    .await;
}

#[tokio::test]
async fn its_item_is_in_the_persons_list_while_it_shows_whoever_settles_it_and_with_no_boss() {
    with_test_pool(build_pool, |pool| async move {
        let home = Home::new();
        let d = home.bossless(pool, home.cli()).await;
        let s = new_session(&d, &home.repo).await;
        waiting(&d, s.id).await;
        let mine = crate::rooms::DESK;
        let item = eventually("its item opens", async || {
            items_of(&d, mine, s.id).await.pop()
        })
        .await;
        assert!(crate::needs_you::blocks(&item));

        d.0.store
            .item_close(item.id, ClosedBy::Person, "Done.")
            .await
            .unwrap();
        let again = eventually("it opens again", async || {
            items_of(&d, mine, s.id).await.pop()
        })
        .await;
        assert_ne!(again.id, item.id);

        std::fs::write(home.home.join("answered"), "").unwrap();
        eventually("its item settles", async || {
            items_of(&d, mine, s.id).await.is_empty().then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn started_under_its_dialog_it_is_idle_once_the_dialog_is_gone() {
    with_test_pool(build_pool, |pool| async move {
        let home = Home::new();
        let d = home.desk(pool, home.cli()).await;
        let s = new_session(&d, &home.repo).await;
        waiting(&d, s.id).await;

        post(
            &d,
            s.id,
            json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()}),
        )
        .await;
        assert_eq!(d.view(s.id).unwrap().state, SessionState::Blocked);

        std::fs::write(home.home.join("answered"), "").unwrap();
        let back = eventually("it goes back", async || {
            d.view(s.id).ok().filter(|v| v.pending.is_none())
        })
        .await;
        assert_eq!(back.state, SessionState::Idle);
    })
    .await;
}

#[tokio::test]
async fn taken_back_at_its_dialog_it_is_starting_again_once_the_dialog_is_gone() {
    with_test_pool(build_pool, |pool| async move {
        let home = Home::new();
        let d = home.desk(pool, home.cli()).await;
        let s = new_session(&d, &home.repo).await;
        waiting(&d, s.id).await;
        // As Desk takes it back from its holder: what it waits on kept, and
        // blocked, but not the state before it.
        d.change(s.id, |_, l| {
            if let Some(l) = l {
                l.after_dialog = None;
            }
        });

        std::fs::write(home.home.join("answered"), "").unwrap();
        let back = eventually("it goes back", async || {
            d.view(s.id).ok().filter(|v| v.pending.is_none())
        })
        .await;
        assert_eq!(back.state, SessionState::Starting);
    })
    .await;
}

#[tokio::test]
async fn a_session_that_ends_at_its_dialog_settles_its_item() {
    with_test_pool(build_pool, |pool| async move {
        let home = Home::new();
        let d = home.desk(pool, home.cli()).await;
        let s = new_session(&d, &home.repo).await;
        waiting(&d, s.id).await;
        eventually("its item opens", async || items(&d, s.id).await.pop()).await;

        std::fs::write(home.home.join("refused"), "").unwrap();
        eventually("its item settles", async || {
            items(&d, s.id).await.is_empty().then_some(())
        })
        .await;
        assert!(!d.waits_on_dialog(s.id));
    })
    .await;
}

#[tokio::test]
async fn a_start_in_a_folder_its_cli_does_not_trust_says_so_until_it_has_started() {
    with_test_pool(build_pool, |pool| async move {
        let home = Home::new();
        let d = home.desk(pool, fake_cli(&home.home)).await;
        let s = new_session(&d, &home.repo).await;
        let words = format!(
            "Claude Code doesn't trust {} yet: you'll approve it in its terminal as it starts.",
            home.repo.display()
        );
        assert_eq!(
            d.view(s.id).unwrap().untrusted.as_deref(),
            Some(words.as_str())
        );

        post(
            &d,
            s.id,
            json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()}),
        )
        .await;
        assert_eq!(d.view(s.id).unwrap().untrusted, None);

        let trusted = home.home.join("dev/projects/trusted/app");
        std::fs::create_dir_all(&trusted).unwrap();
        let mut config = home.config();
        config["projects"] = json!({
            home.home.join("dev/projects/trusted").to_string_lossy(): {
                "hasTrustDialogAccepted": true
            }
        });
        std::fs::write(home.home.join(".claude.json"), config.to_string()).unwrap();
        let t = new_session(&d, &trusted).await;
        assert_eq!(d.view(t.id).unwrap().untrusted, None);
    })
    .await;
}
