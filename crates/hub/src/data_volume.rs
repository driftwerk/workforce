//! How full the volume holding an agent's data is. Past [`FULL_PERCENT`] a
//! warning is logged with what is free and the agent's largest folders, and
//! the person is given one needs-you item in Desk, where the hub runs Desk
//! (a server hub has no such item: there the warning is the signal); the
//! item closes once the volume has room again.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::serve::AgentService;

/// The percent of the volume in use past which it counts as filling up.
pub const FULL_PERCENT: u64 = 85;

/// How often the volume is looked at.
const EVERY: Duration = Duration::from_secs(10 * 60);

/// How often a volume that stays full is warned of again.
const WARN_AGAIN: Duration = Duration::from_secs(6 * 60 * 60);

/// How deep under the agent's folder a folder is named among its largest.
const DEPTH: usize = 3;

/// How many of its largest folders are named.
const LARGEST: usize = 5;

/// A volume's size, what of it is in use, and what is free to use; the
/// blocks kept back for the system are neither, as `df` counts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub total: u64,
    pub used: u64,
    pub free: u64,
}

impl Usage {
    /// What a person can fill: what is in use and what is free to use.
    fn usable(&self) -> u128 {
        u128::from(self.used) + u128::from(self.free)
    }

    /// The whole percent of the volume in use, rounded up, as `df` says it.
    pub fn used_percent(&self) -> u64 {
        (u128::from(self.used) * 100)
            .div_ceil(self.usable().max(1))
            .try_into()
            .unwrap_or(100)
    }

    pub fn full(&self) -> bool {
        u128::from(self.used) * 100 > u128::from(FULL_PERCENT) * self.usable()
    }
}

fn widened<T: TryInto<u64>>(n: T) -> u64 {
    n.try_into().unwrap_or(u64::MAX)
}

/// The usage of the volume holding `path`.
pub fn usage(path: &Path) -> std::io::Result<Usage> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a NUL-terminated string and `stat` is written by
    // statvfs before it is read, which happens only when the call succeeds.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        stat.assume_init()
    };
    let bytes = |blocks| widened(blocks).saturating_mul(widened(stat.f_frsize));
    Ok(Usage {
        total: bytes(stat.f_blocks),
        used: bytes(stat.f_blocks.saturating_sub(stat.f_bfree)),
        free: bytes(stat.f_bavail),
    })
}

/// Every folder under `root` down to [`DEPTH`] levels, by its path under
/// `root`, with the size of all it holds. Links are not followed, and what
/// can't be read counts as empty.
fn folder_sizes(root: &Path) -> Vec<(PathBuf, u64)> {
    fn walk(dir: &Path, under: &Path, level: usize, out: &mut Vec<(PathBuf, u64)>) -> u64 {
        let size = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| Some((entry.path(), entry.metadata().ok()?)))
            .map(|(path, meta)| match meta.is_dir() {
                true => {
                    let name = under.join(path.file_name().unwrap_or_default());
                    walk(&path, &name, level + 1, out)
                }
                false => meta.len(),
            })
            .sum();
        if (1..=DEPTH).contains(&level) {
            out.push((under.to_path_buf(), size));
        }
        size
    }
    let mut out = Vec::new();
    walk(root, Path::new(""), 0, &mut out);
    out
}

/// The `most` largest of `sizes`, largest first, each as specific as it is
/// telling: a folder most of whose size is in one folder under it is named
/// by that folder instead.
fn largest(mut sizes: Vec<(PathBuf, u64)>, most: usize) -> Vec<(PathBuf, u64)> {
    sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut picked: Vec<(PathBuf, u64)> = Vec::new();
    for (path, size) in sizes {
        match picked.iter().position(|(p, _)| path.starts_with(p)) {
            Some(at) if size * 2 >= picked[at].1 => picked[at] = (path, size),
            Some(_) => {}
            None if picked.len() < most => picked.push((path, size)),
            None => {}
        }
    }
    picked.sort_by(|a, b| b.1.cmp(&a.1));
    picked
}

