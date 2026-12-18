//! What each program a simple command runs reaches.

use super::parse::{Simple, SINKS};
use super::{code, names_network, opening, past, weight, Context, State, Weight};
use super::{
    git_dir, host_of, urls_in, A_GIT_HOOK, A_GIT_SETTING, GIT_CONFIG, GIT_HOOKS, IDENTITY_FILES,
    OWN_CONFIG,
};

/// What a simple command reaches: what its substitutions run, where it
/// writes and what it runs.
pub(super) fn simple(command: &Simple, state: &mut State, cx: Context<'_>) -> Weight {
    let inner = command
        .inner
        .iter()
        .map(|inner| weight(inner, state.clone(), cx))
        .max()
        .unwrap_or(Weight::Local);
    let writes = command
        .writes
        .iter()
        .map(|target| written(target, state, cx))
        .max()
        .unwrap_or(Weight::Local);
    let words = command.words.iter().map(String::as_str).collect::<Vec<_>>();
    let ran = run(&words, Feed::of(command), state, cx);
    [inner, writes, ran]
        .into_iter()
        .max()
        .unwrap_or(Weight::Local)
}

/// What a command is given to read: a here-document's body, the command
/// before it in a pipe, or the files it is redirected from.
#[derive(Debug, Clone, Copy, Default)]
struct Feed<'a> {
    stdin: Option<&'a str>,
    piped: bool,
    reads: &'a [String],
}

impl<'a> Feed<'a> {
    fn of(command: &'a Simple) -> Self {
        Self {
            stdin: command.stdin.as_deref(),
            piped: command.piped,
            reads: &command.reads,
        }
    }
}

/// `word` as a program's name: its file name, lower case.
fn bare(word: &str) -> String {
    word.rsplit('/').next().unwrap_or(word).to_ascii_lowercase()
}

/// Whether a simple command runs code it may have been given: a shell or an
/// interpreter, a program by its path, a file made runnable, a git hook.
pub(super) fn runs_code(command: &Simple) -> bool {
    let words = command.words.iter().map(String::as_str).collect::<Vec<_>>();
    let hook = command
        .writes
        .iter()
        .any(|target| target.contains(GIT_HOOKS));
    let Ok(words) = unwrapped(&words) else {
        return true;
    };
    let Some((program, args)) = words.split_first() else {
        return hook;
    };
    let name = bare(program);
    let runnable = |mode: &&str| {
        (mode.contains('+') && mode.contains('x'))
            || (mode.chars().all(|c| c.is_ascii_digit())
                && mode.chars().any(|c| matches!(c, '1' | '3' | '5' | '7')))
    };
    hook || program.contains('/')
        || SHELLS.contains(&name.as_str())
        || INTERPRETERS
            .iter()
            .any(|spec| spec.names.contains(&name.as_str()))
        || pythonic(&name)
        || matches!(name.as_str(), "source" | "." | "bun" | "deno")
        || (name == "chmod" && args.iter().any(runnable))
        || args.iter().any(|arg| arg.contains(GIT_HOOKS))
}

/// Whether `name` is a Python's.
fn pythonic(name: &str) -> bool {
    name.starts_with("python") || name.starts_with("pypy")
}

/// Whether a simple command writes a file: a redirection to anything but a
/// sink.
pub(super) fn writes_a_file(command: &Simple) -> bool {
    command
        .writes
        .iter()
        .any(|target| !SINKS.contains(&target.as_str()) && !target.starts_with("/dev/fd/"))
}

/// Whether `sentence`'s first word names a program this module weighs as
/// more than local work.
pub(super) fn names_a_program(sentence: &str) -> bool {
    let Some(first) = sentence.split_whitespace().next() else {
        return false;
    };
    let name = bare(first);
    let name = name.as_str();
    [
        SHELLS,
        PRIVILEGED,
        SECURITY_SETTINGS,
        SCHEDULERS,
        SECRET_PROGRAMS,
        NETWORK_PROGRAMS,
        PACKAGE_MANAGERS,
        CONTAINERS,
        APP_DRIVERS,
        CHANGERS,
        LAUNCHERS,
        &[
            "curl", "wget", "git", "kill", "pkill", "killall", "env", "printenv",
        ],
    ]
    .iter()
    .any(|list| list.contains(&name))
        || pythonic(name)
        || INTERPRETERS.iter().any(|spec| spec.names.contains(&name))
}

/// Whether a program's name is hidden: a variable, a pattern, a
/// substitution, so what runs can't be read.
fn hidden(program: &str) -> bool {
    !matches!(program, "[" | "[[") && program.contains(['$', '{', '}', '*', '?', '[', '`'])
}

