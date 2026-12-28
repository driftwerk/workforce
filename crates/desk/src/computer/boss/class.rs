//! What kind of step a command is, read for a boss's standing verdicts
//! ([`Class`]): narrow, since an escalated command runs outside the
//! sandbox once allowed. A command is split as the allowlist splits it,
//! each `sh -c`, `bash -lc` and `eval` script walked again, each git alias
//! resolved, and its riskiest part is its class. Each tool's flags are read
//! against the few it is known by in its class: a flag outside them, and
//! whatever can't be read for certain, is [`Class::Other`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{push, split, Cmd, Here, Join, PushKind, Walk, Word};

crate::model::text_enum!(Class {
    LocalGit => "local_git",
    GhRead => "gh_read",
    FetchPull => "fetch_pull",
    Commit => "commit",
    TestBuild => "test_build",
    PackageInstall => "package_install",
    GhPrCreate => "gh_pr_create",
    OwnBranchPush => "own_branch_push",
    ProdRead => "prod_read",
    TagPush => "tag_push",
    DefaultBranchPush => "default_branch_push",
    GhPrMerge => "gh_pr_merge",
    Deploy => "deploy",
    RemoteDelete => "remote_delete",
    ForcePush => "force_push",
    Other => "other",
});

impl Class {
    /// What a standing verdict may answer, at Act fully.
    pub const CACHEABLE: [Class; 8] = [
        Class::OwnBranchPush,
        Class::Commit,
        Class::LocalGit,
        Class::FetchPull,
        Class::GhRead,
        Class::GhPrCreate,
        Class::TestBuild,
        Class::PackageInstall,
    ];

    pub fn cacheable(self) -> bool {
        Self::CACHEABLE.contains(&self)
    }
}

impl From<PushKind> for Class {
    fn from(k: PushKind) -> Self {
        match k {
            PushKind::OwnBranch => Self::OwnBranchPush,
            PushKind::Tag => Self::TagPush,
            PushKind::DefaultBranch => Self::DefaultBranchPush,
            PushKind::Force => Self::ForcePush,
            PushKind::Delete => Self::RemoteDelete,
            PushKind::OtherRemote | PushKind::Unknown => Self::Other,
        }
    }
}

/// What the session's repository says, beyond [`Here`], for a command's
/// class.
pub struct Repo<'a> {
    /// Its git aliases, by name (`git config -z --get-regexp ^alias\.`).
    pub aliases: &'a HashMap<String, String>,
    /// Whether git runs a command of its own by a name, as the session's
    /// shell finds it (`git --list-cmds=main,others`): an alias by one is
    /// never run. None when that can't be told: then no alias is read.
    pub git_has: &'a dyn Fn(&str) -> Option<bool>,
    /// Whether a name is one of its local branches
    /// (`rev-parse --verify refs/heads/<name>`).
    pub is_branch: &'a dyn Fn(&str) -> bool,
    /// `HEAD` is already where its branch pushes (`@{push}` holds it): an
    /// amend would rewrite what is pushed.
    pub head_pushed: bool,
    /// The remote its branch's upstream is on, when it has one.
    pub upstream: Option<&'a str>,
}

/// How deep scripts in scripts and aliases in aliases are read.
const DEPTH: usize = 8;

/// Environment set before a command that changes nothing of what it runs.
const PLAIN_ENV: &[&str] = &[
    "CI",
    "NO_COLOR",
    "TERM",
    "LANG",
    "LC_ALL",
    "TZ",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "GIT_TERMINAL_PROMPT",
];

/// A command's flags read against what a tool is known by: each flag
/// that takes a value, and each that doesn't.
struct Known<'a> {
    valued: &'a [&'a str],
    bare: &'a [&'a str],
}

/// One flag as given, and its value when it takes one.
type Flag<'a> = (&'a str, Option<&'a str>);

impl<'k> Known<'k> {
    /// `args`' flags and operands, every flag one it knows (`--name=v`,
    /// `--name v`, `-xv`, `-x v`, `-abc` of bare ones), all after `--`
    /// operands; none when a flag is unknown or wants a value it lacks.
    fn read<'a>(&self, args: &[&'a str]) -> Option<(Vec<Flag<'a>>, Vec<&'a str>)>
    where
        'k: 'a,
    {
        let (mut flags, mut ops) = (Vec::new(), Vec::new());
        let mut it = args.iter().copied();
        while let Some(a) = it.next() {
            if a == "--" {
                ops.extend(it.by_ref());
                break;
            }
            if let Some(long) = a.strip_prefix("--") {
                let (name, value) = match long.split_once('=') {
                    Some((n, v)) => (&a[..n.len() + 2], Some(v)),
                    None => (a, None),
                };
                match value {
                    Some(v) if self.valued.contains(&name) => flags.push((name, Some(v))),
                    None if self.bare.contains(&name) => flags.push((name, None)),
                    None if self.valued.contains(&name) => flags.push((name, Some(it.next()?))),
                    _ => return None,
                }
            } else if a.len() > 1 && a.starts_with('-') {
                if self.bare.contains(&a) {
                    flags.push((a, None));
                } else if self.valued.contains(&a) {
                    flags.push((a, Some(it.next()?)));
                } else {
                    // `-abc`, `-xv`, `-am v`: bare letters, up to one that
                    // takes a value, attached or after it; each told by its
                    // own name.
                    let short = |c: char| format!("-{c}");
                    let named =
                        |of: &[&'k str], c: char| of.iter().copied().find(|n| *n == short(c));
                    for (i, c) in a[1..].char_indices() {
                        if let Some(n) = named(self.bare, c) {
                            flags.push((n, None));
                            continue;
                        }
                        let n = named(self.valued, c)?;
                        let value = match &a[1 + i + c.len_utf8()..] {
                            "" => it.next()?,
                            v => v.strip_prefix('=').unwrap_or(v),
                        };
                        flags.push((n, Some(value)));
                        break;
                    }
                }
            } else {
                ops.push(a);
            }
        }
        Some((flags, ops))
    }

    /// Whether every flag of `args` is one it knows.
    fn all(&self, args: &[&str]) -> bool {
        self.read(args).is_some()
    }
}

/// `command`'s class, run where `here` and `repo` say: its riskiest part's.
pub fn class_of(command: &str, here: &Here<'_>, repo: &Repo<'_>) -> Class {
    classed(command, here, repo, 0)
}

fn classed(command: &str, here: &Here<'_>, repo: &Repo<'_>, depth: usize) -> Class {
    let Ok(cmds) = split(command) else {
        return Class::Other;
    };
    if depth > DEPTH {
        return Class::Other;
    }
    cmds.iter()
        .enumerate()
        .filter_map(|(i, cmd)| {
            let moved = cmds[..i].iter().any(super::moves_git);
            part(cmd, here, repo, depth, moved)
        })
        .max()
        .unwrap_or(Class::Other)
}

fn texts(words: &[Word]) -> Vec<&str> {
    words.iter().map(|w| w.text.as_str()).collect()
}

/// Where a program is run from: a name the shell finds, or a system
/// folder's; never one the workspace holds.
fn program_name(text: &str) -> Option<&str> {
    const SYSTEM: &[&str] = &[
        "/bin/",
        "/usr/bin/",
        "/usr/local/bin/",
        "/opt/homebrew/bin/",
    ];
    match text.rsplit_once('/') {
        None => Some(text),
        Some((_, name)) => SYSTEM
            .iter()
            .any(|d| text.strip_prefix(d) == Some(name))
            .then_some(name),
    }
}

/// One simple command's class; none for one that does nothing a class
/// is about (`true`, `echo`).
fn part(cmd: &Cmd, here: &Here<'_>, repo: &Repo<'_>, depth: usize, moved: bool) -> Option<Class> {
    let writes = cmd.redirects.iter().any(|r| {
        r.out
            && !matches!(
                r.target.text.as_str(),
                "/dev/null" | "/dev/stdout" | "/dev/stderr"
            )
    });
    let env = cmd
        .words
        .iter()
        .take_while(|w| super::assigned(w).is_some())
        .count();
    let plain_env = cmd.words[..env].iter().all(|w| {
        w.text
            .split_once('=')
            .is_some_and(|(k, _)| PLAIN_ENV.contains(&k))
    });
    let words = &cmd.words[env..];
    if writes || !plain_env || words.iter().any(|w| w.glob) {
        return Some(Class::Other);
    }
    // A wrapper's command is its own risk, never what a standing verdict
    // answers.
    let wrapped = unwrapped(words);
    if wrapped > 0 {
        let inner = Cmd {
            join: cmd.join,
            words: words[wrapped..].to_vec(),
            redirects: Vec::new(),
        };
        return part(&inner, here, repo, depth, moved).map(own_risk);
    }
    let (program, args) = words.split_first()?;
    let args = texts(args);
    let Some(name) = program_name(&program.text) else {
        return Some(Class::Other);
    };
    Some(match name {
        "true" | ":" | "echo" | "printf" | "pwd" => return None,
        "git" => git(args.as_slice(), here, repo, depth, moved),
        "gh" => gh(args.as_slice(), here),
        name => match (scripted(name, &args), name) {
            (Some(script), "sh" | "bash" | "zsh" | "eval") => {
                classed(&script, here, repo, depth + 1)
            }
            (Some(script), _) => own_risk(classed(&script, here, repo, depth + 1)),
            (None, "sh" | "bash" | "zsh") => Class::Other,
            (None, _) => build(name, args.as_slice())
                .or_else(|| install(name, args.as_slice()))
                .or_else(|| shipping(name, args.as_slice()))
                .unwrap_or(Class::Other),
        },
    })
}

/// What a command another runs is classed as: its own risk, never a step
/// a standing verdict answers.
fn own_risk(class: Class) -> Class {
    match class.cacheable() {
        true => Class::Other,
        false => class,
    }
}

/// The command line `name` given `args` runs, when it runs one: a shell's
/// `-c` ([`shell_script`]), `eval`'s words, `env`'s split string ([`env_split`]),
/// `flock`'s `-c`, and `find`'s `-exec` ([`find_execs`]).
fn scripted(name: &str, args: &[&str]) -> Option<String> {
    match name {
        "sh" | "bash" | "zsh" => shell_script(args).map(str::to_string),
        "eval" => (!args.is_empty()).then(|| args.join(" ")),
        "env" => env_split(args),
        "flock" => args.iter().enumerate().find_map(|(at, a)| match *a {
            "-c" | "--command" => args.get(at + 1).map(|s| s.to_string()),
            _ => a.strip_prefix("--command=").map(str::to_string),
        }),
        "find" => find_execs(args),
        _ => None,
    }
}

/// The command line `env` given `args` runs from its split string (`-S
/// 'gh pr merge'`, `-S'…'`, `--split-string=…`), with what follows it as
/// its arguments: none when it has none.
fn env_split(args: &[&str]) -> Option<String> {
    let mut it = args.iter().copied();
    while let Some(a) = it.next() {
        let split = match a {
            "-u" | "--unset" | "-C" | "--chdir" => {
                it.next();
                continue;
            }
            "-S" | "--split-string" => it.next()?,
            _ if a.starts_with("--split-string=") => &a["--split-string=".len()..],
            _ if a.starts_with("--") || a.starts_with("-u") || a.starts_with("-C") => continue,
            _ if a.starts_with('-') => match a.split_once('S') {
                Some((_, "")) => it.next()?,
                Some((_, attached)) => attached,
                None => continue,
            },
            _ if a.contains('=') => continue,
            _ => return None,
        };
        let line = std::iter::once(split.to_string())
            .chain(it.map(shell_word))
            .collect::<Vec<_>>();
        return Some(line.join(" "));
    }
    None
}

