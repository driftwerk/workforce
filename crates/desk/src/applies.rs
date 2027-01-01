//! Whether any check applies to a pull request whose head has none.
//!
//! GitHub names no check at a head for two reasons that look the same from
//! its checks alone: none has started yet, or none ever will, as every
//! workflow's filters leave the change out. Which it is is worked out here
//! from what decides it: the repository's workflows, their triggers with
//! their branch and path filters, and what the base branch requires. Never
//! from how long nothing has reported. What Desk can't work out is said as
//! that ([`Applies::CantTell`]), never taken as none.
//!
//! The rules are GitHub's own (docs.github.com, "Workflow syntax for GitHub
//! Actions" and "Events that trigger workflows"):
//!
//! - `pull_request` runs the workflow as the pull request's merge commit
//!   has it, `push` as the pushed commit does, and `pull_request_target`
//!   as the default branch does.
//! - Branch filters are matched by the base branch for a pull request's
//!   events, by the pushed one for `push`; path filters by the files the
//!   pull request changes.

use regex::Regex;
use serde_yaml::{Mapping, Value};

/// Whether any check applies to a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applies {
    /// None does: nothing will report.
    None,
    /// These do, and haven't reported.
    These(Vec<String>),
    /// Desk can't work it out, and why.
    CantTell(String),
}

/// A workflow file as a commit has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowFile {
    pub path: String,
    /// None when GitHub gave none of it, or only a part.
    pub text: Option<String>,
}

/// A workflow as GitHub lists the repository's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub path: String,
    pub on: bool,
}

/// A file a pull request changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub path: String,
    /// What it was called, when it was renamed.
    pub was: Option<String>,
}

/// What decides which checks apply to a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The branch it merges into.
    pub base: String,
    /// The branch it is from; none when that is in another repository,
    /// where a push starts nothing here.
    pub head: Option<String>,
    pub files: Vec<Changed>,
    /// The workflow files at its merge commit, at its head and on the
    /// default branch.
    pub at_merge: Vec<WorkflowFile>,
    pub at_head: Vec<WorkflowFile>,
    pub at_default: Vec<WorkflowFile>,
    pub listed: Vec<Listed>,
    /// What its base branch requires to have passed, by name.
    pub required: Vec<String>,
}

/// GitHub's own workflows, with no file in the repository, start with this.
const BUILT_IN: &str = "dynamic/";

/// Built-in workflows no pull request starts: the security risk assessment
/// is run by an organisation's owner, by hand.
const BUILT_IN_BY_HAND: &[&str] = &["dynamic/github-code-scanning/code-security-risk-assessment"];

/// The events that aren't a pull request changing, and whose runs are the
/// default branch's, a tag's or a merge queue's.
const NOT_A_CHANGE: &[&str] = &[
    "branch_protection_rule",
    "check_run",
    "check_suite",
    "delete",
    "discussion",
    "discussion_comment",
    "fork",
    "gollum",
    "image_version",
    "issue_comment",
    "issues",
    "label",
    "merge_group",
    "milestone",
    "page_build",
    "public",
    "registry_package",
    "release",
    "repository_dispatch",
    "schedule",
    "status",
    "watch",
    "workflow_call",
    "workflow_dispatch",
    "workflow_run",
];

/// The events whose runs are a pull request's merge commit's, beside
/// `pull_request`: each once something is done that Desk doesn't read.
const OF_A_REVIEW: &[&str] = &["pull_request_review", "pull_request_review_comment"];

/// The events whose runs are the head commit's, beside `push`: likewise.
const OF_A_COMMIT: &[&str] = &["create", "deployment", "deployment_status"];

/// Which commit's copy of the workflows is read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Copy {
    Merge,
    Head,
    Default,
}

/// Whether something holds, as far as Desk can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Holds {
    Yes,
    No,
    Unsure(String),
}

impl Holds {
    /// Both: one that doesn't settles it, whatever isn't known of the other.
    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::No, _) | (_, Self::No) => Self::No,
            (Self::Unsure(why), _) | (_, Self::Unsure(why)) => Self::Unsure(why),
            (Self::Yes, Self::Yes) => Self::Yes,
        }
    }

    /// Either: one that does settles it.
    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Yes, _) | (_, Self::Yes) => Self::Yes,
            (Self::Unsure(why), _) | (_, Self::Unsure(why)) => Self::Unsure(why),
            (Self::No, Self::No) => Self::No,
        }
    }

    fn not(self) -> Self {
        match self {
            Self::Yes => Self::No,
            Self::No => Self::Yes,
            unsure => unsure,
        }
    }
}