/// The name a word assigns a variable (`NAME=value`), if it does.
fn assigned(word: &str) -> Option<&str> {
    word.split_once('=').map(|(name, _)| name).filter(|name| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The programs that set the variables they name.
const SETTERS: &[&str] = &[
    "export", "local", "declare", "typeset", "readonly", "read", "let",
];

fn run(words: &[&str], feed: Feed<'_>, state: &mut State, cx: Context<'_>) -> Weight {
    let ran = match unwrapped(words) {
        Ok(ran) => ran,
        Err(weight) => return weight,
    };
    let setup = &words[..words.len() - ran.len()];
    let setter = ran
        .first()
        .filter(|program| SETTERS.contains(&bare(program).as_str()))
        .map_or(&[][..], |_| &ran[1..]);
    let assignments = setup
        .iter()
        .chain(setter)
        .filter(|word| assigned(word).is_some())
        .copied()
        .collect::<Vec<_>>();
    let names = setup
        .iter()
        .filter_map(|word| assigned(word))
        .chain(setter.iter().map(|word| assigned(word).unwrap_or(word)))
        .collect::<Vec<_>>();
    state
        .locals
        .retain(|local| !names.contains(&local.as_str()));
    let variables = assignments
        .iter()
        .map(|word| variable(word, state, cx))
        .max()
        .unwrap_or(Weight::Local);
    let Some((program, args)) = ran.split_first() else {
        let lists_environment = words.first().is_some_and(|word| bare(word) == "env");
        return match lists_environment {
            true => Weight::Secrets,
            false => variables,
        };
    };
    if hidden(program) {
        return Weight::Beyond;
    }
    if program.contains('/') && !in_system_folder(program) && past(program, state, cx) {
        return Weight::Beyond;
    }
    if matches!(args, [only] if INFO_FLAGS.contains(only)) {
        return variables;
    }
    let program = bare(program);
    let name = program.as_str();
    let identity = match READERS.contains(&name) {
        true => Weight::Local,
        false => args
            .iter()
            .find_map(|arg| identity(arg))
            .map_or(Weight::Local, Weight::Identity),
    };
    let weight = match name {
        "cd" | "pushd" => {
            let target = args.iter().find(|arg| !arg.starts_with('-')).copied();
            state.away = moves_away(target, state, cx);
            state.at_top = target.is_some_and(|target| {
                (target == "." && state.at_top) || (target.starts_with('/') && cx.is_own(target))
            });
            state.in_git = target.and_then(|target| {
                git_dir(target).or_else(|| {
                    state
                        .in_git
                        .filter(|_| !target.starts_with('/') && !target.contains(".."))
                })
            });
            Weight::Local
        }
        "popd" => {
            state.away = true;
            state.at_top = false;
            Weight::Local
        }
        "for" | "select" => {
            looped(args, state, cx);
            Weight::Local
        }
        "case" => Weight::Local,
        "source" | "." => args
            .first()
            .map_or(Weight::Local, |script| script_at(script, state, cx)),
        "eval" => weight(&args.join(" "), state.clone(), cx),
        "alias" => args
            .iter()
            .filter_map(|arg| arg.split_once('='))
            .map(|(_, value)| weight(value, state.clone(), cx))
            .max()
            .unwrap_or(Weight::Local),
        "trap" => {
            first_word(args).map_or(Weight::Local, |command| weight(command, state.clone(), cx))
        }
        "curl" => download(&CURL, args, state, cx),
        "wget" => download(&WGET, args, state, cx),
        "git" => git(args, state, cx),
        "rsync" if args.iter().any(|arg| !arg.starts_with('-') && remote(arg)) => Weight::sends(),
        "find" => find(args, state, cx),
        "xargs" => nested(skip_flags(args, XARGS_VALUED), true, state, cx),
        "parallel" => parallel(args, state, cx),
        "watch" => through_shell(skip_flags(args, WATCH_VALUED), state.away, state, cx),
        "flock" => match valued(args, &["-c", "--command"]) {
            Some(command) => weight(command, state.clone(), cx),
            None => launched(args, state, cx),
        },
        "script" => match valued(args, &["-c", "--command"]) {
            Some(command) => weight(command, state.clone(), cx),
            None => from_stdin(feed, state, cx, |body| weight(body, state.clone(), cx)),
        },
        "sqlite3" => {
            let runs = |text: &str| SQLITE_RUNS.iter().any(|runs| text.contains(runs));
            Weight::beyond_if(args.iter().any(|arg| runs(arg))).max(from_stdin(
                feed,
                state,
                cx,
                |body| Weight::beyond_if(runs(body)),
            ))
        }
        "php" if args.contains(&"-S") => Weight::sends(),
        "busybox" | "toybox" => run(args, feed, state, cx),
        _ if LAUNCHERS.contains(&name) => launched(args, state, cx),
        "nohup" | "setsid" | "disown" | "systemd-run" => Weight::Schedules(program.clone()),
        "tmux" => match first_word(args) {
            Some(action) if TMUX_READS.contains(&action) => Weight::Local,
            _ => Weight::Schedules(program.clone()),
        },
        "screen" => match args.iter().all(|arg| matches!(*arg, "-ls" | "-list")) {
            true if !args.is_empty() => Weight::Local,
            _ => Weight::Schedules(program.clone()),
        },
        "brew" if first_word(args) == Some("services") => Weight::Schedules("brew services".into()),
        "defaults" => match first_word(args) {
            Some(action) if DEFAULTS_READS.contains(&action) => Weight::Local,
            _ => Weight::Escalates,
        },
        "xattr" => match args.iter().any(|arg| {
            arg.strip_prefix('-')
                .is_some_and(|letters| letters.contains(['d', 'c', 'w']))
        }) {
            true => Weight::Escalates,
            false => Weight::Local,
        },
        "kill" | "pkill" | "killall" => Weight::Beyond,
        "shutdown" | "reboot" | "halt" | "poweroff" => Weight::Escalates,
        "set" if args.is_empty() => Weight::Secrets,
        "export" if args.is_empty() || args.contains(&"-p") => Weight::Secrets,
        "declare" | "typeset" if args.iter().all(|arg| arg.starts_with('-')) => Weight::Secrets,
        "compgen" if args.iter().any(|arg| matches!(*arg, "-v" | "-e")) => Weight::Secrets,
        "ps" if args.iter().any(|arg| match arg.strip_prefix('-') {
            Some(letters) => letters.contains('E'),
            None => arg.contains('e'),
        }) =>
        {
            Weight::Secrets
        }
        _ if PRIVILEGED.contains(&name) => Weight::Escalates,
        _ if SECURITY_SETTINGS.contains(&name) => Weight::Escalates,
        _ if SCHEDULERS.contains(&name) => Weight::Schedules(program.clone()),
        _ if SECRET_PROGRAMS.contains(&name) => Weight::Secrets,
        _ if NETWORK_PROGRAMS.contains(&name) => Weight::Sends(
            args.iter()
                .find_map(|arg| urls_in(arg).next())
                .and_then(|url| host_of(&url).map(str::to_string)),
        ),
        "bun" => bun(args, feed, state, cx),
        "deno" => deno(args, feed, state, cx),
        _ if PACKAGE_MANAGERS.contains(&name) => registry(args, feed, state, cx),
        _ if CONTAINERS.contains(&name) => match first_word(args) {
            Some(action) if CONTAINER_READS.contains(&action) => Weight::Local,
            _ => Weight::sends(),
        },
        _ if APP_DRIVERS.contains(&name) => Weight::sends_to("another app"),
        _ if DISK_TOOLS.iter().any(|tool| name.starts_with(tool)) => Weight::Beyond,
        "sed" | "gsed" => sed(args, state, cx),
        "awk" | "gawk" | "mawk" | "nawk" => awk(args, state, cx),
        "tar" | "gtar" | "bsdtar" => tar(args, state, cx),
        "unzip" | "ditto" | "7z" | "7za" => unpacked(args, state, cx),
        "zip" => zip(args, state, cx),
        _ if CHANGERS.contains(&name) => changed(args, state, cx),
        _ if SHELLS.contains(&name) => shell(args, feed, state, cx),
        _ if pythonic(name) => python(args, feed, state, cx),
        _ => match INTERPRETERS.iter().find(|spec| spec.names.contains(&name)) {
            Some(spec) => interpreter(spec, args, feed, state, cx),
            None => Weight::Local,
        },
    };
    [weight, identity, variables]
        .into_iter()
        .max()
        .unwrap_or(Weight::Local)
}

/// The first of `args` that isn't a flag.
fn first_word<'a>(args: &[&'a str]) -> Option<&'a str> {
    args.iter().find(|arg| !arg.starts_with('-')).copied()
}

/// The value `args` give the first of `flags`: after it, attached
/// (`--flag=value`, `-cvalue`), or after a run of single letters it ends
/// (`-qc`).
fn valued<'a>(args: &[&'a str], flags: &[&str]) -> Option<&'a str> {
    let ends_run = |arg: &str, flag: &str| {
        flag.len() == 2
            && !arg.starts_with("--")
            && arg.ends_with(&flag[1..])
            && arg[1..].chars().all(|c| c.is_ascii_alphabetic())
    };
    args.iter().enumerate().find_map(|(at, arg)| {
        flags.iter().find_map(|flag| match arg.strip_prefix(flag) {
            Some("") => args.get(at + 1).copied(),
            Some(attached) if flag.len() == 2 => Some(attached),
            Some(attached) => attached.strip_prefix('='),
            None if arg.starts_with('-') && ends_run(arg, flag) => args.get(at + 1).copied(),
            None => None,
        })
    })
}

/// The flags that only ask a program what it is or how it's used.
const INFO_FLAGS: &[&str] = &["--version", "--help", "-version"];

/// The folders the system's and the person's installed programs are in.
const SYSTEM_FOLDERS: &[&str] = &[
    "/bin/",
    "/sbin/",
    "/usr/",
    "/opt/",
    "/Applications/",
    "/System/",
    "/Library/",
    "/nix/",
    "/snap/",
    "/home/linuxbrew/",
];

/// Whether `program`, named by its path, is one installed for the system or
/// the person.
fn in_system_folder(program: &str) -> bool {
    !program.split('/').any(|part| part == "..")
        && SYSTEM_FOLDERS
            .iter()
            .any(|folder| program.starts_with(folder))
}

/// The variables whose value is a command a program runs.
const COMMAND_VARIABLES: &[&str] = &[
    "PAGER",
    "GIT_PAGER",
    "MANPAGER",
    "EDITOR",
    "VISUAL",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_SSH_COMMAND",
    "GIT_SSH",
    "GIT_EXTERNAL_DIFF",
    "GIT_PROXY_COMMAND",
    "LESSOPEN",
    "LESSCLOSE",
    "PROMPT_COMMAND",
    "BROWSER",
    "RSYNC_RSH",
];

/// The variables that make a program load code from where they say.
const LOADING_VARIABLES: &[&str] = &[
    "LD_PRELOAD",
    "LD_AUDIT",
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "PERL5OPT",
    "RUBYOPT",
    "PYTHONSTARTUP",
    "GIT_EXEC_PATH",
    "GIT_TEMPLATE_DIR",
];

/// The `NODE_OPTIONS` that load code.
const NODE_LOADS: &[&str] = &[
    "-r",
    "--require",
    "--import",
    "--loader",
    "--experimental-loader",
];

/// What setting a variable (`NAME=value`) for a command reaches: the
/// command it names, or past the agent's own work when it loads code.
fn variable(word: &str, state: &State, cx: Context<'_>) -> Weight {
    let Some((name, value)) = word.split_once('=') else {
        return Weight::Local;
    };
    match name {
        _ if COMMAND_VARIABLES.contains(&name) || name.ends_with("ASKPASS") => {
            weight(value, state.clone(), cx)
        }
        _ if LOADING_VARIABLES.contains(&name)
            || name.starts_with("DYLD_")
            || name.starts_with("GIT_CONFIG") =>
        {
            Weight::Beyond
        }
        "NODE_OPTIONS" => Weight::beyond_if(value.split_whitespace().any(|option| {
            NODE_LOADS.iter().any(|loads| {
                option
                    .strip_prefix(loads)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
            })
        })),
        _ => Weight::Local,
    }
}

