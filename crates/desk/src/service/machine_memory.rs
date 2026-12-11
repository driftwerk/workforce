//! Desk memory for sessions on the person's machines
//! ([`crate::memory::carried`]).
//!
//! - **On a machine** a session's `recall`, `recall_read` and `brief` are
//!   carried to the person's own computer: its id, name and project from
//!   this hub's registry, never from the tool's input.
//! - **On the person's own computer** the call is answered as a session of
//!   its own in the same group, project and work is answered: its group is
//!   the one its Linear and Jira calls work in (the sidebar's for
//!   `session:<machine>/<id>`, else its tickets' boards'), and it reads as
//!   [`Reader::Session`] does.
//!
//! A machine is one OS account: what one session on it is given every
//! other can reach. So a machine whose sessions Desk places in groups
//! gives memory only to a session of the one group they are all in; one
//! with sessions of more than one group, or of a group the asking session
//! isn't in, gives none.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use super::{Desk, DeskError, Layout, UNGROUPED};
use crate::engine::Engine;
use crate::line::{self, Call};
use crate::memory::carried::{self, Asker, Carried, Kept, KeptAnswer, ToCarry};
use crate::memory::reach::Reader;
use crate::memory::record::Exchange;
use crate::memory::{harvestable, Redactor, Subject, Switches};
use crate::memory_carry_store::CarriedWrite;

/// `x`, carried from a machine that redacted it, redacted again with this
/// computer's patterns: what is kept here is hidden as this computer hides
/// it, whatever the machine's hub missed.
fn redacted_again(mut x: Exchange, r: &dyn Redactor) -> Exchange {
    let mut count = 0;
    let mut hide = |s: &mut String| {
        let t = r.stored(s.as_str());
        if t.count > 0 {
            count += t.count;
            let text = t.text.into_owned();
            *s = text;
        }
    };
    hide(&mut x.ask);
    hide(&mut x.answer);
    for step in &mut x.steps {
        hide(&mut step.tool);
        hide(&mut step.input);
        hide(&mut step.result);
    }
    for line in x.commands.iter_mut().chain(x.errors.iter_mut()) {
        hide(line);
    }
    x.files = std::mem::take(&mut x.files)
        .into_iter()
        .map(|mut f| {
            hide(&mut f);
            f
        })
        .collect();
    x.redacted = x.redacted.saturating_add(count);
    let flags: Vec<String> = r
        .flags(&x.ask)
        .into_iter()
        .chain(r.flags(&x.answer))
        .collect();
    x.flagged.extend(flags);
    x
}

/// What a session on a machine hears when its machine runs sessions of
/// another group too.
const MIXED: &str = "This machine runs sessions of more than one group, so Desk gives none of them its memory; keep each group's sessions on their own machine.";
const OTHER_GROUP: &str = "This machine runs another group's sessions, so Desk gives this one none of its memory; keep each group's sessions on their own machine, or put this session in that group.";

impl Desk {
    /// Installs where this machine's sessions' memory calls go.
    pub fn carried_with(&self, carried: Arc<dyn Carried>) {
        if self.0.carried.set(carried).is_err() {
            tracing::warn!("sessions' memory calls were given a home twice; the first stays");
        }
    }