/// Whether any check applies to `c`: what its base requires, or a workflow
/// its changes start. One that does is said before one Desk can't tell of.
pub fn applies(c: &Change) -> Applies {
    let mut these: Vec<String> = c
        .required
        .iter()
        .map(|r| format!("{r} (required)"))
        .collect();
    let mut unsure = None;
    let copies = [
        (Copy::Merge, &c.at_merge),
        (Copy::Head, &c.at_head),
        (Copy::Default, &c.at_default),
    ];
    for (copy, files) in copies {
        for f in files.iter().filter(|f| !is_off(&c.listed, &f.path)) {
            match runs(f, copy, c) {
                Holds::Yes if !these.contains(&f.path) => these.push(f.path.clone()),
                Holds::Unsure(why) => {
                    unsure.get_or_insert(format!("{}: {why}", f.path));
                }
                Holds::Yes | Holds::No => {}
            }
        }
    }
    for l in c.listed.iter().filter(|l| l.on) {
        if l.path.starts_with(BUILT_IN) && !BUILT_IN_BY_HAND.contains(&l.path.as_str()) {
            unsure.get_or_insert(format!(
                "GitHub runs {} itself, and doesn't say on which changes",
                l.path
            ));
        }
    }
    match (these.is_empty(), unsure) {
        (false, _) => Applies::These(these),
        (true, Some(why)) => Applies::CantTell(why),
        (true, None) => Applies::None,
    }
}

/// Whether the workflow at `path` is switched off.
fn is_off(listed: &[Listed], path: &str) -> bool {
    listed.iter().any(|l| l.path == path && !l.on)
}

/// Whether `c` starts workflow `f` by an event that reads this `copy` of it.
fn runs(f: &WorkflowFile, copy: Copy, c: &Change) -> Holds {
    let Some(text) = f.text.as_deref() else {
        return Holds::Unsure("GitHub didn't give its whole text".into());
    };
    let Ok(Value::Mapping(top)) = serde_yaml::from_str::<Value>(text) else {
        return Holds::Unsure("it can't be read as a workflow".into());
    };
    // `on` alone is a yes to a reader of YAML 1.1.
    let Some(on) = top.get("on").or_else(|| top.get(Value::Bool(true))) else {
        return Holds::Unsure("it names no trigger".into());
    };
    let events: Option<Vec<(&str, &Value)>> = match on {
        Value::String(one) => Some(vec![(one.as_str(), &Value::Null)]),
        Value::Sequence(all) => all
            .iter()
            .map(|e| Some((e.as_str()?, &Value::Null)))
            .collect(),
        Value::Mapping(all) => all.iter().map(|(k, v)| Some((k.as_str()?, v))).collect(),
        _ => None,
    };
    let Some(events) = events.filter(|e| !e.is_empty()) else {
        return Holds::Unsure("its triggers can't be read".into());
    };
    events
        .into_iter()
        .map(|(event, how)| starts(event, how, copy, c))
        .fold(Holds::No, Holds::or)
}

