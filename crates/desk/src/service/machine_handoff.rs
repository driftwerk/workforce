//! Handing work to and from the person's machines (DW-857).
//!
//! The person's own computer keeps the sidebar's groups and every brief:
//!
//! - **To a machine**: this computer checks the handoff as any other, writes
//!   its brief, keeps it for a session id it chooses, and places
//!   `session:<machine>/<id>` in the source's group. Desk then starts that
//!   session on the machine as New session does, with that id
//!   ([`MachineStart`]), and says whether it started
//!   ([`Desk::handoff_started`]): only then is the work handed on. The
//!   session's `brief` is carried here and answered from what was kept.
//! - **From a machine**: what this computer remembers of the machine's
//!   session ([`crate::memory::carried`]) is its brief, read as one of its
//!   group reads it, and the session that continues the work starts here.
//!
//! A machine is one OS account: work never goes to one that runs another
//! group's sessions, and a machine's session's work is never handed on
//! from one that does (the rules memory follows, [`Desk::machine_group`]).

use std::time::{Duration, Instant};

use chrono::Utc;
use serde::Serialize;
use uuid::Uuid;

use super::handoff::{
    handed_over, named, nonce, refusal_said, Checked, HandedOff, HandoffPreview, Source,
};
use super::{Desk, DeskError};
use crate::crew::{By, Kind};
use crate::engine::{self, Engine};
use crate::handoff::{self as rules, After, Ask, Content, Facts, Link, Place};
use crate::lineage_store::LineageWrite;
use crate::memory::brief::{self, Included};
use crate::model::NewSession;
use crate::runs_on::RunsOn;

/// How long a handoff to a machine waits for Desk to say its session
/// started.
const STARTS_WITHIN: Duration = Duration::from_secs(10 * 60);
/// The longest folder a handoff names.
const MOST_FOLDER: usize = 4096;
/// The longest goal a machine's session's handoff carries.
const MOST_GOAL: usize = 4000;

/// A handoff to a machine kept until Desk says whether its session started.
pub(super) struct ToMachine {
    from: Uuid,
    machine: String,
    link: Link,
    after: After,
    by: By,
    /// Its place in the sidebar, while it has one.
    group: Option<String>,
    at: Instant,
}

/// What Desk starts on the machine: New session's own request, with the id
/// its brief is kept for.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineStart {
    pub id: Uuid,
    pub engine: Engine,
    pub name: String,
    pub cwd: String,
    pub goal: String,
    /// Its first prompt: read the brief.
    pub prompt: String,
    pub model: Option<String>,
    /// The sidebar group it is placed in here.
    pub group: Option<String>,
}

/// A handoff to a machine, kept: what Desk starts there, and what the
/// person reads of it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineHandoff {
    pub machine: String,
    pub start: MachineStart,
    pub included: Included,
    pub said: String,
    pub egress: String,
}

/// Whether `name` can be a machine's, as Desk names them.
pub(crate) fn machine_named(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name.len() <= 100
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `folder` as a handoff may name it: said, and of a sane length.
fn folder_of(folder: Option<&str>, place: &str) -> Result<String, DeskError> {
    match folder.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) if f.len() <= MOST_FOLDER && !f.contains('\0') => Ok(f.to_string()),
        _ => Err(DeskError::Invalid(format!(
            "Say which folder on {place} it runs in."
        ))),
    }
}

/// A machine's session's handoff, checked.
struct FromMachine {
    src: Source,
    target: Engine,
    facts: Facts,
    content: Content,
}

impl Desk {
    /// Whether a handoff to `machine` may be asked as `ask` asks it.
    pub(super) fn to_machine_asked(&self, machine: &str, ask: &Ask) -> Result<(), DeskError> {
        if !machine_named(machine) {
            return Err(DeskError::Invalid(format!(
                "there's no machine called {machine:?}"
            )));
        }
        if ask.back {
            return Err(DeskError::Conflict(format!(
                "Work handed back goes to the session it came from; continue on {machine} in a new session instead."
            )));
        }
        if ask.account.is_some() {
            return Err(DeskError::Invalid(format!(
                "A session on {machine} runs on that machine's own sign-in."
            )));
        }
        if ask.place != Place::SameFolder {
            return Err(DeskError::Invalid(format!(
                "A session on {machine} runs in the folder chosen there."
            )));
        }
        Ok(())
    }