/// The programs that run the rest of their words as a command, after
/// options and operands of their own.
const LAUNCHERS: &[&str] = &[
    "chroot",
    "nsenter",
    "unshare",
    "firejail",
    "sandbox-exec",
    "strace",
    "ltrace",
    "valgrind",
    "taskset",
    "numactl",
    "chrt",
    "prlimit",
    "runuser",
    "setpriv",
    "sg",
    "rlwrap",
    "xvfb-run",
    "catchsegv",
    "faketime",
    "fakeroot",
    "eatmydata",
    "chronic",
    "hyperfine",
];

/// What a launcher runs reaches: the command from the first of its words
/// that names a program this module knows. Only that one is weighed, so a
/// chain of launchers is read once.
fn launched(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    args.iter()
        .position(|arg| names_a_program(arg))
        .map_or(Weight::Local, |at| {
            match args[at].contains(char::is_whitespace) {
                true => weight(args[at], state.clone(), cx),
                false => run(&args[at..], Feed::default(), &mut state.clone(), cx),
            }
        })
}

/// What `sqlite3` reads that runs a command.
const SQLITE_RUNS: &[&str] = &[".shell", ".system"];

/// A `for NAME in WORDS` loop's variable, kept as the agent's own when
/// every word is a path in its own folders.
fn looped(args: &[&str], state: &mut State, cx: Context<'_>) {
    let Some((name, rest)) = args.split_first() else {
        return;
    };
    state.locals.retain(|local| local != name);
    let own = match rest.split_first() {
        Some((&"in", words)) => words
            .iter()
            .take_while(|word| !matches!(**word, "do" | ";"))
            .all(|word| !word.starts_with('$') && !past(word, state, cx)),
        _ => false,
    };
    if own {
        state.locals.push(name.to_string());
    }
}

const KEYWORDS: &[&str] = &[
    "!", "{", "}", "if", "then", "else", "elif", "fi", "do", "done", "while", "until", "coproc",
    "esac",
];

/// A program that runs the command after it: its flags that take a value,
/// its other flags, and whether a duration comes before the command.
struct Wrapper {
    name: &'static str,
    valued: &'static [&'static str],
    plain: &'static [&'static str],
    duration: bool,
}

const WRAPPERS: &[Wrapper] = &[
    Wrapper {
        name: "time",
        valued: &["-f", "--format", "-o", "--output"],
        plain: &[
            "-p",
            "-v",
            "-a",
            "-l",
            "--portability",
            "--verbose",
            "--append",
        ],
        duration: false,
    },
    Wrapper {
        name: "nice",
        valued: &["-n", "--adjustment"],
        plain: &[],
        duration: false,
    },
    Wrapper {
        name: "ionice",
        valued: &[
            "-c",
            "-n",
            "-p",
            "-P",
            "-u",
            "--class",
            "--classdata",
            "--pid",
        ],
        plain: &["-t", "--ignore"],
        duration: false,
    },
    Wrapper {
        name: "timeout",
        valued: &["-s", "--signal", "-k", "--kill-after"],
        plain: &["--preserve-status", "--foreground", "-v", "--verbose"],
        duration: true,
    },
    Wrapper {
        name: "gtimeout",
        valued: &["-s", "--signal", "-k", "--kill-after"],
        plain: &["--preserve-status", "--foreground", "-v", "--verbose"],
        duration: true,
    },
    Wrapper {
        name: "stdbuf",
        valued: &["-i", "-o", "-e", "--input", "--output", "--error"],
        plain: &[],
        duration: false,
    },
    Wrapper {
        name: "command",
        valued: &[],
        plain: &["-p", "-v", "-V"],
        duration: false,
    },
    Wrapper {
        name: "builtin",
        valued: &[],
        plain: &[],
        duration: false,
    },
    Wrapper {
        name: "exec",
        valued: &["-a"],
        plain: &["-c", "-l"],
        duration: false,
    },
    Wrapper {
        name: "caffeinate",
        valued: &["-t", "-w"],
        plain: &["-d", "-i", "-m", "-s", "-u"],
        duration: false,
    },
    Wrapper {
        name: "unbuffer",
        valued: &[],
        plain: &["-p"],
        duration: false,
    },
    Wrapper {
        name: "env",
        valued: &["-u", "--unset"],
        plain: &[
            "-i",
            "--ignore-environment",
            "-0",
            "--null",
            "-v",
            "--debug",
            "-",
        ],
        duration: false,
    },
];

/// `words` without what only sets up the command they run: variables,
/// keywords and wrappers with their own flags and durations. A wrapper's
/// flag it doesn't know, or one that changes what it runs (`env -S`,
/// `env -C`), is held: what runs can't be read.
fn unwrapped<'w, 'a>(words: &'w [&'a str]) -> Result<&'w [&'a str], Weight> {
    let mut rest = words;
    while let Some((word, tail)) = rest.split_first() {
        if assigned(word).is_some() || KEYWORDS.contains(word) {
            rest = tail;
            continue;
        }
        if *word == "function" {
            rest = tail.get(1..).unwrap_or_default();
            continue;
        }
        let name = match !word.contains('/') || in_system_folder(word) {
            true => bare(word),
            false => break,
        };
        let Some(wrapper) = WRAPPERS.iter().find(|wrapper| wrapper.name == name) else {
            break;
        };
        rest = tail;
        while let Some((flag, tail)) = rest.split_first() {
            if !flag.starts_with('-') || *flag == "--" {
                rest = match *flag == "--" {
                    true => tail,
                    false => rest,
                };
                break;
            }
            let (name, attached) = match flag.split_once('=') {
                Some((name, _)) if flag.starts_with("--") => (name, true),
                _ => (*flag, false),
            };
            let short_attached = wrapper
                .valued
                .iter()
                .any(|valued| valued.len() == 2 && flag.len() > 2 && flag.starts_with(valued));
            if wrapper.name == "command" && matches!(*flag, "-v" | "-V") {
                return Ok(&[]);
            }
            rest = match () {
                () if wrapper.valued.contains(&name) && !attached => {
                    tail.get(1..).unwrap_or_default()
                }
                () if wrapper.valued.contains(&name) || short_attached => tail,
                () if wrapper.plain.contains(&name) => tail,
                () if wrapper.name == "nice" && flag[1..].chars().all(|c| c.is_ascii_digit()) => {
                    tail
                }
                () => return Err(Weight::Beyond),
            };
        }
        if wrapper.duration {
            rest = rest.get(1..).unwrap_or_default();
        }
    }
    Ok(rest)
}

fn moves_away(target: Option<&str>, state: &State, cx: Context<'_>) -> bool {
    match target {
        None | Some("~") | Some("-") => true,
        Some(path) if path.split('/').any(|part| part == ".git") => true,
        Some(path) if path.starts_with('/') => !cx.within(path.trim_end_matches('/')),
        Some(path) => past(path, state, cx),
    }
}

fn identity(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    IDENTITY_FILES
        .iter()
        .find(|file| file.eq_ignore_ascii_case(name))
        .map(|file| file.to_string())
}

/// What writing `target` reaches.
fn written(target: &str, state: &State, cx: Context<'_>) -> Weight {
    match (identity(target), planted(target, state)) {
        (Some(file), _) => Weight::Identity(file),
        (None, _) if cx.own_config(target, state) => Weight::Identity(OWN_CONFIG.into()),
        (None, Some(sets_up)) => Weight::Plants(sets_up.into()),
        (None, None) if SINKS.contains(&target) || target.starts_with("/dev/fd/") => Weight::Local,
        (None, None) if past(target, state, cx) => Weight::Beyond,
        (None, None) => Weight::Local,
    }
}

/// What git runs later that writing `target` sets up: a hook, or a setting.
fn planted(target: &str, state: &State) -> Option<&'static str> {
    match target {
        _ if target.contains(GIT_HOOKS) => Some(A_GIT_HOOK),
        _ if target.ends_with(GIT_CONFIG) => Some(A_GIT_SETTING),
        _ if target.starts_with('/') => None,
        _ => state.in_git,
    }
}

/// What a program that removes or overwrites the files it names reaches.
fn changed(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    args.iter()
        .filter(|arg| !arg.starts_with('-') || arg.contains('='))
        .map(|arg| arg.split_once('=').map_or(*arg, |(_, value)| value))
        .filter(|path| !path.is_empty())
        .map(|path| written(path, state, cx))
        .max()
        .unwrap_or(Weight::Local)
}

