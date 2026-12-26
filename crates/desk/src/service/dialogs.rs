//! Claude Code's own dialogs before a session starts ([`crate::dialog`]),
//! its "Trust this folder?" first: looked for on its screen from its launch
//! until its first turn. While one shows, the session waits on the person
//! (blocked, its status saying on what), their Needs you list holds it and
//! Desk notifies them at once; nothing of Desk's, its bosses' or its
//! agents' presses a key in it, nor nudges or restarts it, and Desk never
//! writes the answer for them. Once it is gone the session goes back to
//! where it was and its item settles.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{Desk, DeskError, Inner, Live};
use crate::crew::{By, PartyKind};
use crate::dialog::{self, Dialog};
use crate::first_run;
use crate::model::{Engine, PendingApproval, SessionState, SessionView, DIALOG_TOOL, TRUST_TOOL};
use crate::open_item::{dialog_key, ClosedBy, NewItem, OpenKind, SETTLED_WHY};
use crate::pty::Pty;

/// How often a starting session's screen is looked at.
const DIALOG_LOOK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 500 });

/// How long after its launch, or its last dialog, a session showing none is
/// looked at for one.
const DIALOG_WATCH: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 120 });

/// How many looks in a row must miss a dialog for it to be gone: one may
/// fall between a redraw's erasing and its rows.
const GONE_AFTER: u8 = 2;

/// How many looks apart a dialog still showing is put in the person's
/// list again: settled there while it shows, it opens again.
const ITEM_AGAIN: u32 = 20;

/// Why nothing but the person answers, clears, nudges or restarts a session
/// while its CLI's own dialog shows.
pub const DIALOG_REFUSED: &str =
    "It's waiting on its terminal's own dialog, which only the person answers, there.";

/// Why an item of a session's dialog settled when the session ended first.
const ENDED_WHY: &str = "The session ended.";

/// Where a session's look for its CLI's dialogs stands.
enum Watch {
    /// Its process is gone, or another runs in its place.
    Ended,
    /// Its first turn began: what its screen shows now is its work.
    Begun,
    On,
}

/// What `dialog` makes its session wait on, the session being in `cwd`.
fn waiting_on(dialog: &Dialog, cwd: &str, since: DateTime<Utc>) -> PendingApproval {
    let (tool, detail) = match dialog.trust {
        true => (TRUST_TOOL, dialog.folder.as_deref().unwrap_or(cwd)),
        false => (DIALOG_TOOL, dialog.question.as_str()),
    };
    PendingApproval {
        id: Uuid::new_v4(),
        tool: tool.into(),
        detail: detail.into(),
        since,
        answerable: false,
        choices: Vec::new(),
        why: Some(dialog.status().into()),
        options: None,
        request: None,
        permission: false,
        call: None,
        agent: None,
        cli_session: None,
    }
}

/// What a session starting in `cwd`, which its CLI doesn't trust yet, says.
pub(super) fn untrusted_words(cwd: &str) -> String {
    format!("Claude Code doesn't trust {cwd} yet: you'll approve it in its terminal as it starts.")
}

/// Refused while `l` waits on its CLI's own dialog: no key Desk sends
/// reaches one, whoever asks.
pub(super) fn keys_refused(l: &Live) -> Result<(), DeskError> {
    match l.pending.as_ref().is_some_and(PendingApproval::cli_dialog) {
        true => Err(DeskError::Conflict(DIALOG_REFUSED.into())),
        false => Ok(()),
    }
}

/// Whether a session waiting on `pending` may wait on its CLI's dialog
/// instead: it waits on nothing else.
fn free(pending: Option<&PendingApproval>) -> bool {
    pending.is_none_or(PendingApproval::cli_dialog)
}

/// Whether Claude Code, as configured in `env`, doesn't trust `cwd` yet:
/// its config read only, after Desk settled what it may of its first run.
/// Unknown (no config, unreadable) is not said.
pub(super) async fn untrusted(cwd: &Path, env: &BTreeMap<String, String>) -> bool {
    let Some(config) = first_run::claude_config(env) else {
        return false;
    };
    let folder = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || first_run::claude_trusts(&config, &folder) == Some(false))
        .await
        .unwrap_or(false)
}