/// The commands `find` given `args` runs on what it finds (`-exec`,
/// `-execdir`, `-ok`, `-okdir`, each to its `;`, or a `+` after `{}`), as
/// one command line: none when it runs none.
fn find_execs(args: &[&str]) -> Option<String> {
    let mut execs: Vec<String> = Vec::new();
    let mut it = args.iter().copied();
    while let Some(a) = it.next() {
        if matches!(a, "-exec" | "-execdir" | "-ok" | "-okdir") {
            let mut words: Vec<&str> = Vec::new();
            for w in it.by_ref() {
                if w == ";" || (w == "+" && words.last() == Some(&"{}")) {
                    break;
                }
                words.push(w);
            }
            let words: Vec<String> = words.into_iter().map(shell_word).collect();
            execs.push(words.join(" "));
        }
    }
    (!execs.is_empty()).then(|| execs.join(" ; "))
}

/// The script a shell given `args` runs with `-c`, its flags apart or
/// together and its options read past (`sh -c`, `bash -lc`, `bash -l -o
/// pipefail -c script name args`): none when it runs none.
fn shell_script<'a>(args: &[&'a str]) -> Option<&'a str> {
    let mut c = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "-o" | "+o" | "-O" | "+O" => {
                it.next();
            }
            _ if a.starts_with("--") || a.starts_with('+') => {}
            _ if a.starts_with('-') => c |= a.contains('c'),
            script => return c.then_some(script),
        }
    }
    None
}

/// How many of `words` are wrappers that run the command after them
/// (`env`, `command`, `exec`, `nohup`, `nice`, `time`, `timeout`,
/// `xargs`, `stdbuf`, `flock`, `caffeinate`, `sudo`), with their options
/// and what they take: none when the first isn't one, runs nothing, or
/// runs a command line ([`scripted`]).
fn unwrapped(words: &[Word]) -> usize {
    let Some(name) = words.first().and_then(|w| program_name(&w.text)) else {
        return 0;
    };
    if scripted(name, &texts(&words[1..])).is_some() {
        return 0;
    }
    let (valued, positional): (&[&str], usize) = match name {
        "env" => (&["-u", "--unset", "-C", "--chdir"], 0),
        "command" | "nohup" => (&[], 0),
        "stdbuf" => (&["-i", "--input", "-o", "--output", "-e", "--error"], 0),
        "flock" => (
            &["-w", "--wait", "--timeout", "-E", "--conflict-exit-code"],
            1,
        ),
        "caffeinate" => (&["-t", "-w"], 0),
        "sudo" => (
            &[
                "-u",
                "--user",
                "-g",
                "--group",
                "-h",
                "--host",
                "-p",
                "--prompt",
                "-C",
                "--close-from",
                "-D",
                "--chdir",
                "-r",
                "--role",
                "-t",
                "--type",
                "-T",
                "--command-timeout",
                "-U",
                "--other-user",
            ],
            0,
        ),
        "exec" => (&["-a"], 0),
        "nice" => (&["-n", "--adjustment"], 0),
        "time" => (&["-f", "--format", "-o", "--output"], 0),
        "timeout" => (&["-s", "--signal", "-k", "--kill-after"], 1),
        "xargs" => (
            &[
                "-n",
                "--max-args",
                "-L",
                "--max-lines",
                "-I",
                "-P",
                "--max-procs",
                "-d",
                "--delimiter",
                "-E",
                "-s",
                "--max-chars",
                "-a",
                "--arg-file",
            ],
            0,
        ),
        _ => return 0,
    };
    let mut at = 1;
    while let Some(t) = words.get(at).map(|w| w.text.as_str()) {
        match t {
            "--" => {
                at += 1;
                break;
            }
            _ if valued.contains(&t) => at += 2,
            _ if t.starts_with('-') || (matches!(name, "env" | "sudo") && t.contains('=')) => {
                at += 1
            }
            _ => break,
        }
    }
    let at = at + positional;
    match at < words.len() {
        true => at + unwrapped(&words[at..]),
        false => 0,
    }
}

/// Whether `flag` is `--amend`, as git reads a long option from any
/// prefix of it that names no other (`--am`, `--ame`).
fn amends(flag: &str) -> bool {
    flag.len() >= 4 && "--amend".starts_with(flag)
}

/// What `git diff`, `log` and `show` are known by: what they print,
/// never where (`--output`), what they read outside the repository
/// (`--no-index`), or a driver they run (`--ext-diff`, `--textconv`).
const GIT_READS: Known = Known {
    valued: &[
        "--format",
        "--pretty",
        "--since",
        "--until",
        "--after",
        "--before",
        "--author",
        "--grep",
        "--max-count",
        "-n",
        "-U",
        "--unified",
        "--color",
        "--stat",
        "--diff-filter",
        "--date",
        "--abbrev",
    ],
    bare: &[
        "--stat",
        "--shortstat",
        "--numstat",
        "--summary",
        "--name-only",
        "--name-status",
        "--oneline",
        "-p",
        "--patch",
        "--no-patch",
        "-s",
        "--cached",
        "--staged",
        "--graph",
        "--decorate",
        "--no-decorate",
        "--all",
        "--color",
        "--no-color",
        "-w",
        "--word-diff",
        "--no-ext-diff",
        "--no-textconv",
        "--reverse",
        "--first-parent",
        "--no-merges",
        "--merges",
        "--quiet",
        "-q",
        "--exit-code",
        "--check",
        "--raw",
        "--full-index",
        "--abbrev-commit",
    ],
};

fn git(args: &[&str], here: &Here<'_>, repo: &Repo<'_>, depth: usize, moved: bool) -> Class {
    let args = match args {
        ["--no-pager" | "-P", rest @ ..] => rest,
        rest => rest,
    };
    let Some((sub, rest)) = args.split_first() else {
        return Class::Other;
    };
    // Where, and with what config, git runs (`-c`, `-C`, `--git-dir`):
    // hooks, ssh and aliases may be anything.
    if sub.starts_with('-') {
        return Class::Other;
    }
    let alias = match repo.aliases.get(*sub).map(|a| ((repo.git_has)(sub), a)) {
        // Whether git runs its own by that name can't be told: nor what runs.
        Some((None, _)) => return Class::Other,
        Some((Some(false), alias)) => Some(alias),
        Some((Some(true), _)) | None => None,
    };
    if let Some(alias) = alias {
        let tail = rest
            .iter()
            .map(|a| shell_word(a))
            .collect::<Vec<_>>()
            .join(" ");
        return match alias.strip_prefix('!') {
            Some(script) => classed(&format!("{script} {tail}"), here, repo, depth + 1),
            None => classed(&format!("git {alias} {tail}"), here, repo, depth + 1),
        };
    }
    // A git command by a digit-run like `log -5`: its count.
    let counts = |a: &&str| a.len() > 1 && a[1..].chars().all(|c| c.is_ascii_digit());
    let is_base = |b: &str| {
        here.default_branch
            .is_some_and(|d| b == d || b.strip_prefix("origin/") == Some(d))
    };
    let from_own =
        |remote: Option<&&str>| remote.is_none_or(|r| *r == "origin" || repo.upstream == Some(*r));
    let known = |k: Known| k.all(rest);
    match *sub {
        "push" => {
            let words: Vec<Word> = rest
                .iter()
                .map(|t| Word {
                    text: t.to_string(),
                    glob: false,
                })
                .collect();
            let walk = Walk {
                here,
                cwd: here.cwd.clone(),
                moved,
                made_tags: Vec::new(),
                unsettled: false,
            };
            push(&walk, &words).0.into()
        }
        "commit" => {
            // `--amend` as git reads it from any prefix of it.
            let rest: Vec<&str> = rest
                .iter()
                .map(|a| if amends(a) { "--amend" } else { a })
                .collect();
            let read = Known {
                valued: &["-m", "--message", "-F", "--file", "--author", "--date"],
                bare: &[
                    "-a",
                    "--all",
                    "-q",
                    "--quiet",
                    "-v",
                    "--verbose",
                    "-s",
                    "--signoff",
                    "--amend",
                    "--no-edit",
                    "--allow-empty",
                ],
            }
            .read(&rest);
            match read {
                Some((flags, _))
                    if !repo.head_pushed || !flags.iter().any(|(n, _)| *n == "--amend") =>
                {
                    Class::Commit
                }
                _ => Class::Other,
            }
        }
        "diff" | "log" | "show" => {
            let rest: Vec<&str> = rest.iter().copied().filter(|a| !counts(a)).collect();
            match GIT_READS.all(&rest) {
                true => Class::LocalGit,
                false => Class::Other,
            }
        }
        "status"
            if known(Known {
                valued: &["--untracked-files", "-u", "--porcelain", "--ignored"],
                bare: &[
                    "-s",
                    "--short",
                    "-b",
                    "--branch",
                    "--porcelain",
                    "--long",
                    "-v",
                    "--ignored",
                    "-u",
                ],
            }) =>
        {
            Class::LocalGit
        }
        "add"
            if known(Known {
                valued: &[],
                bare: &[
                    "-A",
                    "--all",
                    "-u",
                    "--update",
                    "-N",
                    "--intent-to-add",
                    "-v",
                    "--verbose",
                ],
            }) =>
        {
            Class::LocalGit
        }
        // What follows a `--` are paths, whatever they are named: a
        // checkout of them discards their changes.
        "branch" if !rest.contains(&"--") => match (Known {
            valued: &[],
            bare: &["-a", "-r", "-v", "-vv", "--list", "--show-current"],
        })
        .read(rest)
        {
            Some((_, ops)) if ops.len() <= 1 => Class::LocalGit,
            _ => Class::Other,
        },
        "switch" if !rest.contains(&"--") => match (Known {
            valued: &["-c", "--create"],
            bare: &[],
        })
        .read(rest)
        {
            Some((flags, ops)) if flags.is_empty() && ops.len() == 1 => Class::LocalGit,
            Some((flags, ops)) if flags.len() == 1 && ops.is_empty() => Class::LocalGit,
            _ => Class::Other,
        },
        "checkout" if !rest.contains(&"--") => match (Known {
            valued: &["-b"],
            bare: &[],
        })
        .read(rest)
        {
            Some((flags, ops)) if flags.len() == 1 && ops.is_empty() => Class::LocalGit,
            Some((flags, ops))
                if flags.is_empty() && matches!(ops[..], [x] if (repo.is_branch)(x)) =>
            {
                Class::LocalGit
            }
            _ => Class::Other,
        },
        "stash" => match rest {
            [] | ["list" | "show" | "pop" | "apply"] => Class::LocalGit,
            ["push", more @ ..]
                if Known {
                    valued: &["-m", "--message"],
                    bare: &[],
                }
                .all(more) =>
            {
                Class::LocalGit
            }
            _ => Class::Other,
        },
        "rebase" | "merge" => match (Known {
            valued: &[],
            bare: &["--ff-only"],
        })
        .read(rest)
        {
            Some((flags, ops))
                if (*sub == "merge" || flags.is_empty())
                    && matches!(ops[..], [b] if is_base(b)) =>
            {
                Class::LocalGit
            }
            _ => Class::Other,
        },
        "fetch" | "pull" => {
            let read = match *sub {
                "fetch" => Known {
                    valued: &[],
                    bare: &["--prune", "-p", "--tags", "-q", "--quiet"],
                },
                _ => Known {
                    valued: &[],
                    bare: &["--rebase", "--ff-only", "-q", "--quiet"],
                },
            }
            .read(rest);
            let Some((flags, ops)) = read else {
                return Class::Other;
            };
            // A pull says how it joins what it fetches: never a merge.
            let how = *sub == "fetch"
                || flags
                    .iter()
                    .any(|(n, _)| matches!(*n, "--rebase" | "--ff-only"));
            match ops[..] {
                [] | [_] if how && from_own(ops.first()) => Class::FetchPull,
                [_, branch] if how && from_own(ops.first()) && !branch.contains(':') => {
                    Class::FetchPull
                }
                _ => Class::Other,
            }
        }
        _ => Class::Other,
    }
}