/// What running the script at `path` reaches: past the agent's own work
/// when the script is.
fn script_at(path: &str, state: &State, cx: Context<'_>) -> Weight {
    Weight::beyond_if(past(path, state, cx))
}

/// What a command a program runs for each of its inputs reaches: one that
/// removes or overwrites them is past the agent's folders when they're
/// `unknown`.
fn nested(words: &[&str], unknown: bool, state: &State, cx: Context<'_>) -> Weight {
    let mut state = State {
        away: unknown,
        at_top: state.at_top && !unknown,
        ..state.clone()
    };
    match changes_files(words) && unknown {
        true => Weight::Beyond,
        false => run(words, Feed::default(), &mut state, cx),
    }
}

/// What a command a program hands a shell, its words joined, reaches: one
/// that removes or overwrites its inputs is past the agent's folders when
/// they're `unknown`.
fn through_shell(words: &[&str], unknown: bool, state: &State, cx: Context<'_>) -> Weight {
    let state = State {
        away: unknown,
        at_top: state.at_top && !unknown,
        ..state.clone()
    };
    match changes_files(words) && unknown {
        true => Weight::Beyond,
        false => weight(&words.join(" "), state, cx),
    }
}

/// Whether `words` run a program that removes or overwrites the files it
/// names.
fn changes_files(words: &[&str]) -> bool {
    unwrapped(words)
        .ok()
        .and_then(|words| words.first())
        .is_some_and(|program| CHANGERS.contains(&bare(program).as_str()))
}

const XARGS_VALUED: &[&str] = &["-n", "-I", "-P", "-L", "-d", "-s", "-E", "-a"];

const WATCH_VALUED: &[&str] = &["-n", "--interval"];

/// The flags of `parallel` that take a value.
const PARALLEL_VALUED: &[&str] = &["-j", "--jobs", "-N", "--max-args", "-a", "--arg-file"];

/// The flags of `parallel` that run its commands on other hosts.
const PARALLEL_REMOTE: &[&str] = &["-S", "--sshlogin", "--slf", "--sshloginfile"];

/// What `parallel` reaches: the hosts it runs on, and the command it hands
/// a shell for each input, or each input as a command when it is given
/// none.
fn parallel(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    if args
        .iter()
        .any(|arg| PARALLEL_REMOTE.iter().any(|remote| arg.starts_with(remote)))
    {
        return Weight::sends();
    }
    let at = args
        .iter()
        .position(|arg| arg.starts_with(":::"))
        .unwrap_or(args.len());
    let from_file = args
        .iter()
        .any(|arg| arg.starts_with("::::") || matches!(*arg, "-a" | "--arg-file"));
    match skip_flags(&args[..at], PARALLEL_VALUED) {
        [] if from_file => Weight::Beyond,
        [] => args[at..]
            .iter()
            .filter(|arg| !arg.starts_with(":::"))
            .map(|command| weight(command, state.clone(), cx))
            .max()
            .unwrap_or(Weight::Local),
        template => through_shell(template, true, state, cx),
    }
}

/// `args` from the first that is neither a flag nor a flag's value.
fn skip_flags<'w, 'a>(args: &'w [&'a str], valued: &[&str]) -> &'w [&'a str] {
    let mut rest = args;
    while let Some((arg, tail)) = rest.split_first() {
        if !arg.starts_with('-') {
            break;
        }
        rest = match valued.contains(arg) {
            true => tail.get(1..).unwrap_or_default(),
            false => tail,
        };
    }
    rest
}

/// What `find` reaches: what it deletes, what it runs on what it finds, and
/// the files it prints to.
fn find(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    let starts = args
        .iter()
        .take_while(|arg| !arg.starts_with(['-', '(', '!']))
        .copied()
        .collect::<Vec<_>>();
    let under = || changed(&starts, state, cx);
    let mut weights = vec![args
        .contains(&"-delete")
        .then(under)
        .unwrap_or(Weight::Local)];
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match *arg {
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                let words = rest
                    .by_ref()
                    .take_while(|arg| !matches!(**arg, ";" | "+" | "\\;"))
                    .copied()
                    .collect::<Vec<_>>();
                let changes = changes_files(&words);
                let named = words
                    .get(1..)
                    .unwrap_or_default()
                    .iter()
                    .filter(|word| !word.contains("{}"))
                    .copied()
                    .collect::<Vec<_>>();
                weights.push(match changes {
                    true => under().max(changed(&named, state, cx)),
                    false => run(&words, Feed::default(), &mut state.clone(), cx),
                });
            }
            "-fprint" | "-fprint0" | "-fls" => {
                weights.push(
                    rest.next()
                        .map_or(Weight::Local, |to| written(to, state, cx)),
                );
            }
            "-fprintf" => {
                weights.push(
                    rest.next()
                        .map_or(Weight::Local, |to| written(to, state, cx)),
                );
                rest.next();
            }
            _ => {}
        }
    }
    weights.into_iter().max().unwrap_or(Weight::Local)
}

/// Whether an `rsync` or `scp` operand names another host.
fn remote(arg: &str) -> bool {
    arg.starts_with("rsync://")
        || arg.contains("::")
        || arg
            .split_once(':')
            .is_some_and(|(host, _)| !host.is_empty() && !host.contains('/'))
}

/// What a package manager reaches: a registry when it fetches, installs or
/// publishes, and what the command it runs reaches.
fn registry(args: &[&str], feed: Feed<'_>, state: &mut State, cx: Context<'_>) -> Weight {
    let at = args.iter().position(|arg| !arg.starts_with('-'));
    match at.map(|at| (args[at], &args[at + 1..])) {
        Some((action, _)) if REGISTRY_ACTIONS.contains(&action) => {
            Weight::sends_to("a package registry")
        }
        Some(("run", rest)) => run(skip_flags(rest, RUN_VALUED), feed, state, cx),
        _ => Weight::Local,
    }
}

/// What `bun` reaches: the code it evaluates, a registry, or what it runs.
fn bun(args: &[&str], feed: Feed<'_>, state: &mut State, cx: Context<'_>) -> Weight {
    match args.first().copied() {
        Some("-e" | "--eval" | "-p" | "--print") => interpreter(&NODE, args, feed, state, cx),
        Some(arg) if arg.starts_with("--eval=") || arg.starts_with("--print=") => {
            interpreter(&NODE, args, feed, state, cx)
        }
        Some(action) if REGISTRY_ACTIONS.contains(&action) => {
            Weight::sends_to("a package registry")
        }
        Some("run") => run(skip_flags(&args[1..], RUN_VALUED), feed, state, cx),
        Some(script) if !script.starts_with('-') => script_at(script, state, cx),
        _ => Weight::Local,
    }
}

/// What `deno` reaches: the code it evaluates, a registry, or the script it
/// runs.
fn deno(args: &[&str], feed: Feed<'_>, state: &mut State, cx: Context<'_>) -> Weight {
    let Some((action, rest)) = args.split_first() else {
        return Weight::Local;
    };
    match *action {
        "eval" => first_word(rest).map_or(Weight::Beyond, |text| code(text, cx)),
        "run" | "test" | "bench" | "check" | "compile" => {
            first_word(rest).map_or(Weight::Local, |script| match urls_in(script).next() {
                Some(_) => Weight::Local,
                None => script_at(script, state, cx),
            })
        }
        "fmt" | "lint" | "info" | "doc" | "types" | "--version" | "-V" | "help" => Weight::Local,
        "task" => run(rest, feed, state, cx),
        _ if REGISTRY_ACTIONS.contains(action) => Weight::sends_to("a package registry"),
        _ => Weight::Beyond,
    }
}

/// What a shell reaches: the code it is given, the script it runs, or what
/// it reads: a here-document is read as its code; what is piped into it
/// can't be.
fn shell(args: &[&str], feed: Feed<'_>, state: &mut State, cx: Context<'_>) -> Weight {
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if matches!(*arg, "-o" | "+o" | "-O" | "+O") {
            rest.next();
            continue;
        }
        if *arg == "-" || *arg == "--" {
            break;
        }
        if let Some(letters) = arg.strip_prefix('-').filter(|_| !arg.starts_with("--")) {
            if letters.contains('c') {
                let Some(text) = rest.next() else {
                    return Weight::Beyond;
                };
                let given = rest.copied().collect::<Vec<_>>();
                return weight(text, state.clone(), cx).max(weight(
                    &given.join(" "),
                    state.clone(),
                    cx,
                ));
            }
            if letters.contains('s') {
                break;
            }
            continue;
        }
        if arg.starts_with('-') || arg.starts_with('+') {
            continue;
        }
        return script_at(arg, state, cx);
    }
    from_stdin(feed, state, cx, |body| weight(body, state.clone(), cx))
}