/// Whether `c` is `event`, filtered as `how` says, for a workflow read from
/// this `copy`.
fn starts(event: &str, how: &Value, copy: Copy, c: &Change) -> Holds {
    let empty = Mapping::new();
    let by_event = |known: &[&str]| -> Result<Filters<'_>, Holds> {
        let of = match how {
            Value::Null => &empty,
            Value::Mapping(m) => m,
            _ => return Err(Holds::Unsure(format!("its {event} filters can't be read"))),
        };
        let strange = of
            .keys()
            .find(|k| !k.as_str().is_some_and(|k| known.contains(&k)));
        match strange {
            Some(_) => Err(Holds::Unsure(format!(
                "its {event} trigger has a filter Desk doesn't know"
            ))),
            None => Ok(Filters(of)),
        }
    };
    const PULL: &[&str] = &[
        "types",
        "branches",
        "branches-ignore",
        "paths",
        "paths-ignore",
    ];
    const PUSH: &[&str] = &[
        "branches",
        "branches-ignore",
        "tags",
        "tags-ignore",
        "paths",
        "paths-ignore",
    ];
    let done = |what: &str| Holds::Unsure(format!("it runs on {what}, which Desk doesn't read"));
    match (event, copy) {
        ("pull_request", Copy::Merge) | ("pull_request_target", Copy::Default) => by_event(PULL)
            .map_or_else(
                |unsure| unsure,
                |f| {
                    f.types()
                        .and(f.names("branches", &c.base))
                        .and(f.paths(&c.files))
                },
            ),
        ("push", Copy::Head) => {
            let Some(head) = &c.head else {
                return Holds::No;
            };
            by_event(PUSH).map_or_else(
                |unsure| unsure,
                |f| {
                    // With tags alone filtered, no branch's push starts it.
                    if f.has("tags") && !f.has("branches") {
                        return Holds::No;
                    }
                    // A push's paths are what that push changed, not what
                    // the pull request does.
                    let paths = match f.has("paths") {
                        true => Holds::Unsure(
                            "its path filter is on each push, which Desk doesn't read".into(),
                        ),
                        false => Holds::Yes,
                    };
                    f.names("branches", head).and(paths)
                },
            )
        }
        ("pull_request" | "pull_request_target" | "push", _) => Holds::No,
        (e, Copy::Merge) if OF_A_REVIEW.contains(&e) => done("a review"),
        (e, Copy::Head) if OF_A_COMMIT.contains(&e) => match (&c.head, e) {
            (None, "create") => Holds::No,
            (_, "create") => done("a branch being made"),
            _ => done("a deployment"),
        },
        (e, _) if OF_A_REVIEW.contains(&e) || OF_A_COMMIT.contains(&e) => Holds::No,
        (e, _) if NOT_A_CHANGE.contains(&e) => Holds::No,
        (e, _) => Holds::Unsure(format!("Desk doesn't know its trigger {e}")),
    }
}

/// One trigger's filters.
struct Filters<'a>(&'a Mapping);

impl Filters<'_> {
    /// Whether it filters by `what`, naming what runs or what doesn't.
    fn has(&self, what: &str) -> bool {
        self.0.contains_key(what) || self.0.contains_key(format!("{what}-ignore"))
    }

    /// The filter `key`'s words, one or a list: none when it has no such
    /// filter.
    fn words(&self, key: &str) -> Option<Result<Vec<String>, Holds>> {
        let said = self.0.get(key)?;
        let words: Option<Vec<String>> = match said {
            Value::String(one) => Some(vec![one.clone()]),
            Value::Sequence(all) => all.iter().map(|w| w.as_str().map(Into::into)).collect(),
            _ => None,
        };
        let read = words.filter(|w| !w.is_empty());
        Some(read.ok_or_else(|| Holds::Unsure(format!("its {key} filter can't be read"))))
    }

    /// Whether it runs as a pull request's head changes: by default, or as
    /// its `types` say.
    fn types(&self) -> Holds {
        match self.words("types") {
            None => Holds::Yes,
            Some(Err(unsure)) => unsure,
            Some(Ok(t)) if t.iter().any(|t| t == "synchronize") => Holds::Yes,
            // Closing comes after the merge, or instead of it.
            Some(Ok(t)) if t.iter().all(|t| t == "closed") => Holds::No,
            Some(Ok(t)) => Holds::Unsure(format!(
                "it runs when a pull request is {}, which Desk doesn't read",
                t.join(" or ")
            )),
        }
    }

    /// The patterns of its filter by `what`, and whether they name what
    /// doesn't run: none without one.
    fn patterns(&self, what: &str) -> Option<Result<(Vec<Pattern>, bool), Holds>> {
        let read = |p: Vec<String>| p.iter().map(|p| Pattern::of(p)).collect::<Vec<_>>();
        let ignore = format!("{what}-ignore");
        match (self.words(what), self.words(&ignore)) {
            (None, None) => None,
            (Some(_), Some(_)) => Some(Err(Holds::Unsure(format!(
                "it has both {what} and {ignore}"
            )))),
            (Some(p), None) => Some(p.map(|p| (read(p), false))),
            (None, Some(p)) => Some(p.map(|p| (read(p), true))),
        }
    }

    /// Whether `name` passes its filter by `what`.
    fn names(&self, what: &str, name: &str) -> Holds {
        match self.patterns(what) {
            None => Holds::Yes,
            Some(Err(unsure)) => unsure,
            Some(Ok((p, false))) => listed_by(&p, name),
            Some(Ok((p, true))) => ignored_by(&p, name).not(),
        }
    }

    /// Whether a change of `files` passes its path filter: one of them is
    /// named, or one isn't ignored. A renamed file is tried by both its
    /// names, as GitHub doesn't say which it goes by.
    fn paths(&self, files: &[Changed]) -> Holds {
        let (patterns, ignore) = match self.patterns("paths") {
            None => return Holds::Yes,
            Some(Err(unsure)) => return unsure,
            Some(Ok(p)) => p,
        };
        let one = |path: &str| match ignore {
            false => listed_by(&patterns, path),
            true => ignored_by(&patterns, path).not(),
        };
        let now = files.iter().map(|f| one(&f.path));
        let was = files.iter().filter_map(|f| f.was.as_deref()).map(one);
        match (
            now.fold(Holds::No, Holds::or),
            was.fold(Holds::No, Holds::or),
        ) {
            (Holds::No, Holds::Yes) => {
                Holds::Unsure("a renamed file passes its path filter only by its old name".into())
            }
            (now, was) => match now {
                Holds::No => was,
                now => now,
            },
        }
    }
}