impl Desk {
    /// Looks at session `id`'s screen, `pty`, for its CLI's own dialogs,
    /// from its launch until its first turn begins, or until a while has
    /// passed showing none; to the end of any that shows. Held at one as
    /// Desk took it back (what it waits on kept), it is from the first
    /// look. Holds Desk weakly, so Desk ends as it would without it.
    pub(super) async fn watch_dialogs(desk: Weak<Inner>, id: Uuid, pty: Weak<Pty>) {
        let mut until = tokio::time::Instant::now() + DIALOG_WATCH;
        let mut held = desk.upgrade().is_some_and(|d| Desk(d).waits_on_dialog(id));
        let mut showing: Option<Dialog> = None;
        let mut missed = 0;
        let mut looks = 0;
        loop {
            tokio::time::sleep(DIALOG_LOOK).await;
            let Some(desk) = desk.upgrade().map(Desk) else {
                return;
            };
            let now = {
                let Some(pty) = pty.upgrade() else {
                    return desk.dialog_ended(id, held).await;
                };
                match desk.watch_of(id, &pty) {
                    Watch::Ended => return desk.dialog_ended(id, held).await,
                    Watch::Begun if !held => return,
                    Watch::Begun | Watch::On => dialog::shown(&pty.visible()),
                }
            };
            match now {
                Some(d) => {
                    looks += 1;
                    if !held || showing.as_ref() != Some(&d) {
                        desk.dialog_shown(id, &d).await;
                    } else if looks % ITEM_AGAIN == 0 {
                        desk.dialog_again(id, &d).await;
                    }
                    (held, showing, missed) = (true, Some(d), 0);
                }
                None if held => {
                    missed += 1;
                    if missed >= GONE_AFTER {
                        desk.dialog_gone(id).await;
                        (held, showing, missed) = (false, None, 0);
                        until = tokio::time::Instant::now() + DIALOG_WATCH;
                    }
                }
                None if tokio::time::Instant::now() >= until => return,
                None => {}
            }
        }
    }

    /// Watches the dialogs of the Claude Code sessions Desk took back from
    /// its holder, `taken`, once what each waited on is shown again: those
    /// still starting, and those held at one.
    pub(super) fn watch_taken_dialogs(&self, taken: Vec<(Uuid, Weak<Pty>)>) {
        for (id, pty) in taken {
            let starting = self
                .record(id)
                .is_ok_and(|r| r.state == SessionState::Starting);
            if starting || self.waits_on_dialog(id) {
                tokio::spawn(Desk::watch_dialogs(Arc::downgrade(&self.0), id, pty));
            }
        }
    }

    fn watch_of(&self, id: Uuid, pty: &Arc<Pty>) -> Watch {
        let st = self.0.state.lock();
        match (st.live.get(&id), st.records.get(&id)) {
            (Some(l), Some(r)) if Arc::ptr_eq(&l.pty, pty) => {
                let begun = l.ends > 0
                    || matches!(
                        r.state,
                        SessionState::Working | SessionState::Asking | SessionState::Done
                    )
                    || l.pending.as_ref().is_some_and(|p| !p.cli_dialog());
                match begun {
                    true => Watch::Begun,
                    false => Watch::On,
                }
            }
            _ => Watch::Ended,
        }
    }

    /// `id`'s CLI shows `dialog`: it waits on the person, blocked, unless
    /// it already waits on something else. Their Needs you list holds it
    /// before the session says it waits, so what the change wakes finds it.
    async fn dialog_shown(&self, id: Uuid, dialog: &Dialog) {
        let Some(view) = self.view(id).ok().filter(|v| free(v.pending.as_ref())) else {
            return;
        };
        tracing::info!(session = %id, trust = dialog.trust, "a session waits on its CLI's own dialog; the person is told");
        self.dialog_item(&view, dialog).await;
        self.change(id, |r, l| {
            let Some(l) = l.filter(|l| free(l.pending.as_ref())) else {
                return;
            };
            // Blocked already only when taken back at its dialog: it was
            // starting.
            l.after_dialog.get_or_insert(match r.state {
                SessionState::Blocked => SessionState::Starting,
                state => state,
            });
            l.pending = Some(waiting_on(dialog, &r.cwd, Utc::now()));
            r.state = SessionState::Blocked;
            r.asked = None;
        });
    }