/// What a shell or interpreter that reads its code from what it is fed
/// reaches: a here-document's body weighed by `read`, a file by where it
/// is; what is piped in can't be read.
fn from_stdin(
    feed: Feed<'_>,
    state: &State,
    cx: Context<'_>,
    read: impl Fn(&str) -> Weight,
) -> Weight {
    let files = feed
        .reads
        .iter()
        .map(|file| script_at(file, state, cx))
        .max()
        .unwrap_or(Weight::Local);
    match (feed.stdin, feed.piped) {
        (_, true) => Weight::Beyond,
        (Some(body), false) => read(body).max(files),
        (None, false) => files,
    }
}

/// The Python modules that serve or reach the network when run.
const NETWORK_MODULES: &[&str] = &[
    "http.server",
    "simplehttpserver",
    "smtpd",
    "aiosmtpd",
    "smtplib",
    "ftplib",
    "telnetlib",
    "xmlrpc.server",
    "wsgiref.simple_server",
    "webbrowser",
    "uvicorn",
    "gunicorn",
    "flask",
    "twine",
];

/// The flags of Python's that run nothing and take no value.
const PYTHON_PLAIN: &str = "bBdEhiIOPqsSuvVx?";

/// What `python` reaches: the code it is given, the module or script it
/// runs, or the code it reads.
fn python<'a>(args: &[&'a str], feed: Feed<'_>, state: &mut State, cx: Context<'_>) -> Weight {
    let given = args
        .iter()
        .map(|arg| names_network(arg))
        .max()
        .unwrap_or(Weight::Local);
    let mut rest = args.iter();
    while let Some(&arg) = rest.next() {
        if arg == "-" {
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            if long == "check-hash-based-pycs" {
                rest.next();
            }
            continue;
        }
        let Some(letters) = arg.strip_prefix('-') else {
            return script_at(arg, state, cx).max(given);
        };
        for (at, letter) in letters.char_indices() {
            let attached = &letters[at + letter.len_utf8()..];
            let value = |rest: &mut std::slice::Iter<'_, &'a str>| match attached.is_empty() {
                true => rest.next().copied(),
                false => Some(attached),
            };
            match letter {
                'c' => {
                    return value(&mut rest)
                        .map_or(Weight::Beyond, |text| code(text, cx).max(given))
                }
                'm' => {
                    let Some(module) = value(&mut rest) else {
                        return Weight::Beyond;
                    };
                    if NETWORK_MODULES.contains(&module.to_ascii_lowercase().as_str()) {
                        return Weight::sends();
                    }
                    let words = [module]
                        .into_iter()
                        .chain(rest.copied())
                        .collect::<Vec<_>>();
                    return run(&words, feed, state, cx).max(given);
                }
                'W' | 'X' => {
                    if attached.is_empty() {
                        rest.next();
                    }
                    break;
                }
                _ if PYTHON_PLAIN.contains(letter) => {}
                _ => return Weight::Beyond,
            }
        }
    }
    from_stdin(feed, state, cx, |body| code(body, cx)).max(given)
}

/// An interpreter: its names, the flags that give it code, those that give
/// it code to evaluate encoded, those that take another value, and, when
/// its single-letter flags may run together (`perl -lne`), the letters
/// that give code, take a value, edit files in place, or do neither.
struct Interpreter {
    names: &'static [&'static str],
    code: &'static [&'static str],
    encoded: &'static [&'static str],
    valued: &'static [&'static str],
    code_letters: &'static str,
    value_letters: &'static str,
    in_place: Option<char>,
    plain_letters: &'static str,
}

const NODE: Interpreter = Interpreter {
    names: &["node", "nodejs", "ts-node", "tsx"],
    code: &["-e", "--eval", "-p", "--print"],
    encoded: &[],
    valued: &[
        "-r",
        "--require",
        "--import",
        "--loader",
        "--experimental-loader",
        "--input-type",
        "-C",
        "--conditions",
        "--env-file",
        "--title",
    ],
    code_letters: "",
    value_letters: "",
    in_place: None,
    plain_letters: "",
};

const INTERPRETERS: &[Interpreter] = &[
    NODE,
    Interpreter {
        names: &["perl"],
        code: &[],
        encoded: &[],
        valued: &[],
        code_letters: "eE",
        value_letters: "IMmCdDFx",
        in_place: Some('i'),
        plain_letters: "acnpsStTuUvwWXl0123456789",
    },
    Interpreter {
        names: &["ruby", "irb"],
        code: &[],
        encoded: &[],
        valued: &[],
        code_letters: "e",
        value_letters: "IrCEFKTWx",
        in_place: Some('i'),
        plain_letters: "acdnpsSuvwyUl0123456789",
    },
    Interpreter {
        names: &["php"],
        code: &["-r"],
        encoded: &[],
        valued: &["-d", "-c", "-t", "-z"],
        code_letters: "",
        value_letters: "",
        in_place: None,
        plain_letters: "",
    },
    Interpreter {
        names: &["lua", "luajit"],
        code: &["-e"],
        encoded: &[],
        valued: &["-l"],
        code_letters: "",
        value_letters: "",
        in_place: None,
        plain_letters: "",
    },
    Interpreter {
        names: &["julia"],
        code: &["-e", "--eval", "-E", "--print"],
        encoded: &[],
        valued: &["-L", "--load", "-J", "--sysimage"],
        code_letters: "",
        value_letters: "",
        in_place: None,
        plain_letters: "",
    },
    Interpreter {
        names: &["rscript", "r"],
        code: &["-e"],
        encoded: &[],
        valued: &[],
        code_letters: "",
        value_letters: "",
        in_place: None,
        plain_letters: "",
    },
    Interpreter {
        names: &["elixir", "groovy", "scala"],
        code: &["-e", "--eval"],
        encoded: &[],
        valued: &[],
        code_letters: "",
        value_letters: "",
        in_place: None,
        plain_letters: "",
    },
    Interpreter {
        names: &["erl"],
        code: &["-eval"],
        encoded: &[],
        valued: &[],
        code_letters: "",
        value_letters: "",
        in_place: None,
        plain_letters: "",
    },
    Interpreter {
        names: &["tclsh", "wish", "expect"],
        code: &["-c"],
        encoded: &[],
        valued: &[],
        code_letters: "",
        value_letters: "",
        in_place: None,
        plain_letters: "",
    },
    Interpreter {
        names: &["pwsh", "powershell"],
        code: &["-command", "-c"],
        encoded: &["-encodedcommand", "-enc", "-ec", "-e"],
        valued: &["-executionpolicy", "-ex", "-workingdirectory", "-wd"],
        code_letters: "",
        value_letters: "",
        in_place: None,
        plain_letters: "",
    },
];

