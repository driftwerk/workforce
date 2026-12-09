//! Desk memory for sessions on the person's machines
//! ([`crate::memory::carried`]).
//!
//! - **On a machine** a session's `recall`, `recall_read` and `brief` are
//!   carried to the person's own computer: its id, name and project from
//!   this hub's registry, never from the tool's input.
//! - **On the person's own computer** the call is answered as a session of
//!   its own in the same group, project and work is answered: its group is
//!   the sidebar's for `session:<machine>/<id>`, as its Linear and Jira
//!   calls' is, and it reads as [`Reader::Session`] does.
//!
//! A machine is one OS account: what one session on it is given every
//! other can reach. So a machine whose sessions Desk places in groups
//! gives memory only to a session of the one group they are all in; one
//! with sessions of more than one group, or of a group the asking session
//! isn't in, gives none.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use super::{Desk, UNGROUPED};
use crate::line::{self, Call};
use crate::memory::carried::{self, Asker, Carried};
use crate::memory::reach::Reader;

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
        let group = self.machine_group(machine, id)?;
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

    /// The group of the session `id` on `machine` as the sidebar places
    /// it (none: ungrouped), or why it reads no memory: its machine runs
    /// sessions of a group it isn't in.
    fn machine_group(&self, machine: &str, id: Uuid) -> Result<Option<String>, String> {
        let layout = self.layout();
        let group = layout
            .group_of(&format!("session:{machine}/{id}"))
            .map(|g| g.id.clone())
            .filter(|g| g != UNGROUPED);
        let on_it = format!("session:{machine}/");
        let groups: BTreeSet<&str> = layout
            .groups
            .iter()
            .filter(|g| g.id != UNGROUPED && g.items.iter().any(|i| i.starts_with(&on_it)))
            .map(|g| g.id.as_str())
            .collect();
        match groups.len() {
            0 => Ok(group),
            1 if group.as_deref().is_some_and(|g| groups.contains(g)) => Ok(group),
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

    /// A machine's project as this computer names it: the one project of
    /// this computer's sessions in `group` (none: ungrouped) in a
    /// repository of the same folder name, when there is exactly one; else
    /// the machine's own path. It only narrows a read within its group,
    /// which the sidebar sets.
    async fn home_project(&self, project: &str, group: Option<&str>) -> String {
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