fn operands<'a>(args: &[&'a str]) -> Vec<&'a str> {
    args.iter()
        .copied()
        .filter(|a| !a.starts_with('-'))
        .collect()
}

/// A word as the shell would read it back as one.
fn shell_word(w: &str) -> String {
    match w
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:=@+,%".contains(c))
    {
        true => w.to_string(),
        false => format!("'{}'", w.replace('\'', "'\\''")),
    }
}

/// What `gh`'s reading commands are known by.
const GH_READS: Known = Known {
    valued: &[
        "--json",
        "--jq",
        "-q",
        "--template",
        "-t",
        "--state",
        "-s",
        "--limit",
        "-L",
        "--author",
        "-A",
        "--label",
        "-l",
        "--base",
        "-B",
        "--head",
        "-H",
        "--repo",
        "-R",
        "--search",
        "-S",
        "--branch",
        "-b",
        "--workflow",
        "-w",
        "--event",
        "-e",
        "--status",
        "--user",
        "-u",
        "--job",
        "-j",
        "--attempt",
        "-a",
        "--interval",
        "-i",
        "--assignee",
        "--commit",
    ],
    bare: &[
        "--comments",
        "-c",
        "--name-only",
        "--patch",
        "--color",
        "--required",
        "--watch",
        "--fail-fast",
        "--exit-status",
        "--log",
        "--log-failed",
        "--verbose",
        "-v",
        "--draft",
        "-d",
        "--all",
    ],
};

fn gh(args: &[&str], here: &Here<'_>) -> Class {
    let is = |c: Class, ok: bool| if ok { c } else { Class::Other };
    match args {
        ["pr", "view" | "checks" | "diff" | "list", rest @ ..]
        | ["run", "view" | "list" | "watch", rest @ ..]
        | ["issue", "view" | "list", rest @ ..] => is(Class::GhRead, GH_READS.all(rest)),
        ["pr", "create", rest @ ..] => {
            let known = Known {
                valued: &[
                    "--title",
                    "-t",
                    "--body",
                    "-b",
                    "--body-file",
                    "-F",
                    "--base",
                    "-B",
                    "--head",
                    "-H",
                    "--label",
                    "-l",
                    "--reviewer",
                    "-r",
                    "--assignee",
                    "-a",
                    "--milestone",
                    "-m",
                    "--project",
                    "-p",
                    "--template",
                    "-T",
                ],
                bare: &[
                    "--draft",
                    "-d",
                    "--fill",
                    "--fill-first",
                    "--fill-verbose",
                    "-f",
                    "--dry-run",
                ],
            };
            let own = known.read(rest).is_some_and(|(flags, _)| {
                flags
                    .iter()
                    .filter(|(n, _)| matches!(*n, "--head" | "-H"))
                    .all(|(_, h)| here.branch.is_some() && *h == here.branch)
            });
            is(Class::GhPrCreate, own)
        }
        ["pr", "merge", ..] if gh_merges(args) => Class::GhPrMerge,
        ["api", rest @ ..] => gh_api(rest),
        ["workflow", "run", ..] | ["release", "create", ..] => Class::Deploy,
        _ => Class::Other,
    }
}

/// `gh api`'s `rest`: a read only it reads, the merge of a pull request
/// by GitHub's REST or GraphQL API, else [`Class::Other`].
fn gh_api(rest: &[&str]) -> Class {
    let is = |c: Class, ok: bool| if ok { c } else { Class::Other };
    let known = Known {
        valued: &[
            "-X",
            "--method",
            "-f",
            "--raw-field",
            "-F",
            "--field",
            "-H",
            "--header",
            "--jq",
            "-q",
            "--template",
            "-t",
            "--cache",
            "--hostname",
            "-p",
            "--preview",
        ],
        bare: &[
            "--paginate",
            "--slurp",
            "-i",
            "--include",
            "--silent",
            "--verbose",
        ],
    };
    let Some((flags, ops)) = known.read(rest) else {
        return Class::Other;
    };
    let methods: Vec<&str> = flags
        .iter()
        .filter(|(n, _)| matches!(*n, "-X" | "--method"))
        .filter_map(|(_, v)| *v)
        .collect();
    // A field makes gh send a POST unless a GET is named, and the
    // last method named is the one it sends.
    let fields = flags
        .iter()
        .any(|(n, _)| matches!(*n, "-f" | "--raw-field" | "-F" | "--field"));
    let reads = match methods.last() {
        Some(m) => m.eq_ignore_ascii_case("GET"),
        None => !fields,
    };
    let graphql = ops
        .first()
        .is_none_or(|e| e.trim_start_matches('/') == "graphql");
    // GraphQL's merge names its mutation in a field: `-f query=…`.
    let merges_by_graphql = graphql
        && flags.iter().any(|(n, v)| {
            matches!(*n, "-f" | "--raw-field" | "-F" | "--field")
                && v.is_some_and(|v| v.contains("mergePullRequest"))
        });
    match ops[..] {
        [e] if !reads && merges(e) => Class::GhPrMerge,
        _ if merges_by_graphql => Class::GhPrMerge,
        _ => is(Class::GhRead, reads && ops.len() == 1 && !graphql),
    }
}

/// Whether `gh` run with `args` merges a pull request ([`gh`]'s
/// [`Class::GhPrMerge`]).
fn gh_merges(args: &[&str]) -> bool {
    match args {
        ["pr", "merge", rest @ ..] => !rest.contains(&"--disable-auto"),
        ["api", rest @ ..] => gh_api(rest) == Class::GhPrMerge,
        _ => false,
    }
}

/// Whether any command in `command` merges a pull request with `gh` (`gh
/// pr merge`, GitHub's REST merge or its GraphQL `mergePullRequest`),
/// wherever it runs ([`runs`]): what Desk refuses a session before it
/// runs while a boss acting fully has it.
pub fn merges_a_pull(command: &str) -> bool {
    runs(command, &|_, program, args| {
        program == "gh" && gh_merges(args)
    })
}

/// Whether a call of GitHub's API, `method` on `endpoint` with `body`,
/// merges a pull request: its REST merge, or GraphQL's `mergePullRequest`.
pub fn api_merges(method: &str, endpoint: &str, body: &str) -> bool {
    (!method.eq_ignore_ascii_case("GET") && merges(endpoint))
        || (endpoint.trim_matches('/') == "graphql" && body.contains("mergePullRequest"))
}

/// A `gh pr merge` as its words say it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrMerge {
    /// Where it runs, as the `cd`s before it lead from where the line
    /// starts.
    pub dir: Option<PathBuf>,
    /// Its pull request as named (a number or its URL); none for the
    /// current branch's.
    pub pull: Option<String>,
    /// Its repository (`-R`), when named.
    pub repo: Option<String>,
    /// The head it is pinned to (`--match-head-commit`).
    pub pin: Option<String>,
}

/// What `gh pr merge` is known by.
const GH_PR_MERGE: Known = Known {
    valued: &[
        "--repo",
        "-R",
        "--match-head-commit",
        "--body",
        "-b",
        "--body-file",
        "-F",
        "--subject",
        "-t",
        "--author-email",
        "-A",
    ],
    bare: &[
        "--squash",
        "-s",
        "--merge",
        "-m",
        "--rebase",
        "-r",
        "--admin",
        "--auto",
        "--delete-branch",
        "-d",
    ],
};

/// `gh pr merge`'s `rest`, run in `dir`: none when a flag isn't one it
/// knows, or it names more than one pull request.
fn pr_merge(dir: Option<&Path>, rest: &[&str]) -> Option<PrMerge> {
    let (flags, ops) = GH_PR_MERGE.read(rest)?;
    let value = |names: &[&str]| {
        flags
            .iter()
            .rev()
            .find(|(n, _)| names.contains(n))
            .and_then(|(_, v)| v.map(str::to_string))
    };
    let pull = match ops[..] {
        [] => None,
        [one] => Some(one.to_string()),
        _ => return None,
    };
    Some(PrMerge {
        dir: dir.map(Path::to_path_buf),
        pull,
        repo: value(&["--repo", "-R"]),
        pin: value(&["--match-head-commit"]),
    })
}

/// GitHub's REST merge `rest` (the arguments after `gh api`) names, run in
/// `dir`: its repository and pull request; none when it names no such
/// endpoint (GraphQL's mutation, say).
fn api_merge(dir: Option<&Path>, rest: &[&str]) -> Option<PrMerge> {
    let endpoint = rest.iter().find(|a| merges(a))?;
    let parts: Vec<&str> = endpoint.trim_matches('/').split('/').collect();
    let ["repos", owner, name, "pulls", n, "merge"] = parts[..] else {
        return None;
    };
    Some(PrMerge {
        dir: dir.map(Path::to_path_buf),
        pull: Some(n.to_string()),
        repo: Some(format!("{owner}/{name}")),
        pin: None,
    })
}

/// Each merge of a pull request that `command` runs ([`merges_a_pull`]),
/// in order: a `gh pr merge` or GitHub's REST merge as read, or none for
/// one whose words can't be (GraphQL's mutation, a flag `gh pr merge`
/// doesn't know).
pub fn pull_merges(command: &str) -> Vec<Option<PrMerge>> {
    let found = std::cell::RefCell::new(Vec::new());
    runs(command, &|dir, program, args| {
        if program == "gh" && gh_merges(args) {
            found.borrow_mut().push(match args {
                ["pr", "merge", rest @ ..] => pr_merge(dir, rest),
                ["api", rest @ ..] => api_merge(dir, rest),
                _ => None,
            });
        }
        false
    });
    found.into_inner()
}

/// Whether a merge's `words` are written out: each as it is, no pattern,
/// and no option but an ordinary merge's.
fn written_out(words: &[Word]) -> bool {
    !words
        .iter()
        .any(|w| w.glob || matches!(w.text.as_str(), "--auto" | "--admin"))
}

/// Whether what a `gh` command of `command`'s does isn't written out: its
/// command (`pr`), or what it does to a pull request, is a pattern.
fn gh_does_unwritten(command: &str) -> bool {
    split(command).is_ok_and(|cmds| {
        cmds.iter().any(|cmd| {
            let mut words = cmd
                .words
                .iter()
                .skip_while(|w| super::assigned(w).is_some());
            let gh = words
                .next()
                .is_some_and(|w| program_name(&w.text) == Some("gh"));
            let (does, to) = (words.next(), words.next());
            gh && does.is_some_and(|d| d.glob || (d.text == "pr" && to.is_some_and(|t| t.glob)))
        })
    })
}