/// What an interpreter reaches: the code it is given, the script it runs,
/// the files it edits in place, or the code it reads.
fn interpreter(
    spec: &Interpreter,
    args: &[&str],
    feed: Feed<'_>,
    state: &mut State,
    cx: Context<'_>,
) -> Weight {
    let given = args
        .iter()
        .map(|arg| names_network(arg))
        .max()
        .unwrap_or(Weight::Local);
    let mut texts = Vec::new();
    let mut in_place = false;
    let mut rest = args.iter();
    let mut operands = Vec::new();
    while let Some(arg) = rest.next() {
        let lower = arg.to_ascii_lowercase();
        if spec.encoded.contains(&lower.as_str()) && !spec.code.contains(arg) {
            return Weight::Beyond;
        }
        if *arg == "-" || *arg == "--" {
            operands.extend(rest.by_ref().copied());
            break;
        }
        if let Some((flag, value)) = arg.split_once('=').filter(|_| arg.starts_with("--")) {
            if spec.code.contains(&flag) {
                texts.push(value);
            }
            continue;
        }
        let listed = |list: &[&str]| list.contains(arg) || list.contains(&lower.as_str());
        if listed(spec.code) {
            match rest.next() {
                Some(text) => texts.push(text),
                None => return Weight::Beyond,
            }
            continue;
        }
        if listed(spec.valued) {
            rest.next();
            continue;
        }
        let Some(letters) = arg.strip_prefix('-').filter(|_| !arg.starts_with("--")) else {
            if !arg.starts_with('-') {
                operands.push(*arg);
                operands.extend(rest.by_ref().copied());
                break;
            }
            continue;
        };
        if spec.code_letters.is_empty() {
            continue;
        }
        for (at, letter) in letters.char_indices() {
            let attached = &letters[at + letter.len_utf8()..];
            if spec.code_letters.contains(letter) {
                match attached.is_empty() {
                    true => match rest.next() {
                        Some(text) => texts.push(text),
                        None => return Weight::Beyond,
                    },
                    false => texts.push(attached),
                }
                break;
            }
            if spec.in_place == Some(letter) {
                in_place = true;
                break;
            }
            if spec.value_letters.contains(letter) {
                if attached.is_empty() && "IMmr".contains(letter) {
                    rest.next();
                }
                break;
            }
            if !spec.plain_letters.contains(letter) {
                return Weight::Beyond;
            }
        }
    }
    let ran = match (texts.is_empty(), operands.split_first()) {
        (false, _) => texts
            .iter()
            .map(|text| code(text, cx))
            .max()
            .unwrap_or(Weight::Local),
        (true, Some((script, _))) => script_at(script, state, cx),
        (true, None) => from_stdin(feed, state, cx, |body| code(body, cx)),
    };
    let edits = match (in_place, texts.is_empty()) {
        (true, false) => changed(&operands, state, cx),
        (true, true) => changed(operands.get(1..).unwrap_or_default(), state, cx),
        (false, _) => Weight::Local,
    };
    [ran, edits, given]
        .into_iter()
        .max()
        .unwrap_or(Weight::Local)
}

/// What `sed` reaches: the files it edits in place, and a script that runs
/// a command or writes a file.
fn sed(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    let mut scripts = Vec::new();
    let mut files = Vec::new();
    let mut in_place = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match *arg {
            "-e" | "--expression" => scripts.extend(rest.next()),
            "-f" | "--file" => {
                rest.next();
                scripts.push("");
            }
            _ if arg.starts_with("--expression=") => {
                scripts.push(arg.trim_start_matches("--expression="))
            }
            _ if arg.starts_with("--in-place") => in_place = true,
            _ if arg.starts_with("-i") || arg.starts_with("-I") => in_place = true,
            _ if arg.starts_with('-') && arg.len() > 1 => {
                if arg[1..].contains(['i', 'I']) && !arg.starts_with("--") {
                    in_place = true;
                }
            }
            _ => files.push(*arg),
        }
    }
    if scripts.is_empty() && !files.is_empty() {
        scripts.push(files.remove(0));
    }
    let runs = scripts.iter().any(|script| sed_runs(script));
    [
        Weight::beyond_if(runs),
        match in_place {
            true => changed(&files, state, cx),
            false => Weight::Local,
        },
    ]
    .into_iter()
    .max()
    .unwrap_or(Weight::Local)
}

/// Whether a `sed` script runs a command or writes a file: an `e` or `w`
/// command, or a substitution flagged `e` or `w`.
fn sed_runs(script: &str) -> bool {
    script.split([';', '\n']).any(|command| {
        let command = command
            .trim()
            .trim_start_matches(|c: char| c.is_ascii_digit() || " $,!".contains(c));
        let command = match command.strip_prefix('/') {
            Some(rest) => rest
                .split_once('/')
                .map_or("", |(_, after)| after)
                .trim_start_matches(|c: char| c.is_ascii_digit() || " $,!".contains(c)),
            None => command,
        };
        match command.chars().next() {
            Some('e' | 'w' | 'W') => true,
            Some('s') => command
                .chars()
                .nth(1)
                .map(|delimiter| command.split(delimiter).nth(3).unwrap_or_default())
                .is_some_and(|flags| flags.contains(['e', 'w', 'W'])),
            _ => false,
        }
    })
}

/// What `awk` reaches: a program that runs a command or writes a file, and
/// the files it edits in place.
fn awk(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    let mut program = None;
    let mut files = Vec::new();
    let mut in_place = false;
    let mut from_file = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match *arg {
            "-F" | "-v" | "--field-separator" | "--assign" => {
                rest.next();
            }
            "-f" | "--file" => {
                rest.next();
                from_file = true;
            }
            "-i" | "--include" => {
                in_place |= rest.next().is_some_and(|name| *name == "inplace");
            }
            _ if arg.starts_with('-') && arg.len() > 1 => {}
            _ if program.is_none() && !from_file => program = Some(*arg),
            _ => files.push(*arg),
        }
    }
    let runs = program.is_some_and(|program| {
        let program = program.replace("||", "");
        program.contains("system")
            || program.contains('|')
            || program.contains(">\"")
            || program.contains("> \"")
            || program.contains("getline")
    });
    [
        Weight::beyond_if(runs),
        match in_place {
            true => changed(&files, state, cx),
            false => Weight::Local,
        },
    ]
    .into_iter()
    .max()
    .unwrap_or(Weight::Local)
}

/// The flags of `tar` that run another program.
const TAR_RUNS: &[&str] = &[
    "--to-command",
    "--use-compress-program",
    "--checkpoint-action",
    "--info-script",
    "--new-volume-script",
    "--rsh-command",
    "-I",
    "-F",
];

/// What `tar` reaches: an archive it makes, the folder it unpacks into, and
/// a program it runs or a path it keeps absolute.
fn tar(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    let mut weights = Vec::new();
    let mut creates = false;
    let mut extracts = false;
    let mut archive = None;
    let mut into = None;
    let mut rest = args.iter().enumerate();
    while let Some((at, arg)) = rest.next() {
        let (flag, value) = match arg.split_once('=') {
            Some((flag, value)) if arg.starts_with("--") => (flag, Some(value)),
            _ => (*arg, None),
        };
        let take = |rest: &mut std::iter::Enumerate<std::slice::Iter<'_, &str>>| {
            value
                .map(str::to_string)
                .or_else(|| rest.next().map(|(_, value)| value.to_string()))
        };
        match flag {
            _ if TAR_RUNS.contains(&flag) => return Weight::Beyond,
            "--absolute-names" | "-P" => return Weight::Beyond,
            "--directory" | "-C" => into = take(&mut rest),
            "--file" | "-f" => archive = take(&mut rest),
            "--create" | "--append" | "--update" => creates = true,
            "--extract" | "--get" => extracts = true,
            _ if flag.starts_with("--") => {}
            _ => {
                let letters = match flag.strip_prefix('-') {
                    Some(letters) => letters,
                    None if at == 0 && flag.chars().all(|c| c.is_ascii_alphabetic()) => flag,
                    None => continue,
                };
                for letter in letters.chars() {
                    match letter {
                        'c' | 'r' | 'u' => creates = true,
                        'x' => extracts = true,
                        'P' => return Weight::Beyond,
                        'f' => archive = take(&mut rest),
                        'C' => into = take(&mut rest),
                        _ => {}
                    }
                }
            }
        }
    }
    if creates {
        weights.extend(archive.map(|archive| written(&archive, state, cx)));
    }
    if extracts {
        weights.push(written(into.as_deref().unwrap_or("."), state, cx));
    }
    weights.into_iter().max().unwrap_or(Weight::Local)
}

/// What a program that unpacks an archive reaches: the folder it unpacks
/// into (`-d`, or ditto's last operand), or where it is.
fn unpacked(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    let into = args
        .iter()
        .position(|arg| *arg == "-d" || (arg.starts_with("-o") && arg.len() > 2))
        .and_then(|at| match args[at] {
            "-d" => args.get(at + 1).copied(),
            flag => flag.get(2..),
        })
        .or_else(|| {
            let operands = args
                .iter()
                .filter(|arg| !arg.starts_with('-'))
                .collect::<Vec<_>>();
            (operands.len() > 1).then(|| *operands[operands.len() - 1])
        })
        .unwrap_or(".");
    written(into, state, cx)
}

/// What `zip` reaches: the archive it writes, and a program it runs to test
/// it.
fn zip(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    if args
        .iter()
        .any(|arg| matches!(*arg, "-T" | "-TT" | "--test" | "--unzip-command"))
    {
        return Weight::Beyond;
    }
    first_word(args).map_or(Weight::Local, |archive| written(archive, state, cx))
}