    /// On a machine: line tool `tool` with `input`, for the session
    /// `caller`, carried to the person's own computer.
    pub(super) async fn memory_carried(
        &self,
        caller: Uuid,
        tool: &str,
        input: &Value,
    ) -> Result<Value, String> {
        let Some(home) = self.0.carried.get() else {
            return Err(match tool {
                "brief" => crate::memory::MACHINE_HANDOFF.into(),
                _ => crate::memory::MACHINE_RECALL.into(),
            });
        };
        let r = self
            .0
            .state
            .lock()
            .records
            .get(&caller)
            .cloned()
            .ok_or_else(|| "Desk doesn't know this session.".to_string())?;
        if self.0.opts.hub_internal.holds(std::path::Path::new(&r.cwd))
            || crate::ledger::agent_turn(&r.cwd, &r.name)
        {
            return Err("What Desk remembers of sessions isn't open to Desk's own runs.".into());
        }
        let asker = Asker {
            session: caller,
            name: self
                .view(caller)
                .map_or_else(|_| "a terminal".to_string(), |v| v.label().to_string()),
            project: self.project_of(&r).await,
        };
        let out = tokio::time::timeout(carried::WAIT, home.memory(&asker, tool, input))
            .await
            .unwrap_or_else(|_| Err(carried::no_answer()));
        tracing::info!(session = %caller, tool, ok = out.is_ok(), "a session's memory call was carried to the person's computer");
        out
    }

    /// On the person's own computer: line tool `tool` with `input`, for
    /// the session `id` on `machine` (as Desk names it), whose project
    /// there is `project`. Answered as a session here in the same group,
    /// project and work is, within [`carried::RUN_FOR`].
    pub async fn machine_memory(
        &self,
        machine: &str,
        id: Uuid,
        project: &str,
        tool: &str,
        input: &Value,
    ) -> Result<Value, String> {
        tokio::time::timeout(
            carried::RUN_FOR,
            self.machine_memory_now(machine, id, project, tool, input),
        )
        .await
        .unwrap_or_else(|_| Err(carried::no_answer()))
    }

    async fn machine_memory_now(
        &self,
        machine: &str,
        id: Uuid,
        project: &str,
        tool: &str,
        input: &Value,
    ) -> Result<Value, String> {
        // A machine's own hub keeps no groups: it never answers for one.
        if self.0.opts.memory.machine {
            return Err(crate::memory::MACHINE_RECALL.into());
        }
        if !carried::TOOLS.contains(&tool) {
            return Err(format!(
                "Desk carries no tool called {tool:?} from machines."
            ));
        }
        let call = line::call_of(tool, input)?;
        let group = self.machine_group(machine, id).await?;
        let project = self.home_project(project, group.as_deref()).await;
        let reader = Reader::Session {
            id,
            group,
            project,
            work: self.work_sessions(id),
        };
        match call {
            Call::Recall {
                query,
                reach,
                kinds,
                limit,
            } => {
                self.recall_as(id, &reader, query, reach, kinds, limit)
                    .await
            }
            Call::RecallRead { reference } => self.recall_read_as(id, &reader, reference).await,
            Call::Brief => self.brief_as(id, &reader).await,
            _ => Err(format!(
                "Desk carries no tool called {tool:?} from machines."
            )),
        }
    }

    /// The group the session `id` on `machine` works in (none: ungrouped),
    /// as its Linear and Jira calls do: the sidebar's, else, before it is
    /// placed, its tickets' boards'. Or why it reads no memory: its machine
    /// runs sessions of a group it isn't in.
    pub(super) async fn machine_group(
        &self,
        machine: &str,
        id: Uuid,
    ) -> Result<Option<String>, String> {
        let layout = self.layout();
        let group = self
            .session_group(&layout, &format!("{machine}/{id}"))
            .await
            .map_err(|e| {
                tracing::warn!(machine, session = %id, error = %e, "a machine's session's group couldn't be read");
                "Desk couldn't read this session's group just now; try again.".to_string()
            })?
            .filter(|g| g != UNGROUPED);
        let groups = groups_on(&layout, machine);
        match groups.len() {
            0 => Ok(group),
            1 if group.as_ref().is_some_and(|g| groups.contains(g)) => Ok(group),
            1 => {
                tracing::info!(machine, session = %id, "a machine's session asked for memory while its machine runs another group's sessions; refused");
                Err(OTHER_GROUP.into())
            }
            _ => {
                tracing::info!(machine, session = %id, "a machine's session asked for memory while its machine runs more than one group's sessions; refused");
                Err(MIXED.into())
            }
        }
    }