    /// Hands `id`'s work on to a session on `ask.machine`, as `by`: its
    /// brief kept here for the session Desk starts there
    /// ([`MachineHandoff::start`]), which [`Self::handoff_started`] then
    /// hands the work to.
    pub async fn handoff_to_machine(
        &self,
        id: Uuid,
        ask: &Ask,
        by: By,
    ) -> Result<MachineHandoff, DeskError> {
        let Some(machine) = ask.machine.clone() else {
            return Err(DeskError::Invalid(
                "Say which machine it continues on.".into(),
            ));
        };
        self.to_machine_asked(&machine, ask)?;
        let folder = folder_of(ask.folder.as_deref(), &machine)?;
        let _one = self.0.handoff.write.lock().await;
        let c: Checked = self.handoff_checked(id, ask).await?;
        let group = c.facts.source_group.clone();
        let egress = rules::egress(c.target);
        if self.asks_each_time(group.as_deref()).await? && !c.ask.egress_confirmed {
            return Err(DeskError::Conflict(format!(
                "{egress} This group asks before each handoff: confirm it to go on."
            )));
        }
        let notes_pending = match c.content {
            Content::Brief => self.notes_unwritten(id, group.as_deref()).await?,
            Content::GoalOnly => false,
        };
        let (b, _) = self
            .write_brief(
                &self.source_of(&c.r).await,
                group.as_deref(),
                c.target,
                c.content,
                Place::SameFolder,
                None,
                notes_pending,
                &nonce(),
            )
            .await?;
        let tools = self.has_tools(c.target);
        let link = Link {
            work: self.lineage().work_of(id),
            from: id,
            at: Utc::now(),
            engine: c.target,
            group: group.clone(),
            included: b.included,
        };
        let to = Uuid::new_v4();
        // Read again just before it is kept: a move made meanwhile never
        // takes a brief across groups.
        self.still_in_group(&c, &[id])?;
        self.machine_takes(&machine, group.as_deref())?;
        self.0
            .store
            .put_lineage(&LineageWrite {
                session: to,
                link: &link,
                account: None,
                brief: Some(&b.text),
                included: &link.included,
            })
            .await?;
        // In its group before it runs: its first `brief` is read there.
        if let Some(g) = &group {
            let item = format!("session:{machine}/{to}");
            if let Err(e) = self.change_layout(|l| l.put(&item, g, None)).await {
                self.unkept(to, &machine, None).await;
                return Err(e);
            }
        }
        {
            let mut waiting = self.0.handoff.to_machines.lock();
            waiting.retain(|_, w| w.at.elapsed() < STARTS_WITHIN);
            waiting.insert(
                to,
                ToMachine {
                    from: id,
                    machine: machine.clone(),
                    link,
                    after: c.ask.source.unwrap_or(After::Keep),
                    by,
                    group: group.clone(),
                    at: Instant::now(),
                },
            );
        }
        tracing::info!(session = %id, to = %to, machine, "a handoff's brief was kept for a session on a machine");
        Ok(MachineHandoff {
            start: MachineStart {
                id: to,
                engine: c.target,
                name: c.r.name.clone(),
                cwd: folder,
                goal: c.r.goal.clone(),
                prompt: brief::short_prompt(c.r.engine, named(&c.r), false, tools),
                model: c.r.model.clone().filter(|_| c.target == c.r.engine),
                group,
            },
            machine,
            said: handed_over(&b.included, tools),
            included: b.included,
            egress,
        })
    }

    /// What was kept for a session on `machine` that never started.
    async fn unkept(&self, to: Uuid, machine: &str, group: Option<&str>) {
        if let Err(e) = self.0.store.restore_lineage(to, None).await {
            tracing::warn!(session = %to, error = format!("{e:#}"), "a handoff to a machine that didn't start keeps its brief until it is forgotten");
        }
        if group.is_some() {
            let item = format!("session:{machine}/{to}");
            if let Err(e) = self.change_layout(|l| l.remove(&item)).await {
                tracing::warn!(session = %to, error = %e, "a handoff to a machine that didn't start keeps its place in the sidebar");
            }
        }
    }