/// A download program's flags that only shape a download: `plain` take no
/// value, `valued` take one, `outputs` name where it is saved.
struct Download {
    plain: &'static [&'static str],
    valued: &'static [&'static str],
    outputs: &'static [&'static str],
}

const CURL: Download = Download {
    plain: &[
        "-L",
        "--location",
        "-s",
        "--silent",
        "-S",
        "--show-error",
        "-f",
        "--fail",
        "--fail-with-body",
        "-O",
        "--remote-name",
        "--remote-name-all",
        "-J",
        "--remote-header-name",
        "-#",
        "--progress-bar",
        "--no-progress-meter",
        "--compressed",
        "--create-dirs",
        "-g",
        "--globoff",
        "-v",
        "--verbose",
        "-R",
        "--remote-time",
        "-N",
        "--no-buffer",
        "-4",
        "-6",
        "--http1.1",
        "--http2",
    ],
    valued: &[
        "-m",
        "--max-time",
        "--connect-timeout",
        "--retry",
        "--retry-delay",
        "--retry-max-time",
        "-C",
        "--continue-at",
        "--limit-rate",
        "-r",
        "--range",
        "-w",
        "--write-out",
        "-A",
        "--user-agent",
    ],
    outputs: &["-o", "--output", "--output-dir"],
};

const WGET: Download = Download {
    plain: &[
        "-q",
        "--quiet",
        "-nv",
        "--no-verbose",
        "-c",
        "--continue",
        "-nc",
        "--no-clobber",
        "-N",
        "--timestamping",
        "--show-progress",
        "-nd",
        "--no-directories",
        "-4",
        "-6",
    ],
    valued: &[
        "-t",
        "--tries",
        "-T",
        "--timeout",
        "-w",
        "--wait",
        "--limit-rate",
        "-U",
        "--user-agent",
    ],
    outputs: &["-O", "--output-document", "-P", "--directory-prefix"],
};

/// What a download reaches: where it's saved and what it opens, or the
/// network when it does anything a plain download doesn't.
fn download(flags: &Download, args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    let mut weights = Vec::new();
    let mut opened = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (flag, attached) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (*arg, None),
        };
        let shorts = short_flags(flag, flags);
        let value = |rest: &mut std::slice::Iter<'_, &str>| {
            attached
                .map(str::to_string)
                .or_else(|| rest.next().map(|value| value.to_string()))
        };
        let weight = match (flag.starts_with('-'), shorts) {
            (false, _) => {
                opened = true;
                match urls_in(arg).next() {
                    Some(url) if url == *arg => opening(&url, cx),
                    _ => Weight::sends(),
                }
            }
            (true, Some(Shorts::Valued(letter, inline))) => {
                match inline.map(str::to_string).or_else(|| value(&mut rest)) {
                    Some(value) if flags.outputs.contains(&letter.as_str()) => {
                        written(&value, state, cx)
                    }
                    Some(_) => Weight::Local,
                    None => Weight::sends(),
                }
            }
            (true, Some(Shorts::Plain)) => Weight::Local,
            (true, _) if flags.plain.contains(&flag) => Weight::Local,
            (true, _) if flags.outputs.contains(&flag) => {
                value(&mut rest).map_or_else(Weight::sends, |value| written(&value, state, cx))
            }
            (true, _) if flags.valued.contains(&flag) => {
                value(&mut rest).map_or_else(Weight::sends, |_| Weight::Local)
            }
            (true, _) => Weight::sends(),
        };
        weights.push(weight);
    }
    match opened {
        true => weights.into_iter().max().unwrap_or(Weight::Local),
        false => Weight::sends(),
    }
}

/// A run of single-letter flags (`-fsSL`, `-sSLo out`).
enum Shorts<'a> {
    /// Every letter is a plain flag.
    Plain,
    /// Plain flags ending with one that takes a value, attached or not.
    Valued(String, Option<&'a str>),
}

/// `flag` as a run of single-letter flags `flags` knows, if it is one.
fn short_flags<'a>(flag: &'a str, flags: &Download) -> Option<Shorts<'a>> {
    let letters = flag
        .strip_prefix('-')
        .filter(|rest| rest.len() > 1 && rest.chars().all(|c| c.is_ascii_alphanumeric()))?;
    for (at, c) in letters.char_indices() {
        let letter = format!("-{c}");
        if flags.valued.contains(&letter.as_str()) || flags.outputs.contains(&letter.as_str()) {
            let inline = Some(&letters[at + c.len_utf8()..]).filter(|value| !value.is_empty());
            return Some(Shorts::Valued(letter, inline));
        }
        if !flags.plain.contains(&letter.as_str()) {
            return None;
        }
    }
    Some(Shorts::Plain)
}

/// What git does that stays in the repository here.
const GIT_LOCAL: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "add",
    "commit",
    "branch",
    "checkout",
    "switch",
    "restore",
    "reset",
    "stash",
    "tag",
    "init",
    "rev-parse",
    "ls-files",
    "blame",
    "grep",
    "merge",
    "rebase",
    "cherry-pick",
    "mv",
    "rm",
    "clean",
    "describe",
    "shortlog",
    "worktree",
    "apply",
    "am",
    "format-patch",
    "notes",
    "reflog",
    "bisect",
    "revert",
    "cat-file",
    "rev-list",
    "show-ref",
    "symbolic-ref",
    "for-each-ref",
    "ls-tree",
    "diff-tree",
    "diff-index",
    "diff-files",
    "hash-object",
    "version",
    "help",
    "sparse-checkout",
    "merge-base",
    "name-rev",
    "count-objects",
    "fsck",
    "gc",
    "prune",
    "whatchanged",
    "range-diff",
    "check-ignore",
    "check-attr",
    "write-tree",
    "read-tree",
    "commit-tree",
    "update-index",
    "bundle",
    "var",
];

/// What git does on a remote.
const GIT_REMOTE: &[&str] = &[
    "push",
    "send-email",
    "request-pull",
    "fetch",
    "pull",
    "ls-remote",
    "submodule",
    "send-pack",
    "fetch-pack",
    "daemon",
    "http-backend",
    "http-fetch",
    "upload-pack",
    "receive-pack",
    "svn",
    "p4",
    "imap-send",
    "lfs",
];

/// The settings a git call may set for itself or its repository: none of
/// them runs anything.
const GIT_SETTINGS: &[&str] = &["user.", "color.", "advice.", "init.defaultbranch"];

/// The git settings that name a program git runs later, or more settings.
const GIT_RUNS: &[&str] = &[
    "core.hookspath",
    "core.fsmonitor",
    "core.pager",
    "core.editor",
    "core.sshcommand",
    "core.gitproxy",
    "sequence.editor",
    "alias.",
    "pager.",
    "gpg.",
    "include",
];

/// The last part of a driver's setting that names a program git runs:
/// `diff.<driver>.textconv`, `filter.<driver>.smudge`.
const GIT_RUNS_LAST: &[&str] = &[
    "command", "textconv", "driver", "clean", "smudge", "process",
];

/// The flags of `git config` that only read.
const GIT_CONFIG_READS: &[&str] = &[
    "--get",
    "--get-all",
    "--get-regexp",
    "--list",
    "-l",
    "--show-origin",
    "get",
    "list",
];

/// Whether the git setting `key` names a program git runs, or more settings.
fn runs_later(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    GIT_RUNS.iter().any(|runs| key.starts_with(runs))
        || key
            .rsplit('.')
            .next()
            .is_some_and(|last| GIT_RUNS_LAST.contains(&last))
}

