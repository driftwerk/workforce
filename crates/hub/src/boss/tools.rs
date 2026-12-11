//! What a boss that runs as one conversation acts with (DW-868): the crew
//! tools of its level, less those that keep classic state nothing runs for
//! it now, and its work list. The one place its set is made.

use std::sync::Arc;

use workforce_agent::tools::Tool;

use super::work::{WorkTool, NAME as WORK};
use super::Bosses;

/// The tools a conversation's set adds to its level's: off every other
/// agent.
pub(crate) const ADDED: [&str; 1] = [WORK];

/// The set of the boss `agent` whose level gives it `level`, `classic` the
/// names of those it goes without.
pub(crate) fn of(
    bosses: &Bosses,
    agent: &str,
    level: Vec<Arc<dyn Tool>>,
    classic: &[&str],
) -> Vec<Arc<dyn Tool>> {
    level
        .into_iter()
        .filter(|t| !classic.contains(&t.name()))
        .chain(std::iter::once(
            Arc::new(WorkTool::new(Arc::clone(&bosses.store), agent)) as Arc<dyn Tool>,
        ))
        .collect()
}