    /// Desk says whether the session `to`, kept for `from`'s handoff to a
    /// machine, `started` there: then the work is handed on to it, and
    /// what becomes of `from` is done; else what was kept for it goes.
    /// What the person should know.
    pub async fn handoff_started(
        &self,
        from: Uuid,
        to: Uuid,
        started: bool,
    ) -> Result<Vec<String>, DeskError> {
        let w = {
            let mut waiting = self.0.handoff.to_machines.lock();
            match waiting.get(&to) {
                Some(w) if w.from == from => waiting.remove(&to),
                _ => None,
            }
        };
        let Some(w) = w else {
            return Err(DeskError::NotFound);
        };
        if !started {
            self.unkept(to, &w.machine, w.group.as_deref()).await;
            return Ok(Vec::new());
        }
        if let Err(e) = self.0.store.hand_on(from, Some(to), None).await {
            tracing::warn!(session = %from, error = format!("{e:#}"), "couldn't keep where a session's work continues");
        }
        let engine = w.link.engine;
        self.0.handoff.lineage.lock().hand_on(from, to, w.link);
        if let Ok(source) = self.view(from) {
            self.note(w.by.event(
                Kind::HandedOff,
                Some(crate::crew::Party::session(&source)),
                format!(
                    "handed {} on to a session on {} ({})",
                    source.label(),
                    w.machine,
                    engine.title()
                ),
            ));
        }
        Ok(self
            .source_after(from, w.after, &w.by)
            .into_iter()
            .collect())
    }

    /// The session `id` on `machine`, as a handoff of its work reads it:
    /// what this computer remembers of it, in the group the sidebar
    /// places it in.
    async fn machine_handoff_checked(
        &self,
        machine: &str,
        id: Uuid,
        ask: &Ask,
    ) -> Result<FromMachine, DeskError> {
        if self.0.opts.memory.machine {
            return Err(DeskError::Conflict(crate::memory::MACHINE_HANDOFF.into()));
        }
        if !machine_named(machine) {
            return Err(DeskError::Invalid(format!(
                "there's no machine called {machine:?}"
            )));
        }
        if ask.back || ask.machine.is_some() {
            return Err(DeskError::Conflict(format!(
                "A session on {machine} continues on this computer in a new session."
            )));
        }
        let target = ask
            .engine
            .ok_or_else(|| DeskError::Invalid("Say which engine to continue in.".into()))?;
        let group = self
            .machine_group(machine, id)
            .await
            .map_err(DeskError::Conflict)?;
        let kept = self.0.store.machine_source(id).await?;
        let (name, engine, cwd, project) = match kept {
            Some(k) => k,
            None if ask.goal_only => (
                format!("a session on {machine}"),
                Engine::Claude,
                String::new(),
                String::new(),
            ),
            None => {
                return Err(DeskError::Conflict(format!(
                    "Desk remembers nothing this session on {machine} said yet, so it has nothing to hand over. Start it here with only the goal instead."
                )))
            }
        };
        let (signed_in, no_room) = self.handoff_sign_in(target, ask.account, RunsOn::default());
        let facts = Facts {
            machine: false,
            source_engine: engine,
            hub_internal: false,
            memory_on: true,
            record: matches!(engine, Engine::Claude | Engine::Codex),
            redactor: self.0.ledger.redactor.is_some(),
            source_group: group.clone(),
            handed_to: self.lineage().continues_in(id, |s| self.is_open(s)),
            target,
            target_group: group,
            signed_in,
            back: None,
            in_terminal: false,
        };
        // It keeps running on its machine: only Desk there stops it.
        let ask = Ask {
            source: Some(After::Keep),
            ..ask.clone()
        };
        let content = rules::check(&facts, &ask).map_err(|why| refusal_said(why, no_room))?;
        let goal: String = ask
            .goal
            .as_deref()
            .unwrap_or_default()
            .trim()
            .chars()
            .take(MOST_GOAL)
            .collect();
        Ok(FromMachine {
            src: Source {
                id,
                engine,
                name,
                cwd,
                goal,
                project,
            },
            target,
            facts,
            content,
        })
    }

    /// What a handoff of the session `id` on `machine` to this computer
    /// would give.
    pub async fn machine_handoff_preview(
        &self,
        machine: &str,
        id: Uuid,
        ask: &Ask,
    ) -> Result<HandoffPreview, DeskError> {
        let c = self.machine_handoff_checked(machine, id, ask).await?;
        let group = c.facts.source_group.as_deref();
        let (b, budget) = self
            .write_brief(
                &c.src,
                group,
                c.target,
                c.content,
                Place::SameFolder,
                None,
                false,
                &nonce(),
            )
            .await?;
        let search = self.has_tools(c.target);
        Ok(HandoffPreview {
            engine: c.target,
            content: c.content,
            gets: format!("{} gets: {}.", c.target.title(), brief::holds(&b.included)),
            leaves_out: brief::leaves_out(&b.included),
            tokens: b.included.tokens,
            budget,
            vendor: engine::vendor_of(c.target),
            egress: rules::egress(c.target),
            ask: self.asks_each_time(group).await?,
            search,
            only_brief: (!search).then_some("Only the brief goes across."),
            notes_pending: false,
            back: None,
            // Which model it ran on there isn't known here.
            may_charge: self.start_may_charge(c.target, ask.account, None),
            lineage: self.session_lineage(id).await,
            included: b.included,
            brief: b.text,
        })
    }