    /// On a machine: one session's exchanges that ended and aren't carried
    /// to the person's own computer yet, of none of `skip`.
    pub async fn memory_to_carry(&self, skip: &[Uuid]) -> Result<Option<ToCarry>, String> {
        if !self.0.opts.memory.machine {
            return Ok(None);
        }
        self.0.store.to_carry(skip).await.map_err(|e| {
            tracing::warn!(
                error = format!("{e:#}"),
                "couldn't read what to carry to the person's computer"
            );
            "Desk couldn't read what to carry.".to_string()
        })
    }

    /// On a machine: `session`'s exchanges `keys` were carried, and are
    /// never carried again unless they change.
    pub async fn memory_were_carried(
        &self,
        session: Uuid,
        engine: Engine,
        keys: &[String],
    ) -> Result<(), String> {
        self.0
            .store
            .carried(session, engine, keys)
            .await
            .map_err(|e| {
                tracing::warn!(session = %session, error = format!("{e:#}"), "couldn't note exchanges carried");
                "Desk couldn't note what it carried.".to_string()
            })
    }

    /// On the person's own computer: `kept`, exchanges of the session `id`
    /// on `machine` (as Desk names it) called `name`, whose project there
    /// is `project`, kept as this computer's own sessions' are: redacted
    /// again here, in the group the sidebar places it in, under the same
    /// switches, and never from a machine running another group's
    /// sessions. What was kept; an error only when it should be carried
    /// again later (no redactor here, or memory full).
    pub async fn machine_keep(
        &self,
        machine: &str,
        id: Uuid,
        name: &str,
        project: &str,
        kept: Kept,
    ) -> Result<KeptAnswer, String> {
        let not = |why: &str| {
            tracing::info!(machine, session = %id, why, "a machine's session's conversation wasn't kept");
            Ok(KeptAnswer {
                kept: 0,
                not_kept: Some(why.to_string()),
            })
        };
        // A machine's own hub keeps no groups: it never keeps a machine's.
        if self.0.opts.memory.machine {
            return Err(crate::memory::MACHINE_RECALL.into());
        }
        if !self.memory_now().enabled {
            return not(crate::memory::DISABLED);
        }
        let Some(redactor) = self.0.ledger.redactor.clone() else {
            return Err(crate::memory::NO_REDACTOR.into());
        };
        if self.memory_full() {
            return Err(crate::memory::FULL.into());
        }
        let group = match self.machine_group(machine, id).await {
            Ok(g) => g,
            Err(why) => return not(&why),
        };
        let refs: Vec<String> = kept
            .cli_session_id
            .iter()
            .chain(kept.source.iter())
            .cloned()
            .collect();
        let facts = self
            .0
            .store
            .harvest_facts(id, kept.engine, &refs, group.as_deref())
            .await
            .map_err(|e| {
                tracing::warn!(session = %id, error = format!("{e:#}"), "couldn't read whether to remember a machine's session");
                "Desk couldn't check whether to remember this session.".to_string()
            })?;
        let groups_off: HashSet<String> = match (&group, facts.group_off) {
            (Some(g), true) => [g.clone()].into(),
            _ => HashSet::new(),
        };
        let subject = Subject {
            engine: kept.engine,
            cwd: &kept.folder,
            name,
            cli_session_id: kept.cli_session_id.as_deref(),
            source: kept.source.as_deref().unwrap_or_default(),
            // Its own switch is its machine's: what it harvested, it may.
            memory_on: true,
            group: group.as_deref(),
        };
        let switches = Switches {
            paused: facts.paused,
            groups_off: &groups_off,
            exclude: &self.0.opts.memory.exclude,
            // `~/` in an exclusion is this computer's home, not the
            // machine's: only whole paths reach a machine's folders.
            home: None,
            forgotten: &facts.forgotten,
        };
        if let Err(skip) = harvestable(&subject, &self.0.opts.hub_internal, &switches) {
            return not(skip.plain());
        }
        let project = self.home_project(project, group.as_deref()).await;
        let exchanges: Vec<Exchange> = kept
            .exchanges
            .into_iter()
            .filter(|x| x.ended.is_some())
            .map(|x| redacted_again(x, redactor.as_ref()))
            .collect();
        let named = format!("{name} on {machine}");
        let n = self
            .0
            .store
            .keep_carried(&CarriedWrite {
                session: id,
                engine: kept.engine,
                name: &named,
                cli_session_id: kept.cli_session_id.as_deref(),
                source: kept.source.as_deref(),
                group: group.as_deref(),
                project: &project,
                folder: &kept.folder,
                exchanges: &exchanges,
            })
            .await
            .map_err(|e| {
                tracing::warn!(session = %id, error = format!("{e:#}"), "couldn't keep a machine's session's conversation");
                "Desk couldn't keep this conversation just now.".to_string()
            })?;
        if n > 0 {
            self.memory_index_poke();
        }
        tracing::info!(machine, session = %id, kept = n, "a machine's session's conversation was kept");
        Ok(KeptAnswer {
            kept: n,
            not_kept: None,
        })
    }