    /// `id` still waits on `dialog`: its item stays in the person's list,
    /// whoever settled it.
    async fn dialog_again(&self, id: Uuid, dialog: &Dialog) {
        if let Some(view) = self.view(id).ok().filter(|_| self.waits_on_dialog(id)) {
            self.dialog_item(&view, dialog).await;
        }
    }

    /// Puts `view`'s wait on `dialog` in the person's Needs you list, with
    /// the boss over it, or Desk's own where none is: it is theirs alone.
    /// Again while it shows, it is opened again if it was settled.
    async fn dialog_item(&self, view: &SessionView, dialog: &Dialog) {
        let boss = self
            .boss_of_session(view.id)
            .unwrap_or_else(|| crate::rooms::DESK.into());
        let said = dialog.said(view.label(), &view.cwd);
        let mut item = NewItem::ask(&boss, OpenKind::Todo, Some(view.id), &said);
        item.dedupe_key = dialog_key(view.id);
        item.holding_up = Some(format!(
            "{} can't start until you answer it in its terminal.",
            view.label()
        ));
        if let Err(e) = self.0.store.item_open(&item).await {
            tracing::warn!(session = %view.id, error = %e, "couldn't put a session's dialog in the person's Needs you list");
        }
    }

    /// `id`'s CLI no longer shows its dialog: the person answered it. Its
    /// item settles before it goes back to the state it was in, so what the
    /// change wakes finds it gone.
    async fn dialog_gone(&self, id: Uuid) {
        self.dialog_settled(id, ClosedBy::Person, SETTLED_WHY).await;
        self.change(id, |r, l| {
            let Some(l) = l else {
                return;
            };
            let after = l.after_dialog.take();
            if !l.pending.as_ref().is_some_and(PendingApproval::cli_dialog) {
                return;
            }
            l.pending = None;
            if r.state == SessionState::Blocked {
                r.state = after.unwrap_or(SessionState::Starting);
            }
        });
    }

    /// `id`'s process ended, or another took its place: an item of a dialog
    /// it showed settles.
    async fn dialog_ended(&self, id: Uuid, showed: bool) {
        if showed {
            self.dialog_settled(id, ClosedBy::Session, ENDED_WHY).await;
        }
    }

    async fn dialog_settled(&self, id: Uuid, by: ClosedBy, why: &str) {
        if let Err(e) = self
            .0
            .store
            .item_close_of_key(&dialog_key(id), by, why)
            .await
        {
            tracing::warn!(session = %id, error = %e, "couldn't settle a session's dialog in the person's Needs you list");
        }
    }

    /// Whether Claude Code, as Desk starts it, doesn't trust `folder` yet:
    /// what New session says before a session starts there. Read only.
    pub async fn claude_untrusted(&self, folder: &Path) -> bool {
        let env = self.with_added(&self.0.state.lock().session_env.clone());
        untrusted(folder, &env).await
    }

    /// Refused while `id`'s CLI shows its own dialog, even one not seen yet
    /// as it starts: no key Desk sends reaches one, whoever asks.
    pub(super) fn keys_reach(&self, id: Uuid) -> Result<(), DeskError> {
        let (pty, starting) = {
            let st = self.0.state.lock();
            let Some(live) = st.live.get(&id) else {
                return Ok(());
            };
            keys_refused(live)?;
            let starting = st
                .records
                .get(&id)
                .is_some_and(|r| r.engine == Engine::Claude && r.state == SessionState::Starting);
            (Arc::clone(&live.pty), starting)
        };
        match starting && dialog::shown(&pty.visible()).is_some() {
            true => Err(DeskError::Conflict(DIALOG_REFUSED.into())),
            false => Ok(()),
        }
    }

    /// Refused while `id` waits on its CLI's own dialog, for anyone but the
    /// person (`by`, none being the person at Desk).
    pub(super) fn dialog_holds(&self, id: Uuid, by: Option<&By>) -> Result<(), DeskError> {
        let person = by.is_none_or(|b| b.party.kind == PartyKind::You);
        match person || !self.waits_on_dialog(id) {
            true => Ok(()),
            false => Err(DeskError::Conflict(DIALOG_REFUSED.into())),
        }
    }

    /// Whether `id` waits on its CLI's own dialog now.
    pub fn waits_on_dialog(&self, id: Uuid) -> bool {
        self.0
            .state
            .lock()
            .live
            .get(&id)
            .and_then(|l| l.pending.as_ref())
            .is_some_and(PendingApproval::cli_dialog)
    }
}
