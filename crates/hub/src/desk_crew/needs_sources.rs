//! Where the person's Needs you list looks (DW-972 §4.5), as they set it in
//! Desk or tell their boss in words ("stop making items from email", "only
//! Slack DMs from Ann"): kept in the Desk store, read at each decision on
//! every replica.

use std::future::Future;

use serde_json::{json, Value};
use workforce_desk::crew::ItemRefused;
use workforce_desk::needs_you::{
    all_said, changed, changes_of, default_setting, NeedsFrom, SourceChange, SourceSetting,
    EVERY_SOURCE,
};
use workforce_desk::needs_you_store::ChangedBy;

use super::cadence_tool::FROM;
use super::CrewHub;

/// What the person is told when the settings couldn't be kept.
const UNKEPT: &str = "Desk couldn't keep that just now; try again in a moment.";

impl CrewHub {
    /// Where the person's list looks, every source.
    pub(crate) async fn needs_sources(&self) -> Result<Vec<SourceSetting>, String> {
        self.desk
            .store()
            .needs_sources()
            .await
            .map_err(Self::item_err)
    }

    /// Where the list looks now, the defaults when it can't be read (said):
    /// a decision is never held up by it.
    pub(super) async fn needs_sources_now(&self) -> Vec<SourceSetting> {
        self.desk
            .store()
            .needs_sources()
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %format!("{e:#}"), "where Needs you looks couldn't be read: its defaults are used");
                EVERY_SOURCE.into_iter().map(default_setting).collect()
            })
    }

    /// The person changes `from` in Desk: the source as it is now.
    pub(crate) async fn needs_source_set(
        &self,
        from: NeedsFrom,
        change: SourceChange,
    ) -> Result<SourceSetting, ItemRefused> {
        let planned = self
            .needs_planned(vec![(from, change)])
            .await
            .map_err(ItemRefused::Cant)?;
        self.keep_needs_sources(&planned, ChangedBy::Desk)
            .await
            .map_err(ItemRefused::Cant)?;
        planned
            .into_iter()
            .next()
            .ok_or_else(|| ItemRefused::Cant(UNKEPT.into()))
    }

    /// `changes` laid over what is kept, each checked before any is kept:
    /// the settings to keep, or why not, in words.
    async fn needs_planned(
        &self,
        changes: Vec<(NeedsFrom, SourceChange)>,
    ) -> Result<Vec<SourceSetting>, String> {
        if changes.is_empty() {
            return Ok(Vec::new());
        }
        let kept = self.needs_sources().await.map_err(|_| UNKEPT.to_string())?;
        changes
            .into_iter()
            .map(|(from, change)| {
                let was = kept
                    .iter()
                    .find(|s| s.from == from)
                    .cloned()
                    .unwrap_or_else(|| default_setting(from));
                changed(&was, change).map_err(|why| format!("Not changed: {why}"))
            })
            .collect()
    }

    /// Keeps `planned`, as `by` changed them.
    async fn keep_needs_sources(
        &self,
        planned: &[SourceSetting],
        by: ChangedBy,
    ) -> Result<(), String> {
        let store = self.desk.store();
        for setting in planned {
            store.needs_source_set(setting, by).await.map_err(|e| {
                tracing::warn!(source = setting.from.as_str(), error = %format!("{e:#}"), "where Needs you looks wasn't kept");
                UNKEPT.to_string()
            })?;
        }
        Ok(())
    }

    /// Runs `cadence`, the cadence tool's own change or look, with
    /// `input`'s change to where Needs you looks checked before it and kept
    /// after it: what the boss is told, the sources said when they changed.
    pub(crate) async fn with_needs_from<F, Fut>(
        &self,
        input: &Value,
        cadence: F,
    ) -> Result<Value, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, String>>,
    {
        let planned = self.needs_planned(changes_of(&input[FROM])?).await?;
        let said = cadence().await?;
        if planned.is_empty() {
            return Ok(said);
        }
        self.keep_needs_sources(&planned, ChangedBy::Chat).await?;
        let sources = all_said(&self.needs_sources_now().await);
        Ok(json!(format!(
            "{} {sources}",
            said.as_str().unwrap_or("Changed.")
        )))
    }
}
