//! The workspace's own source, read by the tests that hold a rule over all of
//! it.

use std::path::{Path, PathBuf};

/// The folder every crate is in.
pub(crate) fn crates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Every file below `dir`.
pub(crate) fn sources(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .flat_map(|path| match path.is_dir() {
            true => sources(&path),
            false => vec![path],
        })
        .collect()
}

/// `source` without its test items, and without comments.
pub(crate) fn code(source: &str) -> String {
    let mut in_test = false;
    source
        .lines()
        .filter(|line| {
            let was = in_test;
            in_test = match was {
                false => *line == "#[cfg(test)]",
                true => !(*line == "}" || (line.ends_with(';') && !line.starts_with(' '))),
            };
            !was && !in_test && !line.trim_start().starts_with("//")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