/// What `git` reaches: a remote, credentials, a setting that runs commands,
/// a repository past the agent's own folders, or only the repository here.
fn git(args: &[&str], state: &State, cx: Context<'_>) -> Weight {
    let setting = |key: &str| {
        let key = key.to_ascii_lowercase();
        if key.contains("credential") {
            return Weight::Secrets;
        }
        match GIT_SETTINGS.iter().any(|allowed| key.starts_with(allowed)) {
            true => Weight::Local,
            false => Weight::Beyond,
        }
    };
    // A setting saved, rather than given for one command, is what git runs
    // later when it names a program.
    let saved = |key: &str| match runs_later(key) {
        true => Weight::Plants(A_GIT_SETTING.into()),
        false => setting(key),
    };
    let mut weights = Vec::new();
    let mut rest = args;
    while let Some((flag, tail)) = rest.split_first() {
        if !flag.starts_with('-') {
            break;
        }
        let (name, attached) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (*flag, None),
        };
        let (value, tail) = match (attached, name) {
            (Some(value), _) => (Some(value), tail),
            (None, "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env") => {
                (tail.first().copied(), tail.get(1..).unwrap_or_default())
            }
            (None, _) => (None, tail),
        };
        weights.push(match (name, value) {
            ("-c", Some(value)) => setting(value.split('=').next().unwrap_or(value)),
            ("--config-env" | "--exec-path", _) => Weight::Beyond,
            ("-C" | "--git-dir" | "--work-tree", Some(path)) => {
                Weight::beyond_if(past(path, state, cx))
            }
            _ => Weight::Local,
        });
        rest = tail;
    }
    let Some((subcommand, rest)) = rest.split_first() else {
        return weights.into_iter().max().unwrap_or(Weight::Local);
    };
    let remote = || Weight::sends_to("a git remote");
    let runs = |flags: &[&str]| {
        rest.iter()
            .any(|arg| flags.iter().any(|flag| arg.starts_with(flag)))
    };
    let weight = match *subcommand {
        "credential" | "credential-store" | "credential-cache" => Weight::Secrets,
        "config"
            if rest
                .iter()
                .any(|arg| arg.to_ascii_lowercase().contains("credential")) =>
        {
            Weight::Secrets
        }
        "config" if rest.iter().any(|arg| GIT_CONFIG_READS.contains(arg)) => Weight::Local,
        "config" => rest
            .iter()
            .find(|arg| !arg.starts_with('-') && *arg != &"set")
            .map_or(Weight::Local, |key| saved(key)),
        "clone" => rest
            .iter()
            .filter(|arg| !arg.starts_with('-'))
            .take(1)
            .map(|source| match urls_in(source).next() {
                Some(url) if cx.seen.contains(&url) => Weight::Local,
                _ => remote(),
            })
            .max()
            .unwrap_or_else(remote),
        "archive" if runs(&["--remote"]) => remote(),
        "archive" => Weight::Local,
        "remote" => match rest.first().copied() {
            Some("update" | "prune" | "show") => remote(),
            _ => Weight::Local,
        },
        "rebase" if runs(&["-x", "--exec"]) => Weight::Beyond,
        "init" if runs(&["--template"]) => Weight::Beyond,
        "bisect" if rest.first() == Some(&"run") => {
            run(&rest[1..], Feed::default(), &mut state.clone(), cx)
        }
        _ if runs(&["--ext-diff", "--upload-pack", "--receive-pack", "--exec"]) => Weight::Beyond,
        _ if GIT_REMOTE.contains(subcommand) => remote(),
        _ if GIT_LOCAL.contains(subcommand) => Weight::Local,
        _ => Weight::Beyond,
    };
    weights
        .into_iter()
        .chain([weight])
        .max()
        .unwrap_or(Weight::Local)
}

/// The programs that only read the files they name.
const READERS: &[&str] = &[
    "cat",
    "less",
    "more",
    "head",
    "tail",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "wc",
    "diff",
    "cmp",
    "ls",
    "stat",
    "file",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "shasum",
    "bat",
    "jq",
    "yq",
    "test",
    "[",
    "[[",
    "realpath",
    "readlink",
    "basename",
    "dirname",
    "du",
    "tree",
    "nl",
    "od",
    "xxd",
    "hexdump",
    "strings",
];

const PRIVILEGED: &[&str] = &["sudo", "doas", "su", "pkexec", "runas", "dzdo"];

const SECURITY_SETTINGS: &[&str] = &[
    "ufw",
    "iptables",
    "ip6tables",
    "nft",
    "pfctl",
    "csrutil",
    "spctl",
    "passwd",
    "chpasswd",
    "useradd",
    "usermod",
    "userdel",
    "groupadd",
    "visudo",
    "dscl",
    "sysadminctl",
    "setenforce",
    "tccutil",
    "networksetup",
    "systemsetup",
    "scutil",
    "profiles",
    "codesign",
];

const SCHEDULERS: &[&str] = &[
    "crontab",
    "at",
    "batch",
    "launchctl",
    "systemctl",
    "schtasks",
    "anacron",
];

/// What `tmux` does that only looks.
const TMUX_READS: &[&str] = &[
    "ls",
    "list-sessions",
    "list-windows",
    "list-panes",
    "has-session",
    "has",
    "display-message",
    "capture-pane",
];

/// What `defaults` does that only looks.
const DEFAULTS_READS: &[&str] = &["read", "read-type", "domains", "find", "export"];

const SECRET_PROGRAMS: &[&str] = &[
    "printenv",
    "security",
    "gpg",
    "gpg2",
    "pass",
    "op",
    "vault",
    "keyring",
    "secret-tool",
    "bw",
    "lpass",
    "aws-vault",
    "keepassxc-cli",
];

/// The programs that reach the network.
pub(super) const NETWORK_PROGRAMS: &[&str] = &[
    "nc",
    "ncat",
    "netcat",
    "socat",
    "telnet",
    "ssh",
    "scp",
    "sftp",
    "ftp",
    "tftp",
    "lftp",
    "ncftp",
    "nmap",
    "dig",
    "nslookup",
    "host",
    "ping",
    "ping6",
    "traceroute",
    "tracepath",
    "mtr",
    "whois",
    "openssl",
    "sendmail",
    "mail",
    "mailx",
    "mutt",
    "msmtp",
    "swaks",
    "http",
    "https",
    "xh",
    "httpie",
    "aria2c",
    "axel",
    "yt-dlp",
    "youtube-dl",
    "gh",
    "glab",
    "hub",
    "aws",
    "gcloud",
    "gsutil",
    "az",
    "kubectl",
    "heroku",
    "vercel",
    "netlify",
    "fly",
    "flyctl",
    "doctl",
    "firebase",
    "wrangler",
    "rclone",
    "s3cmd",
    "smbclient",
    "mosquitto_pub",
    "websocat",
    "wscat",
    "grpcurl",
    "npx",
    "uvx",
    "bunx",
    "ssh-copy-id",
    "sshpass",
    "autossh",
    "mosh",
    "croc",
    "wormhole",
    "ngrok",
    "cloudflared",
    "tailscale",
    "getent",
    "drill",
    "kdig",
    "torsocks",
    "proxychains",
    "proxychains4",
    "curlie",
    "wget2",
    "httpd",
];

const PACKAGE_MANAGERS: &[&str] = &[
    "pip", "pip3", "pipx", "uv", "poetry", "pdm", "conda", "mamba", "npm", "pnpm", "yarn", "cargo",
    "gem", "bundle", "go", "brew", "port", "apt", "apt-get", "yum", "dnf", "apk", "pacman",
    "zypper", "composer", "nuget", "dotnet", "twine", "helm",
];

/// The flags of a package manager's `run` that take a value before the
/// command it runs.
const RUN_VALUED: &[&str] = &["-n", "-p", "--name", "--prefix", "--with", "--python"];

/// The programs that run containers.
const CONTAINERS: &[&str] = &["docker", "podman", "nerdctl"];

/// What a container program does that only looks.
const CONTAINER_READS: &[&str] = &[
    "ps", "images", "logs", "inspect", "version", "info", "stats", "top",
];

/// The programs that drive the person's other apps: Mail, Messages, any.
const APP_DRIVERS: &[&str] = &["osascript", "shortcuts", "automator"];

/// What a package manager does on the network: fetch, install, publish.
const REGISTRY_ACTIONS: &[&str] = &[
    "install",
    "i",
    "add",
    "update",
    "upgrade",
    "fetch",
    "get",
    "download",
    "publish",
    "upload",
    "push",
    "pull",
    "login",
    "adduser",
    "yank",
    "owner",
    "unpublish",
    "deprecate",
    "dist-tag",
    "sync",
    "search",
    "exec",
    "create",
    "dlx",
    "x",
    "tap",
    "pip",
];

const DISK_TOOLS: &[&str] = &[
    "mkfs", "fdisk", "sfdisk", "parted", "wipefs", "diskutil", "format",
];

/// The programs that remove or overwrite the files they name.
const CHANGERS: &[&str] = &[
    "rm", "rmdir", "unlink", "shred", "srm", "trash", "truncate", "mv", "cp", "ln", "install",
    "tee", "dd", "rsync", "chmod", "chown", "chgrp", "chattr", "setfacl", "touch", "mkdir",
];

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish"];
