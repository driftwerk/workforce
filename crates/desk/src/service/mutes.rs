//! Muting a session or a project ([`crate::mutes`]): kept in the person's
//! settings, held in memory for every session's view, and said to every
//! Desk watching the moment it moves.

use chrono::Utc;
use uuid::Uuid;

use super::{Desk, DeskError};
use crate::model::{DeskEvent, SessionState};
use crate::mutes::{project_key, MuteFor, MuteOf, Muted, Mutes, MutesNow, CHANGED, PREFIX};

impl Desk {
    /// Reads the person's mutes, once at start.
    pub(super) async fn mutes_load(&self) {
        match self.0.store.settings_under(PREFIX).await {
            Ok(rows) => self.0.state.lock().mutes = Mutes::from_settings(rows),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the person's mutes couldn't be read: nothing is muted until they set one again");
            }
        }
    }

    /// Mutes `of` for `how`, or turns it back on: everything muted then.
    pub async fn mute(&self, of: MuteOf, how: MuteFor) -> Result<MutesNow, DeskError> {
        // On its own task: a request that goes away can't leave it written
        // and not said.
        let d = self.clone();
        tokio::spawn(async move { d.muted_as(of, how).await })
            .await
            .map_err(|e| DeskError::Internal(eyre::eyre!("a mute's change stopped: {e}")))?
    }

    async fn muted_as(&self, of: MuteOf, how: MuteFor) -> Result<MutesNow, DeskError> {
        let folder = |id: Uuid| {
            let st = self.0.state.lock();
            st.records
                .get(&id)
                .map(|r| r.cwd.clone())
                .ok_or(DeskError::NotFound)
        };
        let (session, cwd) = match of {
            MuteOf::Session(id) => (Some(id), folder(id)?),
            MuteOf::ProjectOf(id) => (None, folder(id)?),
            MuteOf::Project(cwd) if cwd.starts_with('/') => (None, cwd),
            MuteOf::Project(_) => {
                return Err(DeskError::Invalid(
                    "Name the project by its folder's whole path.".into(),
                ))
            }
        };
        let project = match session {
            Some(_) => String::new(),
            None => {
                let cwd = cwd.clone();
                tokio::task::spawn_blocking(move || project_key(&cwd))
                    .await
                    .map_err(|e| DeskError::Internal(eyre::eyre!("a folder's project: {e}")))?
            }
        };
        // One change at a time: written, then held, then said.
        let _one = self.0.mute_write.lock().await;
        let tz = self.timezone();
        let (key, value) = {
            let st = self.0.state.lock();
            let now = Utc::now();
            match session {
                Some(id) => st.mutes.session(id, &cwd, how, now, &tz),
                None => st.mutes.project(&project, how, now, &tz),
            }
            .map_err(DeskError::Invalid)?
        };
        self.0.store.put_setting(&key, &value).await?;
        {
            let mut st = self.0.state.lock();
            let now = Utc::now();
            let before: Vec<(Uuid, Option<Muted>)> = st
                .records
                .values()
                .filter(|r| r.state != SessionState::Closed)
                .map(|r| (r.id, st.mutes.of(r.id, &r.cwd, now)))
                .collect();
            st.mutes.take(&key, value)?;
            for (id, was) in before {
                let Some(r) = st.records.get(&id) else {
                    continue;
                };
                let view = Self::view_of(&st, r);
                if view.muted != was {
                    self.announce(DeskEvent::Session {
                        session: Box::new(view),
                    });
                }
            }
        }
        self.announce(DeskEvent::Setting {
            key: CHANGED.into(),
        });
        Ok(self.mutes())
    }

    /// Everything the person muted that is muted now.
    pub fn mutes(&self) -> MutesNow {
        let st = self.0.state.lock();
        st.mutes.now(Utc::now(), |id| {
            st.records
                .get(&id)
                .filter(|r| r.state != SessionState::Closed)
                .map(|r| Self::view_of(&st, r).label().to_string())
        })
    }

    /// Whether the person muted session `id`, or its project, now.
    pub fn muted(&self, id: Uuid) -> Option<Muted> {
        let st = self.0.state.lock();
        let r = st.records.get(&id)?;
        st.mutes.of(id, &r.cwd, Utc::now())
    }

    /// Whether session `id` is muted, or was when what came of it at `at`
    /// came: it isn't popped up, then or once the mute is over.
    pub fn hushed(&self, id: Uuid, at: chrono::DateTime<Utc>) -> bool {
        let st = self.0.state.lock();
        st.records.get(&id).is_some_and(|r| {
            st.mutes.of(id, &r.cwd, Utc::now()).is_some() || st.mutes.hushed(id, &r.cwd, at)
        })
    }
}