    /// Whether the person is warned now of a charge before a machine's work
    /// continues on this computer as `ask` asks.
    pub(crate) async fn machine_handoff_warned(&self, ask: &Ask) -> bool {
        let Some(engine) = ask.engine else {
            return false;
        };
        let words = By::you().in_desks_words();
        self.own_read_first(Some(&words), engine, ask.account.flatten())
            .await;
        self.start_may_charge(engine, ask.account, None).is_some()
    }

    /// Hands the work of the session `id` on `machine` on to a new session
    /// on this computer, in `ask.folder`, as `by`. The machine's session
    /// keeps running there.
    pub async fn handoff_from_machine(
        &self,
        machine: &str,
        id: Uuid,
        ask: &Ask,
        by: By,
    ) -> Result<HandedOff, DeskError> {
        let folder = folder_of(ask.folder.as_deref(), "this computer")?;
        // As its start asks, with the brief for its first words.
        let by = by.agreeing(ask.may_cost);
        let words = by.clone().in_desks_words();
        let engine = ask.engine.unwrap_or(Engine::Claude);
        self.own_read_first(Some(&words), engine, ask.account.flatten())
            .await;
        let _one = self.0.handoff.write.lock().await;
        let c = self.machine_handoff_checked(machine, id, ask).await?;
        // Before its brief is written.
        self.only_the_person_starts_on_held(Some(&by), c.target, ask.account, None)?;
        let group = c.facts.source_group.clone();
        let egress = rules::egress(c.target);
        if self.asks_each_time(group.as_deref()).await? && !ask.egress_confirmed {
            return Err(DeskError::Conflict(format!(
                "{egress} This group asks before each handoff: confirm it to go on."
            )));
        }
        let (b, _) = self
            .write_brief(
                &c.src,
                group.as_deref(),
                c.target,
                c.content,
                Place::SameFolder,
                None,
                false,
                &nonce(),
            )
            .await?;
        let tools = self.has_tools(c.target);
        let link = Link {
            work: self.lineage().work_of(id),
            from: id,
            at: Utc::now(),
            engine: c.target,
            group: group.clone(),
            included: b.included,
        };
        let to = Uuid::new_v4();
        let account = self.account_for(c.target, ask.account, RunsOn::default())?;
        // Read again just before it is kept.
        if self
            .machine_group(machine, id)
            .await
            .map_err(DeskError::Conflict)?
            != group
        {
            return Err(DeskError::Conflict(rules::Refusal::CrossGroup.to_string()));
        }
        self.0
            .store
            .put_lineage(&LineageWrite {
                session: to,
                link: &link,
                account,
                brief: Some(&b.text),
                included: &link.included,
            })
            .await?;
        let new = NewSession {
            fresh_worktree: false,
            worktree_beside: false,
            engine: c.target,
            view: None,
            name: c.src.name.clone(),
            cwd: folder,
            goal: c.src.goal.clone(),
            worktree: None,
            prompt: Some(brief::short_prompt(c.src.engine, &c.src.name, false, tools)),
            approvals: None,
            approve_for_me: false,
            fast: false,
            model: None,
            account: ask.account,
            env: Default::default(),
            group: group.clone(),
            review_of: None,
        };
        let view = match self
            .start_session(new, Some(to), None, Some(words), true, false)
            .await
        {
            Ok(view) => view,
            Err(e) => {
                if let Err(undo) = self.0.store.restore_lineage(to, None).await {
                    tracing::warn!(session = %to, error = format!("{undo:#}"), "a handoff that didn't start keeps its brief until it is forgotten");
                }
                return Err(e);
            }
        };
        if let Err(e) = self.0.store.hand_on(id, Some(to), None).await {
            tracing::warn!(session = %id, error = format!("{e:#}"), "couldn't keep where a session's work continues");
        }
        self.0.handoff.lineage.lock().hand_on(id, to, link);
        self.note(by.event(
            Kind::HandedOff,
            Some(crate::crew::Party::session(&view)),
            format!(
                "handed {} on {machine} on to {} ({})",
                c.src.name,
                view.label(),
                c.target.title()
            ),
        ));
        if !tools {
            self.paste_brief(to, b.text.clone(), &by);
        }
        Ok(HandedOff {
            session: self.view(to)?,
            said: handed_over(&b.included, tools),
            included: b.included,
            egress,
            notes: vec![format!(
                "{} keeps running on {machine}: stop it there when you're done with it.",
                c.src.name
            )],
        })
    }
}
