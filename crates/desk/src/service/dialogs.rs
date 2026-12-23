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
use crate::model::{PendingApproval, SessionState, SessionView, DIALOG_TOOL, TRUST_TOOL};
use crate::open_item::{dialog_key, ClosedBy, NewItem, OpenKind, SETTLED_WHY};
use crate::pty::Pty;

/// How often a starting session's screen is looked at.
const DIALOG_LOOK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 500 });

/// How long after its launch, or its last dialog, a session showing none is
/// looked at for one.
const DIALOG_WATCH: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 120 });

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
    /// passed showing none; to the end of any that shows. Holds Desk
    /// weakly, so Desk ends as it would without it.
    pub(super) async fn watch_dialogs(desk: Weak<Inner>, id: Uuid, pty: Weak<Pty>) {
        let mut until = tokio::time::Instant::now() + DIALOG_WATCH;
        let mut showing: Option<Dialog> = None;
        loop {
            tokio::time::sleep(DIALOG_LOOK).await;
            let Some(desk) = desk.upgrade().map(Desk) else {
                return;
            };
            let now = {
                let Some(pty) = pty.upgrade() else {
                    return desk.dialog_ended(id, showing.is_some()).await;
                };
                match desk.watch_of(id, &pty) {
                    Watch::Ended => return desk.dialog_ended(id, showing.is_some()).await,
                    Watch::Begun if showing.is_none() => return,
                    Watch::Begun | Watch::On => dialog::shown(&pty.visible()),
                }
            };
            match (showing.take(), now) {
                (None, None) if tokio::time::Instant::now() >= until => return,
                (None, None) => {}
                (Some(_), None) => {
                    desk.dialog_gone(id).await;
                    until = tokio::time::Instant::now() + DIALOG_WATCH;
                }
                (was, Some(d)) => {
                    if was.as_ref() != Some(&d) {
                        desk.dialog_shown(id, &d).await;
                    }
                    showing = Some(d);
                }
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
            l.after_dialog.get_or_insert(r.state);
            l.pending = Some(waiting_on(dialog, &r.cwd, Utc::now()));
            r.state = SessionState::Blocked;
            r.asked = None;
        });
    }

    /// Puts `view`'s wait on `dialog` in the person's Needs you list, with
    /// the boss over it.
    async fn dialog_item(&self, view: &SessionView, dialog: &Dialog) {
        let Some(boss) = self.boss_of_session(view.id) else {
            return;
        };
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

    /// `id`'s CLI no longer shows its dialog: the person answered it. It
    /// goes back to the state it was in, and its item settles.
    async fn dialog_gone(&self, id: Uuid) {
        self.change(id, |r, l| {
            let Some(l) = l else {
                return;
            };
            if l.pending.as_ref().is_some_and(PendingApproval::cli_dialog) {
                l.pending = None;
            }
            if let Some(after) = l.after_dialog.take() {
                if r.state == SessionState::Blocked && l.pending.is_none() {
                    r.state = after;
                }
            }
        });
        self.dialog_settled(id, ClosedBy::Person, SETTLED_WHY).await;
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