/// `bytes` as a person reads a size.
fn size(bytes: u64) -> String {
    const UNITS: [(&str, f64); 4] = [("TB", 1e12), ("GB", 1e9), ("MB", 1e6), ("KB", 1e3)];
    UNITS
        .iter()
        .find(|(_, unit)| bytes as f64 >= *unit)
        .map(|(name, unit)| format!("{:.1} {name}", bytes as f64 / unit))
        .unwrap_or_else(|| format!("{bytes} B"))
}

/// What is said of a volume at `usage`, holding `agent`'s data whose
/// largest folders are `largest`.
fn filling_words(agent: &str, usage: Usage, largest: &[(PathBuf, u64)]) -> (String, String) {
    let headline = format!("{agent}'s data volume is {}% full", usage.used_percent());
    let folders = match largest {
        [] => String::new(),
        folders => format!(
            " Its largest folders: {}.",
            folders
                .iter()
                .map(|(path, bytes)| format!("{} ({})", path.display(), size(*bytes)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let text = format!(
        "{headline}: {} free of {}.{folders}\n\nAs it fills, its sessions, builds and saves can start failing. To fix it: \
         remove what {agent} no longer needs (old projects, their node_modules) or give the volume more room. \
         This closes once it is at {FULL_PERCENT}% or below.",
        size(usage.free),
        size(usage.total),
    );
    (headline, text)
}

/// Where `service`'s data is: its folder under the hub's data directory,
/// which holds its projects and their checkouts, else its workspace.
fn agent_root(service: &AgentService) -> PathBuf {
    Some(
        Path::new(&service.config.hub.data_dir)
            .join("agents")
            .join(service.agent_id.as_str()),
    )
    .filter(|dir| dir.is_dir())
    .unwrap_or_else(|| service.workspace.clone())
}

/// Gives the person the needs-you item keyed `key`, where the hub runs Desk.
async fn raise(service: &AgentService, key: &str, headline: String, text: String) {
    #[cfg(feature = "postgres")]
    crate::desk_crew::data_volume_filling(service, key, headline, text).await;
    #[cfg(not(feature = "postgres"))]
    let _ = (service, key, headline, text);
}

/// Closes the needs-you item keyed `key` as `why`, where the hub runs Desk.
async fn settle(service: &AgentService, key: &str, why: &str) {
    #[cfg(feature = "postgres")]
    crate::desk_crew::data_volume_ok(service, key, why).await;
    #[cfg(not(feature = "postgres"))]
    let _ = (service, key, why);
}

/// Looks at the volume holding `service`'s data every [`EVERY`], on the
/// leader only, for as long as the service runs.
pub(crate) async fn watch(service: Arc<AgentService>) {
    let agent = service.agent_id.as_str().to_string();
    let name = service.display_name().unwrap_or_else(|| agent.clone());
    let key = format!("data-volume:{agent}");
    let mut warned: Option<tokio::time::Instant> = None;
    let mut looked = false;
    let mut interval = tokio::time::interval(EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if !service.leader_gate.is_leader() {
            continue;
        }
        let root = agent_root(&service);
        let usage = match tokio::task::spawn_blocking({
            let root = root.clone();
            move || usage(&root)
        })
        .await
        {
            Ok(Ok(usage)) => usage,
            Ok(Err(e)) => {
                tracing::debug!(%agent, error = %e, "the data volume's usage couldn't be read");
                continue;
            }
            Err(_) => continue,
        };
        let first = !std::mem::replace(&mut looked, true);
        match (usage.full(), warned) {
            (true, Some(at)) if at.elapsed() < WARN_AGAIN => {}
            (true, again) => {
                let largest =
                    tokio::task::spawn_blocking(move || largest(folder_sizes(&root), LARGEST))
                        .await
                        .unwrap_or_default();
                let (headline, text) = filling_words(&name, usage, &largest);
                tracing::warn!(
                    %agent,
                    used_percent = usage.used_percent(),
                    free_bytes = usage.free,
                    total_bytes = usage.total,
                    largest = %largest
                        .iter()
                        .map(|(path, bytes)| format!("{}={bytes}", path.display()))
                        .collect::<Vec<_>>()
                        .join(","),
                    "the agent's data volume is filling up"
                );
                if again.is_none() {
                    raise(&service, &key, headline, text).await;
                }
                warned = Some(tokio::time::Instant::now());
            }
            (false, None) if !first => {}
            (false, warned_of) => {
                if warned_of.is_some() {
                    tracing::info!(%agent, free_bytes = usage.free, "the agent's data volume has room again");
                }
                settle(
                    &service,
                    &key,
                    &format!("It has room again: {} free.", size(usage.free)),
                )
                .await;
                warned = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(used_percent: u64) -> Usage {
        Usage {
            total: 100_000,
            used: used_percent * 1_000,
            free: (100 - used_percent) * 1_000,
        }
    }

    #[test]
    fn a_volume_is_filling_up_only_past_the_threshold() {
        assert!(!at(85).full());
        assert!(at(86).full());
        assert!(at(100).full());
        assert!(!at(10).full());
        assert!(!Usage {
            total: 0,
            used: 0,
            free: 0
        }
        .full());
    }

    #[test]
    fn what_is_kept_back_for_the_system_counts_neither_as_used_nor_free() {
        let reserved = Usage {
            total: 20_000,
            used: 15_000,
            free: 2_800,
        };
        assert_eq!(reserved.used_percent(), 85);
        assert!(
            !reserved.full(),
            "15 of the 17.8 a person can fill is under 85%"
        );
        assert_eq!(
            Usage {
                total: 100,
                used: 1,
                free: 99
            }
            .used_percent(),
            1,
            "rounded up as df does"
        );
    }

    #[test]
    fn the_usage_of_a_real_volume_reads() {
        let dir = tempfile::tempdir().unwrap();
        let usage = usage(dir.path()).unwrap();
        assert!(usage.total > 0 && usage.used + usage.free <= usage.total);
        assert!(super::usage(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn the_largest_folders_are_named_as_specifically_as_tells() {
        let p = |s: &str| PathBuf::from(s);
        let sizes = vec![
            (p("projects"), 1_200),
            (p("projects/pilot"), 1_100),
            (p("projects/pilot/node_modules"), 556),
            (p("projects/small"), 100),
            (p("sessions"), 300),
            (p("memory"), 50),
        ];
        assert_eq!(
            largest(sizes, 2),
            vec![
                (p("projects/pilot/node_modules"), 556),
                (p("sessions"), 300)
            ]
        );
    }

    #[test]
    fn folder_sizes_count_everything_under_each_folder_to_a_depth() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a/b/c/d");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("f"), vec![0u8; 700]).unwrap();
        std::fs::write(dir.path().join("a/g"), vec![0u8; 300]).unwrap();
        let sizes: std::collections::HashMap<_, _> = folder_sizes(dir.path()).into_iter().collect();
        assert_eq!(sizes[Path::new("a")], 1_000);
        assert_eq!(sizes[Path::new("a/b/c")], 700);
        assert!(!sizes.contains_key(Path::new("a/b/c/d")), "{sizes:?}");
    }

    #[test]
    fn the_person_is_told_what_is_free_and_where_it_went() {
        let usage = Usage {
            total: 20_000_000_000,
            used: 17_600_000_000,
            free: 2_400_000_000,
        };
        let (headline, text) = filling_words(
            "Allan",
            usage,
            &[(PathBuf::from("projects/pilot"), 1_100_000_000)],
        );
        assert_eq!(headline, "Allan's data volume is 88% full");
        assert!(
            text.starts_with(
                "Allan's data volume is 88% full: 2.4 GB free of 20.0 GB. Its largest folders: projects/pilot (1.1 GB)."
            ),
            "{text}"
        );
        assert!(text.contains("at 85% or below"), "{text}");
        assert_eq!(size(512), "512 B");
        assert_eq!(size(556_000_000), "556.0 MB");
    }
}