    /// The groups the sidebar places sessions on `machine` in.
    pub(super) fn machine_groups(&self, machine: &str) -> BTreeSet<String> {
        groups_on(&self.layout(), machine)
    }

    /// Whether work of `group` (none: ungrouped) may go on on `machine`:
    /// none of its sessions is another group's. A machine is one OS
    /// account, so work of one group never goes where another's runs.
    pub(super) fn machine_takes(
        &self,
        machine: &str,
        group: Option<&str>,
    ) -> Result<(), DeskError> {
        let groups = self.machine_groups(machine);
        let fits = match group {
            Some(g) => groups.iter().all(|have| have == g),
            None => groups.is_empty(),
        };
        match fits {
            true => Ok(()),
            false => Err(DeskError::Conflict(format!(
                "{machine} runs another group's sessions, so this work can't go on there: keep each group's sessions on their own machine."
            ))),
        }
    }

    /// A machine's project as this computer names it: the one project of
    /// this computer's sessions in `group` (none: ungrouped) in a
    /// repository of the same folder name, when there is exactly one; else
    /// the machine's own path. It only narrows a read within its group,
    /// which the sidebar sets.
    pub(super) async fn home_project(&self, project: &str, group: Option<&str>) -> String {
        let Some(name) = std::path::Path::new(project)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
        else {
            return project.to_string();
        };
        let records: Vec<_> = self
            .0
            .state
            .lock()
            .records
            .values()
            .filter(|r| {
                std::path::Path::new(&r.cwd)
                    .components()
                    .any(|c| c.as_os_str().to_string_lossy() == name)
            })
            .cloned()
            .collect();
        let records = records.into_iter().filter(|r| {
            self.group_of_member(&super::session_item(r.id))
                .filter(|g| g != UNGROUPED)
                .as_deref()
                == group
        });
        let mut here: BTreeSet<String> = BTreeSet::new();
        for r in records {
            let p = self.project_of(&r).await;
            if std::path::Path::new(&p)
                .file_name()
                .is_some_and(|n| n.to_string_lossy() == name)
            {
                here.insert(p);
            }
        }
        match (here.len(), here.into_iter().next()) {
            (1, Some(p)) => p,
            _ => project.to_string(),
        }
    }
}

/// The groups `layout` places sessions on `machine` in.
fn groups_on(layout: &Layout, machine: &str) -> BTreeSet<String> {
    let on_it = format!("session:{machine}/");
    layout
        .groups
        .iter()
        .filter(|g| g.id != UNGROUPED && g.items.iter().any(|i| i.starts_with(&on_it)))
        .map(|g| g.id.clone())
        .collect()
}