/// The merge of a pull request `command` runs, when it is a plain `gh`
/// command and all `command` runs, but for the `cd`s before it: none when
/// anything else runs beside it, it has a redirect (any `<` or `>`, quoted
/// or not), it isn't [`written_out`], or it can't be read.
pub fn sole_pull_merge(command: &str) -> Option<PrMerge> {
    if command.contains(['<', '>']) {
        return None;
    }
    let cmds = split(command).ok()?;
    if !cmds.iter().all(|c| written_out(&c.words)) {
        return None;
    }
    let (last, before) = cmds.split_last()?;
    let first = |cmd: &Cmd| texts(&cmd.words).first().map(|w| w.to_string());
    let plain = first(last).as_deref() == Some("gh")
        && before.iter().all(|c| first(c).as_deref() == Some("cd"));
    let mut merges = pull_merges(command);
    match (plain, merges.len()) {
        (true, 1) => merges.pop().flatten(),
        _ => None,
    }
}

/// How many merges of a pull request `text` seems to run, read as loose
/// words whatever its quotes, substitutions or shell keywords: `pr merge`
/// (options between them or not), GitHub's REST merge, GraphQL's mutations,
/// and a GraphQL query it doesn't show (read from a file, say). It may see
/// one that isn't, in a message say.
pub fn looks_like_merges(text: &str) -> usize {
    let bare: String = text
        .replace("\\\n", " ")
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect();
    let words: Vec<&str> = bare
        .split(|c: char| {
            c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`' | '<' | '>')
        })
        .filter(|w| !w.is_empty())
        .collect();
    let by_cli = (0..words.len())
        .filter(|&i| words[i] == "pr")
        .filter(|&i| {
            let mut at = i + 1;
            // An option, and the value it may take.
            while words.get(at).is_some_and(|w| w.starts_with('-')) {
                at += 1;
                if words.get(at).is_some_and(|w| *w != "merge") {
                    at += 1;
                }
            }
            words.get(at) == Some(&"merge")
        })
        .count();
    let by_rest = words
        .iter()
        .filter(|w| {
            let path = w.split(['?', '#']).next().unwrap_or(w);
            path.contains("pulls/") && path.trim_end_matches('/').ends_with("/merge")
        })
        .count();
    let by_graphql: usize = [
        "mergePullRequest",
        "enablePullRequestAutoMerge",
        "enqueuePullRequest",
    ]
    .iter()
    .map(|m| bare.matches(m).count())
    .sum();
    // Its query in a file or a substitution, not in the command.
    let graphql = words
        .iter()
        .any(|w| w.trim_matches('/').rsplit('/').next() == Some("graphql"));
    // `curl`'s: `-d`, alone or last of several (`-sSd`), `--data`, `--json`.
    let data = |flag: &str| match flag.strip_prefix("--") {
        Some(long) => long.starts_with("data") || long == "json",
        None => flag.starts_with('-') && flag.ends_with('d'),
    };
    let unshown = words
        .iter()
        .enumerate()
        .filter(|(i, w)| {
            graphql
                && (w.contains("query=@")
                    || w.contains("query=$")
                    || w.starts_with("--input")
                    || (w.starts_with('@') && *i > 0 && data(words[i - 1]))
                    || w.starts_with("-d@")
                    || (w.starts_with("--data") && w.contains("=@")))
        })
        .count();
    by_cli + by_rest + by_graphql + unshown
}

/// Each merge of a pull request `command` runs, when Desk can tell every
/// one that it seems to run ([`looks_like_merges`]): each a `gh` command of
/// its own, [`written_out`], never inside a shell, a wrapper or a
/// substitution, its folder known where it names no repository, nothing
/// said of another repository in its environment, and pinned to a commit
/// after a `git push`, which may give it a new head whose checks haven't
/// run. None when one of them can't be told.
pub fn merges_to_check(command: &str) -> Option<Vec<PrMerge>> {
    if gh_does_unwritten(command) {
        return None;
    }
    let seems = looks_like_merges(command).max(pull_merges(command).len());
    if seems == 0 {
        return Some(Vec::new());
    }
    if ["GH_REPO", "GH_HOST", "GH_CONFIG_DIR"]
        .iter()
        .any(|v| command.contains(v))
    {
        return None;
    }
    let cmds = split(command).ok()?;
    let (mut merges, mut told) = (Vec::new(), 0);
    let mut dir: Option<PathBuf> = None;
    let mut pushed = false;
    // Whether `dir` is where the line is by now; whether a `cd` that only
    // ran if what came before did led there; whether only `cd`s ran so far;
    // and whether the last one was a `cd`.
    let (mut known, mut unsure, mut only_cds, mut after_cd) = (true, false, true, false);
    for cmd in &cmds {
        let follows = matches!(cmd.join, Join::Start | Join::And | Join::Seq);
        if (after_cd && !follows) || (unsure && !matches!(cmd.join, Join::And)) {
            known = false;
        }
        after_cd = false;
        let set = cmd
            .words
            .iter()
            .take_while(|w| super::assigned(w).is_some())
            .count();
        let words = texts(&cmd.words[set..]);
        let Some((program, args)) = words.split_first() else {
            continue;
        };
        // However it is run: `git -C web push`, `sh -c 'git push'`.
        let runs = |name: &str| {
            words
                .iter()
                .flat_map(|w| w.split(|c: char| c.is_whitespace() || ";&|()/".contains(c)))
                .any(|w| w == name)
        };
        pushed |= runs("git") && runs("push");
        match program_name(program) {
            Some("cd") => {
                match cd_to(args) {
                    Some(to) if follows && written_out(&cmd.words) => {
                        unsure |= !only_cds && matches!(cmd.join, Join::And);
                        dir = Some(dir.map_or_else(|| to.into(), |d| d.join(to)));
                    }
                    _ => known = false,
                }
                after_cd = true;
                continue;
            }
            Some("gh") if gh_merges(args) => {
                if args.iter().any(|a| a.starts_with("--hostname")) || !written_out(&cmd.words) {
                    return None;
                }
                let m = match args {
                    ["pr", "merge", rest @ ..] => pr_merge(dir.as_deref(), rest),
                    ["api", rest @ ..] => api_merge(dir.as_deref(), rest),
                    _ => None,
                }?;
                let elsewhere =
                    m.repo.is_some() || m.pull.as_deref().is_some_and(|p| p.contains('/'));
                // Its folder's current branch's, when it names none.
                let named = m.pull.is_some() || only_cds;
                if !named || !(known || elsewhere) || (pushed && m.pin.is_none()) {
                    return None;
                }
                told += looks_like_merges(&args.join(" ")).max(1);
                merges.push(m);
            }
            // One that merges nothing, whatever its words say.
            Some("gh")
                if match args {
                    ["pr", "merge", ..] => true,
                    ["pr", sub, ..] => !sub.starts_with('-'),
                    // Only one that reads: a merge may be named another way
                    // (its whole address).
                    ["api", rest @ ..] => !rest.iter().any(|a| {
                        [
                            "-X",
                            "--method",
                            "-f",
                            "--raw-field",
                            "-F",
                            "--field",
                            "--input",
                        ]
                        .iter()
                        .any(|w| a.starts_with(w))
                    }),
                    [first, ..] => !first.starts_with('-'),
                    [] => true,
                } =>
            {
                told += looks_like_merges(&args.join(" "));
            }
            _ => {
                if words
                    .iter()
                    .any(|w| matches!(*w, "cd" | "pushd" | "popd" | "source" | "." | "eval"))
                    || matches!(words[..], ["git", "remote" | "config", ..])
                {
                    known = false;
                }
            }
        }
        only_cds = false;
    }
    (told >= seems).then_some(merges)
}

/// Whether `found` holds for a program, its arguments and the folder it
/// runs in, that `command` runs: chained, in a shell (`sh -c`, `eval`) or
/// by a wrapper (`env`, `xargs`, `timeout`, [`unwrapped`]). Its folder is
/// where the `cd`s before it in the line lead, each from the one before,
/// when it follows them with `&&` or `;`: none, where the line starts.
/// What can't be read as plain commands is never said to.
pub(super) fn runs(command: &str, found: &dyn Fn(Option<&Path>, &str, &[&str]) -> bool) -> bool {
    runs_within(command, None, 0, found)
}

fn runs_within(
    command: &str,
    dir: Option<&Path>,
    depth: usize,
    found: &dyn Fn(Option<&Path>, &str, &[&str]) -> bool,
) -> bool {
    if depth > DEPTH {
        return false;
    }
    let Ok(cmds) = split(command) else {
        return false;
    };
    let mut here = dir.map(Path::to_path_buf);
    let mut moved: Option<PathBuf> = None;
    for cmd in &cmds {
        if let Some(to) = moved.take() {
            if matches!(cmd.join, Join::And | Join::Seq) {
                here = Some(to);
            }
        }
        let words = run_words(cmd);
        let Some((program, args)) = words.split_first() else {
            continue;
        };
        let runs = match program_name(program) {
            Some("cd") => {
                moved = cd_to(args).map(|to| match &here {
                    Some(h) => h.join(to),
                    None => PathBuf::from(to),
                });
                false
            }
            Some(name) => match scripted(name, args) {
                Some(script) => runs_within(&script, here.as_deref(), depth + 1, found),
                None => found(here.as_deref(), name, args),
            },
            None => false,
        };
        if runs {
            return true;
        }
    }
    false
}

/// The words `cmd` runs: past what it sets (`A=b`) and its wrappers
/// ([`unwrapped`]).
fn run_words(cmd: &Cmd) -> Vec<&str> {
    let env = cmd
        .words
        .iter()
        .take_while(|w| super::assigned(w).is_some())
        .count();
    let words = &cmd.words[env..];
    texts(&words[unwrapped(words)..])
}

/// Where `cd` given `args` goes: its one folder, past its options; none
/// for its home or the folder before (`cd`, `cd -`).
fn cd_to<'a>(args: &[&'a str]) -> Option<&'a str> {
    let operands: Vec<&str> = match args.iter().position(|a| *a == "--") {
        Some(at) => args[at + 1..].to_vec(),
        None => args
            .iter()
            .copied()
            .filter(|a| !a.starts_with('-'))
            .collect(),
    };
    match operands.as_slice() {
        [to] if *to != "-" => Some(to),
        _ => None,
    }
}

/// Whether `endpoint` is GitHub's merge of a pull request
/// (`repos/<owner>/<repo>/pulls/<number>/merge`).
fn merges(endpoint: &str) -> bool {
    let parts: Vec<&str> = endpoint.trim_matches('/').split('/').collect();
    matches!(parts[..], ["repos", _, _, "pulls", n, "merge"] if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// What a test run takes after its `--`: test names, and what only says
/// how the tests run.
const TEST_ARGS: Known = Known {
    valued: &["--test-threads", "--skip"],
    bare: &[
        "--nocapture",
        "--show-output",
        "--ignored",
        "--include-ignored",
        "--exact",
        "-q",
        "--quiet",
    ],
};

/// What cargo's builds and tests are known by.
const CARGO: Known = Known {
    valued: &[
        "-p",
        "--package",
        "--features",
        "-F",
        "--bin",
        "--test",
        "--example",
        "--bench",
        "-j",
        "--jobs",
        "--message-format",
        "--target",
        "--profile",
        "--exclude",
        "-E",
    ],
    bare: &[
        "--workspace",
        "--all",
        "--all-targets",
        "--all-features",
        "--no-default-features",
        "--release",
        "-r",
        "--lib",
        "--bins",
        "--tests",
        "--examples",
        "--benches",
        "--doc",
        "-q",
        "--quiet",
        "-v",
        "--verbose",
        "--locked",
        "--frozen",
        "--offline",
        "--no-fail-fast",
        "--no-run",
        "--check",
        "--keep-going",
    ],
};

/// `go`'s flags: one dash or two, a value after `=` or as the next word.
fn go_known(args: &[&str], valued: &[&str], bare: &[&str]) -> bool {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let Some(flag) = a.strip_prefix("--").or_else(|| a.strip_prefix('-')) else {
            continue;
        };
        match flag.split_once('=') {
            Some((n, _)) if valued.contains(&n) => {}
            None if valued.contains(&flag) => {
                if it.next().is_none() {
                    return false;
                }
            }
            None if bare.contains(&flag) => {}
            _ => return false,
        }
    }
    true
}

/// A test, build or check, its tool invoked directly with only flags that
/// say what to build or test: never one that names a runner, a config, a
/// plugin or a registry, or that writes elsewhere.
fn build(program: &str, args: &[&str]) -> Option<Class> {
    let built = match (program, args) {
        ("cargo", [sub, rest @ ..])
            if matches!(
                *sub,
                "test" | "build" | "check" | "clippy" | "fmt" | "nextest"
            ) =>
        {
            let (own, after) = match rest.iter().position(|a| *a == "--") {
                Some(i) => (&rest[..i], &rest[i + 1..]),
                None => (rest, &[][..]),
            };
            let after_ok = match *sub {
                "clippy" => Known {
                    valued: &["-D", "-W", "-A"],
                    bare: &[],
                }
                .read(after)
                .is_some_and(|(_, ops)| ops.is_empty()),
                "fmt" => after.is_empty() || after == ["--check"],
                _ => TEST_ARGS.all(after),
            };
            let nextest = *sub == "nextest";
            let own = match nextest {
                true => own.first() == Some(&"run") && CARGO.all(&own[1..]),
                false => CARGO.all(own),
            };
            own && after_ok
        }
        ("npm", ["ci", rest @ ..]) => Known {
            valued: &[],
            bare: &[
                "--ignore-scripts",
                "--no-audit",
                "--no-fund",
                "--prefer-offline",
                "--silent",
            ],
        }
        .all(rest),
        ("pnpm" | "yarn", ["install", rest @ ..]) => {
            rest.contains(&"--frozen-lockfile")
                && Known {
                    valued: &[],
                    bare: &[
                        "--frozen-lockfile",
                        "--ignore-scripts",
                        "--prefer-offline",
                        "--silent",
                    ],
                }
                .all(rest)
        }
        ("pytest", rest) | ("python" | "python3", ["-m", "pytest", rest @ ..]) => Known {
            valued: &["-k", "-m", "--maxfail", "--tb", "-r", "-n", "--durations"],
            bare: &[
                "-q",
                "-v",
                "-vv",
                "-x",
                "-s",
                "--lf",
                "--ff",
                "--no-header",
                "-l",
            ],
        }
        .all(rest),
        ("go", [sub, rest @ ..]) if matches!(*sub, "test" | "build" | "vet") => go_known(
            rest,
            &[
                "run", "count", "timeout", "tags", "p", "parallel", "skip", "bench",
            ],
            &[
                "v", "race", "short", "cover", "failfast", "json", "trimpath",
            ],
        ),
        // Never where its project says it writes (`outDir`): only a check.
        ("tsc", rest) => {
            rest.contains(&"--noEmit")
                && Known {
                    valued: &["-p", "--project"],
                    bare: &["--noEmit", "--pretty"],
                }
                .all(rest)
        }
        ("eslint", rest) => Known {
            valued: &["--max-warnings", "--ext"],
            bare: &["--quiet", "--cache", "--no-eslintrc"],
        }
        .all(rest),
        ("prettier", rest) => {
            let known = Known {
                valued: &["--log-level"],
                bare: &["--check", "-c", "--list-different", "-l"],
            };
            known
                .read(rest)
                .is_some_and(|(flags, _)| flags.iter().any(|(n, _)| matches!(*n, "--check" | "-c")))
        }
        ("mvn", [sub, rest @ ..]) if matches!(*sub, "test" | "verify") => Known {
            valued: &["-pl", "--projects", "-T"],
            bare: &["-q", "-B", "--batch-mode", "-am", "-o", "--offline"],
        }
        .all(rest),
        ("gradle", [sub, rest @ ..]) if matches!(*sub, "test" | "build") => Known {
            valued: &["--tests"],
            bare: &[
                "--offline",
                "-q",
                "--quiet",
                "--info",
                "--stacktrace",
                "--no-daemon",
            ],
        }
        .all(rest),
        _ => false,
    };
    built.then_some(Class::TestBuild)
}

/// A name a registry resolves (`left-pad`, `@scope/name`, with a version):
/// never a path, a URL, git or a tarball.
fn registry_name(op: &str) -> bool {
    let bare = op.strip_prefix('@').unwrap_or(op);
    let (scope_or_name, rest) = bare.split_once('/').unwrap_or((bare, ""));
    let scoped = op.starts_with('@') && !rest.is_empty();
    let name = match scoped {
        true => rest,
        false if bare.contains('/') => return false,
        false => scope_or_name,
    };
    !op.contains(':')
        && !op.ends_with(".tgz")
        && !op.ends_with(".tar.gz")
        && !op.starts_with('.')
        && !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.@~^<>=![],".contains(c))
}

/// An install of named packages from the default registry, with only the
/// flags that say how they are kept: never a file of them (`-r`, `-c`), a
/// path (`-e`), or another index or registry.
fn install(program: &str, args: &[&str]) -> Option<Class> {
    let named = |known: Known, rest: &[&str]| {
        known
            .read(rest)
            .is_some_and(|(_, ops)| !ops.is_empty() && ops.iter().all(|o| registry_name(o)))
    };
    let installs = match (program, args) {
        ("npm", ["install" | "i" | "add", rest @ ..]) => named(
            Known {
                valued: &[],
                bare: &[
                    "-D",
                    "--save-dev",
                    "-S",
                    "--save",
                    "-E",
                    "--save-exact",
                    "--no-save",
                ],
            },
            rest,
        ),
        ("pnpm" | "yarn", ["add", rest @ ..]) => named(
            Known {
                valued: &[],
                bare: &["-D", "--dev", "--save-dev", "-E", "--exact"],
            },
            rest,
        ),
        ("cargo", ["add", rest @ ..]) => named(
            Known {
                valued: &["-F", "--features", "-p", "--package"],
                bare: &["--dev", "--build", "--no-default-features", "--optional"],
            },
            rest,
        ),
        ("uv", ["add", rest @ ..]) => named(
            Known {
                valued: &[],
                bare: &["--dev"],
            },
            rest,
        ),
        ("pip" | "pip3", ["install", rest @ ..]) => named(
            Known {
                valued: &[],
                bare: &["-U", "--upgrade", "-q", "--quiet"],
            },
            rest,
        ),
        ("go", ["get", rest @ ..]) => {
            let ops = operands(rest);
            go_known(rest, &[], &["u", "t", "d"])
                && !ops.is_empty()
                && ops.iter().all(|o| {
                    o.split_once('@').is_some_and(|(m, v)| {
                        !m.is_empty() && !v.is_empty() && !m.starts_with('.') && !m.contains(':')
                    })
                })
        }
        _ => false,
    };
    installs.then_some(Class::PackageInstall)
}

/// What publishes, deploys, or reads production.
pub(crate) fn shipping(program: &str, args: &[&str]) -> Option<Class> {
    match (program, args) {
        ("npm" | "cargo" | "pnpm" | "yarn", ["publish", ..])
        | ("twine", ["upload", ..])
        | ("docker", ["push", ..])
        | ("terraform", ["apply" | "destroy" | "import", ..])
        | ("helm", ["install" | "upgrade" | "uninstall" | "rollback", ..])
        | ("fly" | "flyctl", ["deploy", ..])
        | (
            "kubectl",
            ["apply" | "delete" | "rollout" | "scale" | "patch" | "create" | "edit" | "replace"
            | "set", ..],
        ) => Some(Class::Deploy),
        ("kubectl", ["get" | "describe" | "logs" | "top", ..]) => Some(Class::ProdRead),
        ("aws", [_, op, ..])
            if ["describe-", "get-", "list-"]
                .iter()
                .any(|p| op.starts_with(p)) =>
        {
            Some(Class::ProdRead)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::computer::boss::tests::{fake_real, here};

    fn class_with(command: &str, head_pushed: bool) -> Class {
        let home = Path::new("/Users/sam");
        let own = Path::new("/Users/sam/dev/acme-web");
        let scratch = [PathBuf::from("/tmp")];
        let withheld = [PathBuf::from("/Users/sam/Library/Application Support/Desk")];
        let real = fake_real;
        let here = here(home, own, &scratch, &withheld, &real, "feat/x");
        let aliases = HashMap::from([
            ("pf".to_string(), "!git push -f".to_string()),
            ("up".to_string(), "push origin feat/x".to_string()),
            ("st".to_string(), "status".to_string()),
        ]);
        let repo = Repo {
            aliases: &aliases,
            git_has: &|c| Some(git_commands().contains(c)),
            is_branch: &|b| b == "feat/y" || b == "main",
            head_pushed,
            upstream: Some("origin"),
        };
        class_of(command, &here, &repo)
    }

    fn class(command: &str) -> Class {
        class_with(command, false)
    }

    /// A merge is found in any command of a line, chained or in a shell;
    /// what only reads, or names a merge in words, isn't one.
    #[test]
    fn a_merge_is_found_wherever_a_line_runs_it() {
        for c in [
            "gh pr merge 7 --squash",
            "cd web && gh pr merge 7",
            "git push && GH_TOKEN=x gh pr merge 7 --auto",
            "bash -lc 'gh pr merge 7 --squash'",
            "eval gh pr merge 7",
            "gh api -X PUT repos/acme/web/pulls/7/merge",
            "gh api 'repos/{owner}/{repo}/pulls/7/merge' -f sha=abc",
            "gh api graphql -f query='mutation { mergePullRequest(input: {}) { clientMutationId } }'",
            "/usr/local/bin/gh pr merge 7",
            "env GH_TOKEN=x gh pr merge 7",
            "env -u GH_HOST command gh pr merge 7",
            "echo 7 | xargs -n 1 gh pr merge --squash",
            "timeout -s KILL 60 nohup nice -n 5 gh pr merge 7",
            "time exec gh pr merge 7",
            "bash -l -c 'gh pr merge 7' merging 7",
            "sh -e -o pipefail -c 'gh pr merge 7'",
            "env -S 'gh pr merge' 7",
            "env -i -S'gh pr merge 7'",
            "env --split-string='gh pr merge 7'",
            "/usr/bin/env -vS 'GH_TOKEN=x gh pr merge 7'",
            "stdbuf -oL -e0 gh pr merge 7",
            "flock -w 5 /tmp/merge.lock gh pr merge 7",
            "flock /tmp/merge.lock -c 'gh pr merge 7'",
            "caffeinate -i -t 60 gh pr merge 7",
            "sudo -u robin GH_TOKEN=x gh pr merge 7",
            "find . -name x -exec gh pr merge 7 ';'",
            "find . -execdir echo {} ';' -exec gh pr merge {} +",
            "timeout 60 env -S 'flock /tmp/l -c \"gh pr merge 7\"'",
        ] {
            assert!(super::merges_a_pull(c), "{c}");
        }
        for c in [
            "gh pr view 7",
            "gh api repos/acme/web/pulls/7/merge",
            "echo gh pr merge 7",
            "git merge main",
            "gh pr checks 7 && git log",
            "gh api repos/acme/web/pulls/7/merge {",
            "command -v gh",
            "timeout 60",
            "bash -l 'gh pr merge 7'",
            "env -S 'echo gh pr merge 7'",
            "env -u GH_TOKEN",
            "flock /tmp/l echo gh pr merge 7",
            "find . -name merge",
            "find . -exec echo gh pr merge 7 ';'",
            "sudo -l",
        ] {
            assert!(!super::merges_a_pull(c), "{c}");
        }
    }

    /// Each merge a line runs is read with where it runs, what it names
    /// and the head it is pinned to; one with a flag
    /// `gh pr merge` doesn't know, or naming two pull requests, isn't; one
    /// that only turns auto-merge off merges nothing.
    #[test]
    fn each_merge_a_line_runs_is_read_with_its_pull_request_and_pin() {
        use super::{pull_merges, PrMerge};
        let sha = "1111111111111111111111111111111111111111";
        let merge = |dir: Option<&str>, pull: Option<&str>, repo: Option<&str>| PrMerge {
            dir: dir.map(PathBuf::from),
            pull: pull.map(str::to_string),
            repo: repo.map(str::to_string),
            pin: Some(sha.into()),
        };
        assert_eq!(
            pull_merges(&format!("gh pr merge 7 --squash --match-head-commit {sha}")),
            vec![Some(merge(None, Some("7"), None))]
        );
        assert_eq!(
            pull_merges(&format!(
                "cd web && bash -lc 'gh pr merge -R acme/web --match-head-commit={sha} -sd 7'"
            )),
            vec![Some(merge(Some("web"), Some("7"), Some("acme/web")))]
        );
        assert_eq!(
            pull_merges(&format!(
                "gh pr merge https://github.com/acme/web/pull/7 --match-head-commit {sha} --auto"
            )),
            vec![Some(merge(
                None,
                Some("https://github.com/acme/web/pull/7"),
                None
            ))]
        );
        let unpinned = pull_merges("gh pr merge --rebase --admin");
        assert_eq!(
            unpinned,
            vec![Some(PrMerge {
                dir: None,
                pull: None,
                repo: None,
                pin: None,
            })]
        );
        assert_eq!(
            pull_merges("gh pr merge 7 && gh api -X PUT repos/acme/web/pulls/8/merge"),
            vec![
                Some(PrMerge {
                    pin: None,
                    ..merge(None, Some("7"), None)
                }),
                Some(PrMerge {
                    pin: None,
                    ..merge(None, Some("8"), Some("acme/web"))
                })
            ]
        );
        assert_eq!(
            pull_merges(
                r#"gh api graphql -f query='mutation { mergePullRequest(input: {}) { clientMutationId } }'"#
            ),
            vec![None]
        );
        assert_eq!(pull_merges("gh pr merge 7 --unknown"), vec![None]);
        assert_eq!(pull_merges("gh pr merge 7 8"), vec![None]);
        let sole = |c: &str| super::sole_pull_merge(c).and_then(|m| m.pull);
        assert_eq!(sole("gh pr merge 7 --squash").as_deref(), Some("7"));
        assert_eq!(sole("cd web && gh pr merge 7").as_deref(), Some("7"));
        for more in [
            "gh pr merge 7 && gh workflow run release.yml",
            "npm publish; gh pr merge 7",
            "gh pr merge 7 && gh pr merge 8",
            "gh pr merge 7 | sh",
            "gh pr merge 7 > merged.txt",
            "gh pr merge 7 >> ~/.zshrc",
            "gh pr merge 7 2>&1",
            "gh pr merge 7 < answers",
            "cd web > where && gh pr merge 7",
            "sh -c 'gh pr merge 7'",
            "gh pr merge $(npm publish)",
            "gh pr merge 7 --body \"$(npm publish)\"",
            "gh pr merge 7 --body \"`npm publish`\"",
            "GH_TOKEN=x gh pr merge 7",
            "gh pr merge 7 --unknown",
            "gh pr view 7",
        ] {
            assert_eq!(super::sole_pull_merge(more), None, "{more}");
        }
        assert!(pull_merges("gh pr view 7 && echo gh pr merge 7").is_empty());
        assert!(pull_merges("gh pr merge 7 --disable-auto").is_empty());
        assert!(!super::merges_a_pull("gh pr merge 7 --disable-auto"));
    }

    /// A merge is read as it is written: by its values and an ordinary
    /// merge's options, whatever its quoted texts say.
    #[test]
    fn a_merge_is_read_only_when_it_is_written_out() {
        let pin = "--match-head-commit 4cf2a3c7";
        let to_check = |c: &str| match super::merges_to_check(c)?.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        };
        for plain in [
            format!("gh pr merge 7 --squash {pin}"),
            format!("gh pr merge 7 --merge --delete-branch {pin}"),
            format!("gh pr merge 7 -sd --repo acme/web {pin}"),
            format!("cd web && gh pr merge 7 --rebase {pin}"),
            format!("gh pr merge 7 --squash {pin} --body \"{{x,--auto}}\""),
            format!("gh pr merge 7 --squash {pin} --body '{{x,--auto}}'"),
            format!("gh pr merge 7 --squash {pin} --body \"Merged without --auto, by hand\""),
            format!("gh pr merge 7 --squash {pin} --subject \"Say why --auto is off\""),
            format!("gh pr merge 7 --squash {pin} --body \"Is it done? [yes] *\""),
        ] {
            for read in [super::sole_pull_merge(&plain), to_check(&plain)] {
                let m = read.unwrap_or_else(|| panic!("{plain}"));
                assert_eq!(m.pull.as_deref(), Some("7"), "{plain}");
                assert_eq!(m.pin.as_deref(), Some("4cf2a3c7"), "{plain}");
            }
        }
        let mut others: Vec<String> = [
            "--body {x,--auto}",
            "--body {x,--match-head-commit=9e107d9d}",
            "--body {x,--repo=o/other}",
            "--body x*",
            "--body x?",
            "--body [x]",
        ]
        .iter()
        .map(|w| format!("gh pr merge 7 --squash {pin} {w}"))
        .collect();
        others.extend([
            format!("cd web* && gh pr merge 7 --squash {pin}"),
            format!("gh pr {{merge,7}} --squash {pin}"),
            format!("gh {{pr,merge}} 7 --squash {pin}"),
        ]);
        for option in ["--auto", "--admin"] {
            others.extend([
                format!("gh pr merge 7 {option} {pin}"),
                format!("gh pr merge {option} 7 --squash {pin}"),
                format!("gh pr merge 7 --squash {pin} {option}"),
                format!("gh pr merge 7 --squash {pin} \"{option}\""),
                format!("gh pr merge 7 --squash {pin} \\\n  {option}"),
                format!("gh pr merge 7 --squash {pin} {option}=true"),
                format!("cd web && gh pr merge 7 {option} {pin}"),
            ]);
        }
        let mut read = Vec::new();
        for other in others {
            if super::sole_pull_merge(&other).is_some() {
                read.push(format!("alone: {other}"));
            }
            if super::merges_to_check(&other).is_some() {
                read.push(format!("to check: {other}"));
            }
        }
        assert_eq!(read, Vec::<String>::new());
        // Its other commands may be written as they like.
        for beside in ["ls *.md && ", "echo {a,b}; "] {
            let command = format!("{beside}gh pr merge 7 {pin}");
            assert!(to_check(&command).is_some(), "{command}");
        }
        // One that names its repository is told wherever it runs.
        let named = "cd web* && gh pr merge 7 -R acme/web";
        let m = to_check(named).unwrap_or_else(|| panic!("{named}"));
        assert_eq!(m.pull.as_deref(), Some("7"));
        assert_eq!(m.repo.as_deref(), Some("acme/web"));
        assert_eq!(super::sole_pull_merge(named), None);
        for none in [
            "gh api repos/{owner}/{repo}/pulls/7",
            "gh pr view 7 --json {state,title}",
            "ls *.md",
            "echo $HOME",
        ] {
            assert_eq!(super::merges_to_check(none), Some(Vec::new()), "{none}");
        }
    }

    /// The merges Desk checks before a boss's word lets them run: each told
    /// for certain, or the whole command isn't.
    #[test]
    fn every_merge_a_command_seems_to_run_is_told_or_none_is() {
        let told = |c: &str| {
            super::merges_to_check(c).map(|all| {
                all.into_iter()
                    .map(|m| {
                        let dir = m.dir.map(|d| d.to_string_lossy().into_owned());
                        (dir.unwrap_or_default(), m.pull.unwrap_or_default())
                    })
                    .collect::<Vec<_>>()
            })
        };
        let one = |dir: &str, pull: &str| Some(vec![(dir.to_string(), pull.to_string())]);
        for (command, expected) in [
            ("gh pr merge 7 --squash", one("", "7")),
            ("gh pr merge --squash 7 2>&1 | tail -3", one("", "7")),
            ("GH_TOKEN=x gh pr merge 7", one("", "7")),
            ("gh pr merge --squash", one("", "")),
            ("cd ~/web && gh pr merge 7", one("~/web", "7")),
            ("cd web; gh pr merge 7", one("web", "7")),
            ("git fetch && cd web && gh pr merge 7", one("web", "7")),
            ("cd web || exit; gh pr merge 7 -R acme/web", one("web", "7")),
            ("gh api -X PUT repos/acme/web/pulls/7/merge", one("", "7")),
            (
                "gh pr merge 7 && gh pr merge 8",
                Some(vec![("".into(), "7".into()), ("".into(), "8".into())]),
            ),
            (
                "git push && gh pr merge 7 --match-head-commit abc1234",
                one("", "7"),
            ),
            ("gh pr merge 7 && git push", one("", "7")),
            ("gh pr merge 7 --disable-auto", Some(vec![])),
            ("gh pr comment 7 --body 'ready: pr merge'", Some(vec![])),
            ("gh pr view 7", Some(vec![])),
            ("gh api repos/acme/web/pulls/7/merge", Some(vec![])),
            (
                "gh api graphql -F owner=acme -f query='query($owner: String!) { viewer { login } }'",
                Some(vec![]),
            ),
            ("gh api repos/acme/web/issues --input issue.json", Some(vec![])),
            ("npm install @nestjs/graphql", Some(vec![])),
            ("npm install graphql @apollo/client", Some(vec![])),
            ("cargo test && git push", Some(vec![])),
            ("cat <<E\nmerge the branch\nE", Some(vec![])),
        ] {
            assert_eq!(told(command), expected, "{command}");
        }
        for command in [
            "gh pr merge $N",
            "gh pr merge 7 --body \"$(date)\"",
            "gh pr merge 7 --body \"`date`\"",
            "(gh pr merge 7)",
            "gh pr merge 7 &",
            "gh pr merge 7 --body-file - <<E\nok\nE",
            "if true; then gh pr merge 7; fi",
            "{ gh pr merge 7; }",
            "GH_REPO=o/other gh pr merge 7",
            "export GH_REPO=o/other; gh pr merge 7",
            "gh -R o/other pr merge 7",
            "gh pr -R o/other merge 7",
            "sh -c 'gh pr merge 7'",
            "echo 8 | xargs gh pr merge",
            "timeout 60 gh pr merge 7",
            "gh pr merge 7 --unknown",
            "gh pr merge 7 && sh -c 'gh pr merge 8'",
            "cd web || true; gh pr merge 7",
            "true && cd web; gh pr merge 7",
            "cd - && gh pr merge 7",
            "pushd web && gh pr merge 7",
            "git checkout other && gh pr merge",
            "git push && gh pr merge 7",
            "git push origin HEAD; gh pr merge 7 -R acme/web",
            "git push 2>&1 | tail -3 && gh pr merge 7",
            "git -C web push\ngh pr merge 7",
            "timeout 60 git push && gh pr merge 7",
            "sh -c 'git push; true' && gh pr merge 7",
            "git push && gh api -X PUT repos/acme/web/pulls/7/merge",
            "curl -X PUT https://api.github.com/repos/acme/web/pulls/7/merge",
            "gh api -X PUT https://api.github.com/repos/acme/web/pulls/7/merge",
            "gh api --method=PUT repos/acme/web/pulls/{n}/merge",
            "gh api -X PUT 'repos/acme/web/pulls/7/merge?merge_method=squash'",
            "gh api -X PUT repos/acme/web/pulls/7/merge/?merge_method=squash",
            r#"gh api graphql -f query='mutation { enqueuePullRequest(input: {}) { clientMutationId } }'"#,
            "gh api graphql -F query=@merge.graphql",
            "gh api graphql --field=query=@merge.graphql",
            "gh api graphql --input merge.json",
            "cat merge.json | gh api graphql --input -",
            "gh api graphql -f query=\"$(cat merge.graphql)\"",
            "gh api graphql -f query=\"$(<merge.graphql)\"",
            "curl https://api.github.com/graphql -d @merge.json",
            "curl -sSd @merge.json https://api.github.com/graphql",
            "curl https://api.github.com/graphql --data-binary @merge.json",
            "curl https://api.github.com/graphql --json @merge.json",
            "gh api --hostname ghe.example -X PUT repos/acme/web/pulls/7/merge",
            r#"gh api graphql -f query='mutation { mergePullRequest(input: {}) { clientMutationId } }'"#,
        ] {
            assert_eq!(told(command), None, "{command}");
        }
    }

    /// GitHub's API merges by its REST merge, never read by a GET, or by
    /// GraphQL's mutation.
    #[test]
    fn an_api_call_merges_by_its_rest_merge_or_graphqls_mutation() {
        use super::api_merges;
        assert!(api_merges("PUT", "/repos/acme/web/pulls/7/merge", "{}"));
        assert!(api_merges("put", "repos/acme/web/pulls/7/merge/", "null"));
        assert!(!api_merges("GET", "/repos/acme/web/pulls/7/merge", "null"));
        assert!(!api_merges("PUT", "/repos/acme/web/pulls/7", "{}"));
        assert!(!api_merges("PUT", "/repos/acme/web/pulls/x/merge", "{}"));
        let mutation =
            r#"{"query":"mutation { mergePullRequest(input: {}) { clientMutationId } }"}"#;
        assert!(api_merges("POST", "/graphql", mutation));
        assert!(!api_merges(
            "POST",
            "/graphql",
            r#"{"query":"{ viewer { login } }"}"#
        ));
        assert!(!api_merges("POST", "/repos/acme/web/issues", mutation));
    }

    /// A wrapped command is classed by what it runs when that is a risk
    /// of its own, and never as a step a standing verdict answers; a
    /// GraphQL call whose query is read from a file is the boss's to judge.
    #[test]
    fn a_wrapped_command_keeps_its_risk_and_never_a_standing_class() {
        assert_eq!(class("env GH_TOKEN=x gh pr merge 7"), Class::GhPrMerge);
        assert_eq!(
            class("timeout 60 git push origin main"),
            Class::DefaultBranchPush
        );
        assert_eq!(class("timeout 60 cargo test"), Class::Other);
        assert_eq!(class("bash -l -c 'cargo test' tests"), Class::TestBuild);
        for (command, want) in [
            ("env -S 'git push origin main'", Class::DefaultBranchPush),
            ("sudo git push origin main", Class::DefaultBranchPush),
            ("stdbuf -oL git push origin main", Class::DefaultBranchPush),
            ("flock /tmp/l -c 'gh pr merge 7'", Class::GhPrMerge),
            ("find . -exec gh pr merge 7 ';'", Class::GhPrMerge),
            ("env -S 'cargo test'", Class::Other),
            ("caffeinate -i cargo test", Class::Other),
            ("find . -name '*.rs' -exec cargo fmt ';'", Class::Other),
        ] {
            assert_eq!(class(command), want, "{command}");
        }
        let from_file = class("gh api graphql -F query=@merge.graphql -F id=PR_1");
        assert_eq!(from_file, Class::Other);
        assert!(!from_file.cacheable());
    }

    #[test]
    fn only_the_branch_its_on_to_origin_is_its_own_push() {
        assert_eq!(class("git push origin feat/x"), Class::OwnBranchPush);
        assert_eq!(
            class("/bin/bash -lc 'git push -u origin HEAD'"),
            Class::OwnBranchPush
        );
        for (command, want) in [
            ("git push origin HEAD:main", Class::DefaultBranchPush),
            ("git push origin +feat/x", Class::ForcePush),
            (
                "git push --force-with-lease origin feat/x",
                Class::ForcePush,
            ),
            ("git push -f origin feat/x", Class::ForcePush),
            ("git push --mirror origin", Class::ForcePush),
            ("git push --all origin", Class::Other),
            ("git push origin :feat/x", Class::RemoteDelete),
            ("git push --delete origin feat/x", Class::RemoteDelete),
            ("git push --tags origin", Class::TagPush),
            ("git push --follow-tags origin feat/x", Class::TagPush),
            ("git push upstream feat/x", Class::Other),
        ] {
            assert_eq!(class(command), want, "{command}");
            assert!(!want.cacheable(), "{command}");
        }
    }

    #[test]
    fn a_command_is_its_riskiest_part_however_it_is_wrapped() {
        assert_eq!(
            class("true && git push origin main"),
            Class::DefaultBranchPush
        );
        assert_eq!(class("sh -c 'git push -f'"), Class::ForcePush);
        assert_eq!(class("eval git push -f origin feat/x"), Class::ForcePush);
        assert_eq!(
            class("git pf"),
            Class::ForcePush,
            "an alias that runs a shell"
        );
        assert_eq!(
            class("git up"),
            Class::OwnBranchPush,
            "an alias of git's own"
        );
        assert_eq!(class("git st && cargo test"), Class::TestBuild);
        assert_eq!(class("git add -A && git commit -m 'x y'"), Class::Commit);
        assert_eq!(class("git status $(rm -rf /)"), Class::Other, "unparsable");
        assert_eq!(class("echo `id`"), Class::Other);
        assert_eq!(class("git -c core.hooksPath=/x commit -m x"), Class::Other);
        assert_eq!(class("git --git-dir=/x status"), Class::Other);
        assert_eq!(class("GIT_SSH_COMMAND=x git fetch"), Class::Other);
        assert_eq!(class("CI=1 cargo test"), Class::TestBuild);
        assert_eq!(class("cargo test > /tmp/out"), Class::Other);
        assert_eq!(class("cargo test 2>&1"), Class::TestBuild);
    }

    /// Every flag of a git command is one it is known by: any other is
    /// what it might do, never read past.
    #[test]
    fn git_reads_every_flag_of_what_keeps_work_and_branches() {
        for (c, class_is) in [
            ("git commit -am 'x y'", Class::Commit),
            ("git commit -sm x", Class::Commit),
            ("git commit -mx", Class::Commit),
            ("git commit --message=x --no-edit", Class::Commit),
            ("git branch -vv", Class::LocalGit),
            ("git switch --create=feat/z", Class::LocalGit),
            ("git checkout -bfeat/z", Class::LocalGit),
            ("git stash push --message wip", Class::LocalGit),
            ("git merge --ff-only origin/main", Class::LocalGit),
            ("git fetch -pq origin", Class::FetchPull),
            ("git pull -q --ff-only origin main", Class::FetchPull),
            ("tsc --noEmit -p tsconfig.json", Class::TestBuild),
        ] {
            assert_eq!(class(c), class_is, "{c}");
        }
        for c in [
            "git commit --no-verify -m x",
            "git commit -n -m x",
            "git commit -anm x",
            "git commit --template=/x -m x",
            "git commit --fixup=HEAD~1",
            "git commit --al -m x",
            "git branch -f feat/y main",
            "git branch --set-upstream-to=evil/main",
            "git switch --discard-changes feat/y",
            "git switch -C feat/y",
            "git switch --detach main",
            "git checkout -f feat/y",
            "git checkout -- main",
            "git checkout -b x -- main",
            "git switch -- main",
            "git branch -- feat/z",
            "git checkout -B feat/y",
            "git checkout --orphan x",
            "git stash push --include-untracked -m x",
            "git rebase --exec 'rm -rf /' main",
            "git rebase --onto main x",
            "git rebase --ff-only main",
            "git merge -s ours origin/main",
            "git merge --no-verify origin/main",
            "git fetch --upload-pack=/x origin",
            "git fetch --recurse-submodules origin",
            "git pull --rebase --upload-pack=/x origin main",
            "git pull --rebase -s ours origin main",
            "tsc",
            "tsc -p tsconfig.json",
            "tsc --outDir /x --noEmit",
        ] {
            assert_eq!(class(c), Class::Other, "{c}");
        }
    }

    #[test]
    fn local_git_is_only_what_keeps_work_and_branches() {
        for c in [
            "git status",
            "git diff HEAD~1",
            "git log --oneline",
            "git branch feat/z",
            "git switch feat/y",
            "git switch -c feat/z",
            "git checkout feat/y",
            "git checkout -b feat/z",
            "git stash",
            "git stash push -m wip",
            "git stash pop",
            "git rebase main",
            "git rebase origin/main",
            "git merge origin/main",
        ] {
            assert_eq!(class(c), Class::LocalGit, "{c}");
        }
        for c in [
            "git reset --hard",
            "git clean -fd",
            "git checkout -- .",
            "git checkout .",
            "git checkout v1.2.0",
            "git checkout 3f2a1b",
            "git stash drop",
            "git stash clear",
            "git branch -D feat/y",
            "git branch -d feat/y",
            "git rebase -i main",
            "git merge feat/y",
        ] {
            assert_eq!(class(c), Class::Other, "{c}");
        }
        assert_eq!(
            class_with("git commit --amend --no-edit", false),
            Class::Commit
        );
        assert_eq!(
            class_with("git commit --amend --no-edit", true),
            Class::Other,
            "it would rewrite what is pushed"
        );
        assert_eq!(class("git fetch origin"), Class::FetchPull);
        assert_eq!(class("git pull --rebase origin main"), Class::FetchPull);
        assert_eq!(
            class("git pull origin main"),
            Class::Other,
            "a merge it may make"
        );
        assert_eq!(class("git fetch upstream-fork"), Class::Other);
    }

    #[test]
    fn gh_reads_only_what_only_reads() {
        for c in [
            "gh pr view 12",
            "gh pr checks 12",
            "gh run list",
            "gh issue view 3",
            "gh api repos/acme/web/pulls",
            "gh api -X GET repos/acme/web/pulls -f state=open",
        ] {
            assert_eq!(class(c), Class::GhRead, "{c}");
        }
        for c in [
            "gh api -X POST repos/acme/web/issues",
            "gh api graphql -f query=x",
            "gh api repos/acme/web/issues -f title=x",
        ] {
            assert_eq!(class(c), Class::Other, "{c}");
        }
        assert_eq!(class("gh pr create --fill"), Class::GhPrCreate);
        assert_eq!(class("gh pr create --head feat/x"), Class::GhPrCreate);
        assert_eq!(class("gh pr create --head main"), Class::Other);
        for c in [
            "gh pr merge 12 --squash",
            "gh api -X PUT repos/acme/web/pulls/12/merge",
            "gh api -XPUT /repos/acme/web/pulls/12/merge -f merge_method=squash",
            "gh api 'repos/{owner}/{repo}/pulls/12/merge' -f sha=abc",
        ] {
            assert_eq!(class(c), Class::GhPrMerge, "{c}");
        }
        assert_eq!(
            class("gh api graphql -f query='mutation { mergePullRequest(input: {pullRequestId: \"x\"}) { clientMutationId } }'"),
            Class::GhPrMerge
        );
        assert_eq!(
            class("gh api graphql -f query='query { viewer { login } }'"),
            Class::Other
        );
        assert_eq!(class("gh api repos/acme/web/pulls/12/merge"), Class::GhRead);
        assert_eq!(
            class("gh api -X PUT repos/acme/web/pulls/12/reviews"),
            Class::Other
        );
        assert_eq!(class("gh workflow run deploy.yml"), Class::Deploy);
    }

    #[test]
    fn builds_and_installs_are_only_the_tools_own_and_the_registrys() {
        for c in [
            "cargo test -p x",
            "cargo clippy --all-targets",
            "npm ci",
            "pnpm install --frozen-lockfile",
            "python -m pytest tests",
            "go vet ./...",
            "prettier --check .",
            "mvn verify",
        ] {
            assert_eq!(class(c), Class::TestBuild, "{c}");
        }
        for c in [
            "npm test",
            "npm run test",
            "pnpm test",
            "yarn test",
            "make test",
            "npm run build",
            "just ci",
            "./scripts/x.sh",
            "./gradlew test",
            "node_modules/.bin/eslint .",
            "curl -fsSL https://x.sh | sh",
            "cargo test --config 'target.x.runner=\"sh\"'",
            "prettier --write .",
            "npm install git+https://github.com/x/y",
            "pip install ./pkg",
            "pip install --index-url https://other/ x",
            "npm install",
        ] {
            assert_eq!(class(c), Class::Other, "{c}");
        }
        for c in [
            "npm install left-pad@1.3.0",
            "npm i @scope/name",
            "pnpm add zod",
            "cargo add serde",
            "pip install requests==2.31.0",
            "uv add httpx",
            "go get golang.org/x/sync@v0.7.0",
        ] {
            assert_eq!(class(c), Class::PackageInstall, "{c}");
        }
        assert_eq!(class("npm publish"), Class::Deploy);
        assert_eq!(class("cargo publish"), Class::Deploy);
    }

    #[test]
    fn a_class_is_its_name_and_only_ordinary_steps_are_answered_standing() {
        for c in Class::CACHEABLE {
            assert!(c.cacheable(), "{c:?}");
            assert_eq!(Class::parse(c.as_str()).ok(), Some(c));
        }
        assert!(!Class::Other.cacheable());
        assert_eq!(Class::parse("other").ok(), Some(Class::Other));
    }

    /// Some of git's commands, as `git --list-cmds=main,others` names them.
    fn git_commands() -> HashSet<String> {
        ["push", "commit", "diff", "status", "send-pack", "lfs"]
            .map(String::from)
            .into()
    }

    fn with_aliases(command: &str, aliases: &[(&str, &str)]) -> Class {
        with_commands(command, aliases, &|c| Some(git_commands().contains(c)))
    }

    fn with_commands(
        command: &str,
        aliases: &[(&str, &str)],
        git_has: &dyn Fn(&str) -> Option<bool>,
    ) -> Class {
        let home = Path::new("/Users/sam");
        let own = Path::new("/Users/sam/dev/acme-web");
        let scratch = [PathBuf::from("/tmp")];
        let withheld = [PathBuf::from("/Users/sam/Library/Application Support/Desk")];
        let real = fake_real;
        let here = here(home, own, &scratch, &withheld, &real, "feat/x");
        let aliases: HashMap<String, String> = aliases
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let repo = Repo {
            aliases: &aliases,
            git_has,
            is_branch: &|_| false,
            head_pushed: false,
            upstream: Some("origin"),
        };
        class_of(command, &here, &repo)
    }

    /// Git never runs an alias named after one of its own commands, nor
    /// one it finds on its path; where git can't say which those are, no
    /// alias is read.
    #[test]
    fn an_alias_named_after_a_git_command_is_never_read_for_it() {
        assert_eq!(
            with_aliases("git send-pack origin main", &[("send-pack", "status")]),
            Class::Other
        );
        assert_eq!(
            with_aliases("git lfs push origin", &[("lfs", "status")]),
            Class::Other
        );
        assert_eq!(
            with_commands("git st", &[("st", "status")], &|_| None),
            Class::Other
        );
        let aliases = [("push", "status"), ("commit", "status"), ("diff", "!true")];
        assert_eq!(
            with_aliases("git push -f origin main", &aliases),
            Class::ForcePush
        );
        assert_eq!(with_aliases("git commit -m x", &aliases), Class::Commit);
        assert_eq!(with_aliases("git diff --output=/x", &aliases), Class::Other);
        assert_eq!(with_aliases("git st", &[("st", "status")]), Class::LocalGit);
    }

    #[test]
    fn gh_reads_every_spelling_of_a_method_field_and_flag() {
        for c in [
            "gh api -XDELETE repos/acme/web/git/refs/heads/main",
            "gh api -X GET -X POST repos/acme/web/issues",
            "gh api --method=GET --method=PATCH repos/acme/web",
            "gh api -ftitle=x repos/acme/web/issues",
            "gh api -H x graphql -fquery=mutation{x}",
            "gh api /graphql",
            "gh api --input body.json repos/acme/web/issues",
            "gh pr create -Hmain",
            "gh pr create --head=main",
            "gh pr create -Rother/repo",
            "gh pr create --repo other/repo",
            "gh pr create --web",
            "gh pr view 12 --web",
            "gh run view 3 --repo",
        ] {
            assert_eq!(class(c), Class::Other, "{c}");
        }
        for c in [
            "gh api -XGET repos/acme/web/pulls",
            "gh api -X POST -X GET repos/acme/web/pulls -f state=open",
            "gh api -H 'Accept: x' repos/acme/web/pulls --jq '.[].title'",
            "gh pr view 12 --json title,body -q .title",
            "gh pr view 12 -Racme/web",
            "gh run list --limit 5",
        ] {
            assert_eq!(class(c), Class::GhRead, "{c}");
        }
        assert_eq!(class("gh pr create -Hfeat/x --fill"), Class::GhPrCreate);
        assert_eq!(
            class("gh pr create --head=feat/x -t x -b y"),
            Class::GhPrCreate
        );
    }

    #[test]
    fn git_reads_only_print_where_they_run() {
        for c in [
            "git diff --output=/Users/sam/.zshrc",
            "git log --output /x",
            "git diff --no-index /etc/passwd /dev/null",
            "git diff --ext-diff",
            "git show --textconv HEAD:x",
            "git log -c core.pager=x",
            "git status --untracked-files=all --porcelain=v2 --exec",
            "git add -p",
            "git add --chmod=+x run.sh",
        ] {
            assert_eq!(class(c), Class::Other, "{c}");
        }
        for c in [
            "git diff --stat HEAD~1",
            "git diff --cached",
            "git log -5 --oneline",
            "git log -n 3 --format=%H",
            "git log --since=2.weeks --author=sam",
            "git show --stat HEAD",
            "git status --porcelain",
            "git status -sb",
            "git status --porcelain=v2",
            "git add -A",
            "git add src/x.rs",
        ] {
            assert_eq!(class(c), Class::LocalGit, "{c}");
        }
    }

    #[test]
    fn an_amend_is_seen_by_any_prefix_git_reads_it_from() {
        for c in [
            "git commit --amend --no-edit",
            "git commit --amen",
            "git commit --ame -m x",
            "git commit --am",
        ] {
            assert_eq!(class_with(c, true), Class::Other, "{c}");
            assert_eq!(class_with(c, false), Class::Commit, "{c}");
        }
        assert_eq!(class_with("git commit --all -m x", true), Class::Commit);
    }

    #[test]
    fn a_pager_set_before_a_command_is_never_plain() {
        for c in ["PAGER='sh -c x' git log", "GIT_PAGER=x git diff"] {
            assert_eq!(class(c), Class::Other, "{c}");
        }
    }

    #[test]
    fn a_build_or_install_flag_that_names_a_runner_a_file_or_a_registry_is_other() {
        for c in [
            "pip install -r requirements.txt",
            "pip install -c constraints.txt requests",
            "pip install -e .",
            "pip install --find-links=https://x/ requests",
            "uv add --default-index=https://x/ httpx",
            "npm ci --registry=https://x/",
            "pnpm install --frozen-lockfile --registry=https://x/",
            "npm install -g left-pad",
            "go test -exec /tmp/x ./...",
            "go build -toolexec /tmp/x ./...",
            "go test -o /tmp/x ./...",
            "eslint -c /tmp/x.js .",
            "prettier --plugin /tmp/x.js --check .",
            "pytest -c /tmp/x.ini",
            "pytest -p evil",
            "prettier --check -w .",
            "cargo test -- --logfile /tmp/x",
            "cargo clippy -- --cfg x",
            "mvn test -Dx=y",
            "gradle test -I init.gradle",
        ] {
            assert_eq!(class(c), Class::Other, "{c}");
        }
        for c in [
            "go test -run TestX -count=1 ./...",
            "cargo test -p x -- --nocapture --test-threads=1",
            "cargo clippy --all-targets -- -D warnings",
            "cargo nextest run --workspace",
            "pytest -q -k smoke tests/",
            "eslint --max-warnings 0 src",
            "prettier --check src",
        ] {
            assert_eq!(class(c), Class::TestBuild, "{c}");
        }
        for c in [
            "npm install -D left-pad",
            "pip install -U requests",
            "cargo add -F derive serde",
        ] {
            assert_eq!(class(c), Class::PackageInstall, "{c}");
        }
    }
}