/// One pattern of a filter, read once for all the names it is tried on.
struct Pattern {
    /// As it is written.
    said: String,
    /// Whether it starts with `!`.
    out: bool,
    /// What it matches, less its `!`: none when it isn't one Desk reads.
    regex: Option<Regex>,
}

impl Pattern {
    fn of(said: &str) -> Self {
        let bare = said.strip_prefix('!');
        Self {
            said: said.into(),
            out: bare.is_some(),
            regex: regex_of(bare.unwrap_or(said)).and_then(|r| Regex::new(&r).ok()),
        }
    }

    /// Whether it matches the whole of `name`: none when Desk can't read it.
    fn matches(&self, name: &str) -> Option<bool> {
        Some(self.regex.as_ref()?.is_match(name))
    }

    fn cant_read(&self) -> Holds {
        Holds::Unsure(format!("Desk can't read its filter {}", self.said))
    }
}

/// Whether `patterns` name `name`: the last that matches it says, one
/// starting with `!` that it is left out.
fn listed_by(patterns: &[Pattern], name: &str) -> Holds {
    if patterns.iter().all(|p| p.out) {
        return Holds::Unsure("a filter only leaves names out".into());
    }
    patterns.iter().fold(Holds::No, |so_far, p| {
        let to = match p.out {
            true => Holds::No,
            false => Holds::Yes,
        };
        match p.matches(name) {
            Some(true) => to,
            Some(false) => so_far,
            // One Desk can't read matters only if it would change it.
            None if so_far == to => so_far,
            None => p.cant_read(),
        }
    })
}

/// Whether any of an ignoring filter's `patterns` matches `name`.
fn ignored_by(patterns: &[Pattern], name: &str) -> Holds {
    patterns
        .iter()
        .map(|p| match p.matches(name).filter(|_| !p.out) {
            Some(true) => Holds::Yes,
            Some(false) => Holds::No,
            None => p.cant_read(),
        })
        .fold(Holds::No, Holds::or)
}

/// GitHub's filter `pattern` as a regular expression, by its cheat sheet:
/// `*` is any run but of `/`, `**` any run at all (and `**/` none too, so
/// that `**/docs` is `docs`), `?` and `+` how often the character before
/// them comes, `[]` one of the letters and digits in it, and `\` the next
/// character itself. None for one written otherwise.
fn regex_of(pattern: &str) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from(r"(?s)\A");
    // Whether what came before is one character `?` or `+` can count.
    let mut countable = false;
    let mut i = 0;
    while i < chars.len() {
        let rest = &chars[i..];
        let (regex, took, counts) = match rest {
            ['*', '*', '*', ..] => return None,
            ['*', '*', '/', ..] if i == 0 || chars[i - 1] == '/' => ("(?:.*/)?".into(), 3, false),
            ['*', '*', ..] => (".*".into(), 2, false),
            ['*', ..] => ("[^/]*".into(), 1, false),
            [c @ ('?' | '+'), ..] if countable => (c.to_string(), 1, false),
            ['?' | '+' | ']', ..] => return None,
            ['[', ..] => {
                let end = rest.iter().position(|c| *c == ']')?;
                let set: String = rest[1..end].iter().collect();
                let plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
                if set.is_empty() || !set.chars().all(plain) {
                    return None;
                }
                (format!("[{set}]"), end + 1, true)
            }
            ['\\', c, ..] => (regex::escape(&c.to_string()), 2, true),
            ['\\'] => return None,
            [c, ..] => (regex::escape(&c.to_string()), 1, true),
            [] => break,
        };
        out.push_str(&regex);
        countable = counts;
        i += took;
    }
    out.push_str(r"\z");
    Some(out)
}

#[cfg(test)]
#[path = "applies_tests.rs"]
pub(crate) mod tests;
