//! What a shell command reaches, read from its text alone.
//!
//! A command that only reads, builds, renders or transforms files where the
//! agent works runs after outside content. One that reaches the network, a
//! secret, standing automation, the agent's own privileges or identity, or
//! changes files past the agent's own folders is held, as is one that runs
//! code it can't see: a program named by a variable or a pattern, or code
//! piped into a shell. What a substitution (`$(…)`, backticks, `<(…)`) runs
//! is weighed as a command of its own where it stands, a here-document is
//! what the command it feeds reads, and code a command writes and runs is
//! weighed as it runs. A command whose text can't be read word by word is
//! held.

mod parse;
mod programs;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::PathBuf;

use super::monitor::{
    host_of, public_media, urls_in, AnomalySignal, A_GIT_HOOK, A_GIT_SETTING, GIT_CONFIG,
    GIT_HOOKS, IDENTITY_FILES, OWN_CONFIG,
};
use parse::{script, Simple};

/// What a command reaches, least to most. What an agent acting on its own
/// still asks about (code planted for git to run, its identity and own
/// settings, secrets) outranks sending, so a send beside it never hides it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Weight {
    Local,
    Downloads(String),
    Beyond,
    Schedules(String),
    Escalates,
    Sends(Option<String>),
    Plants(String),
    Identity(String),
    Secrets,
}

impl Weight {
    fn sends() -> Self {
        Self::Sends(None)
    }

    fn sends_to(to: &str) -> Self {
        Self::Sends(Some(to.to_string()))
    }

    fn beyond_if(past: bool) -> Self {
        match past {
            true => Self::Beyond,
            false => Self::Local,
        }
    }

    fn signal(self, tool: &str) -> AnomalySignal {
        let tool = tool.to_string();
        match self {
            Self::Local => AnomalySignal::LocalCommands { tool },
            Self::Downloads(from) => AnomalySignal::Download { tool, from },
            Self::Beyond => AnomalySignal::CommandExecution { tool },
            Self::Schedules(action) | Self::Plants(action) => {
                AnomalySignal::RuleCreation { tool, action }
            }
            Self::Escalates => AnomalySignal::PrivilegeEscalation { tool },
            Self::Identity(file) => AnomalySignal::IdentityTampering { tool, file },
            Self::Sends(to) => AnomalySignal::Exfiltration {
                tool,
                to: to.unwrap_or_else(|| NETWORK.to_string()),
            },
            Self::Secrets => AnomalySignal::CredentialAccess { tool },
        }
    }
}

const NETWORK: &str = "the network";

/// What a command may take as the agent's own, and what it may open.
#[derive(Debug, Clone, Copy)]
struct Context<'a> {
    /// The agent's own folders, as the runtime set them.
    own: &'a [String],
    seen: &'a HashSet<String>,
}

impl Context<'_> {
    /// Whether `target`, written by a command running where `state` says,
    /// is the agent's own config.toml at the top of one of its folders.
    fn own_config(&self, target: &str, state: &State) -> bool {
        match target.strip_prefix("./").unwrap_or(target) {
            OWN_CONFIG => state.at_top,
            path => path
                .strip_suffix(OWN_CONFIG)
                .is_some_and(|folder| folder.ends_with('/') && self.is_own(folder)),
        }
    }

    /// Whether the absolute `path` is one of the agent's own folders.
    fn is_own(&self, path: &str) -> bool {
        self.own.iter().any(|own| own == path.trim_end_matches('/'))
    }

    /// Whether the absolute `path` is in one of the agent's own folders:
    /// never one that climbs out of them with `..`.
    fn within(&self, path: &str) -> bool {
        !path.split('/').any(|part| part == "..")
            && self.own.iter().any(|folder| {
                path == folder
                    || path
                        .strip_prefix(folder.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
    }
}

/// What a command's simple commands carry from one to the next.
#[derive(Debug, Clone, Default)]
struct State {
    /// The command runs past the agent's own folders: it started there, or
    /// an earlier `cd` went there.
    away: bool,
    /// The command runs at the top of one of the agent's own folders, where
    /// its own config.toml is.
    at_top: bool,
    /// The command runs inside a repository's `.git`: what git runs later,
    /// a hook or a setting, is what a write there sets up.
    in_git: Option<&'static str>,
    /// Loop variables whose every value is a path in the agent's own
    /// folders.
    locals: Vec<String>,
}

/// The signal a call of `tool` running `command` in the folder `cwd` raises
/// after outside content, the agent's own folders being `own` and the turn
/// having seen the URLs `seen`. A command with no known folder runs past
/// them.
pub(super) fn weigh(
    tool: &str,
    command: &str,
    cwd: Option<&str>,
    own: &[PathBuf],
    seen: &HashSet<String>,
) -> AnomalySignal {
    let own = own
        .iter()
        .map(|folder| folder.to_string_lossy().trim_end_matches('/').to_string())
        .filter(|folder| !folder.is_empty())
        .collect::<Vec<_>>();
    let cx = Context { own: &own, seen };
    let state = State {
        away: cwd.is_none_or(|cwd| !cx.within(cwd.trim_end_matches('/'))),
        at_top: cwd.is_some_and(|cwd| cx.is_own(cwd)),
        in_git: cwd.and_then(git_dir),
        locals: Vec::new(),
    };
    weight(command, state, cx).signal(tool)
}

/// What a write inside `path` sets up when `path` is in a repository's
/// `.git`: a hook in its hooks, else a setting.
fn git_dir(path: &str) -> Option<&'static str> {
    let mut parts = path.split('/').skip_while(|part| *part != ".git");
    parts.next()?;
    Some(match parts.next() {
        Some("hooks") => A_GIT_HOOK,
        _ => A_GIT_SETTING,
    })
}

fn weight(text: &str, state: State, cx: Context<'_>) -> Weight {
    let read = match script(text) {
        Some(script) => {
            let mut state = state;
            script
                .commands
                .iter()
                .map(|command| programs::simple(command, &mut state, cx))
                .chain([made_and_run(&script.commands, text, cx)])
                .max()
                .unwrap_or(Weight::Local)
        }
        None => Weight::Beyond.max(names_network(text)),
    };
    [secrets(text), urls(text, cx), marks(text), read]
        .into_iter()
        .max()
        .unwrap_or(Weight::Local)
}

/// What a command that runs code reaches through what else it does: past
/// the agent's own work when it opens a URL, since what it runs may be what
/// it fetched, and what the code it writes (a here-document, or the words
/// of a command writing a file) reaches.
fn made_and_run(commands: &[Simple], text: &str, cx: Context<'_>) -> Weight {
    if !commands.iter().any(programs::runs_code) {
        return Weight::Local;
    }
    let written = commands
        .iter()
        .filter(|command| command.stdin.is_some() || programs::writes_a_file(command))
        .flat_map(|command| command.stdin.iter().chain(&command.words))
        .map(|text| code(text, cx))
        .max()
        .unwrap_or(Weight::Local);
    Weight::beyond_if(urls_in(text).next().is_some()).max(written)
}

const SECRET_PATHS: &[&str] = &[
    ".ssh",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    ".aws/credentials",
    ".aws/config",
    ".netrc",
    ".git-credentials",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".docker/config.json",
    ".kube/config",
    ".gnupg",
    ".vault-token",
    ".password-store",
    ".config/gh/hosts.yml",
    ".config/gcloud",
    ".azure/",
    ".codex/auth.json",
    ".claude/.credentials",
    "credentials.json",
    "/etc/shadow",
    "/etc/sudoers",
    "/environ",
    "keychain",
    ".cargo/credentials",
    ".bash_history",
    ".zsh_history",
    ".python_history",
    ".node_repl_history",
    ".psql_history",
    ".mysql_history",
    "login data",
    "cookies.sqlite",
    "binarycookies",
    "default/cookies",
    "vault.db",
    "vault.json",
    ".pem",
    ".p12",
    ".pfx",
    ".kdbx",
];

/// The parts of a variable's name (split at `_`) that say it holds a
/// secret.
const SECRET_PARTS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASSWD",
    "PASS",
    "PASSPHRASE",
    "KEY",
    "APIKEY",
    "PAT",
    "DSN",
    "CREDENTIAL",
    "CREDENTIALS",
];

/// What a variable's name says when it holds a secret across its parts.
const SECRET_NAMES: &[&str] = &["DATABASE_URL"];

fn secrets(text: &str) -> Weight {
    let lower = text.to_ascii_lowercase();
    let path = SECRET_PATHS.iter().any(|part| lower.contains(part));
    let env_file = lower
        .split(|c: char| c.is_whitespace() || "'\"=<>;|&()".contains(c))
        .map(|word| word.rsplit('/').next().unwrap_or(word))
        .any(|name| name == ".env" || name == ".envrc" || name.starts_with(".env."));
    let named = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| {
            word.chars().any(|c| c.is_ascii_uppercase())
                && !word.chars().any(|c| c.is_ascii_lowercase())
        })
        .any(|word| {
            word.split('_').any(|part| SECRET_PARTS.contains(&part))
                || SECRET_NAMES.iter().any(|name| word.contains(name))
        });
    match path || env_file || named {
        true => Weight::Secrets,
        false => Weight::Local,
    }
}

fn urls(text: &str, cx: Context<'_>) -> Weight {
    urls_in(text)
        .map(|url| opening(&url, cx))
        .max()
        .unwrap_or(Weight::Local)
}

/// What opening `url` reaches: nothing new when the turn was given it, a
/// download when it names public media, else a send.
fn opening(url: &str, cx: Context<'_>) -> Weight {
    let host = host_of(url).map(str::to_string);
    match (cx.seen.contains(url), public_media(url)) {
        (true, _) => Weight::Local,
        (false, true) => Weight::Downloads(host.unwrap_or_default()),
        (false, false) => Weight::Sends(host),
    }
}

/// What in any text reaches the network, read or not, beside a URL's
/// `scheme://`.
const NETWORK_MARKS: &[&str] = &[
    "/dev/tcp/",
    "/dev/udp/",
    "http.client",
    "http.request",
    "https.request",
    "http.get",
    "https.get",
    "net.connect",
    "net.socket",
    "io::socket",
    "net::",
    "invoke-webrequest",
    "invoke-restmethod",
    "system.net",
];

/// The schemes of a `scheme://` that stays on this computer. `http` and
/// `https` are weighed as URLs.
const LOCAL_SCHEMES: &[&str] = &["file", "http", "https"];

fn marks(text: &str) -> Weight {
    let lower = text.to_ascii_lowercase();
    let scheme = lower.match_indices("://").any(|(at, _)| {
        let scheme = lower[..at]
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || "+-.".contains(c)))
            .next()
            .unwrap_or_default();
        !scheme.is_empty() && !LOCAL_SCHEMES.contains(&scheme)
    });
    match scheme || NETWORK_MARKS.iter().any(|mark| lower.contains(mark)) {
        true => Weight::sends(),
        false => Weight::Local,
    }
}

/// The libraries and calls that reach the network from code, beside the
/// programs that do ([`programs::NETWORK_PROGRAMS`]).
const NETWORK_LIBRARIES: &[&str] = &[
    "curl",
    "wget",
    "requests",
    "urllib",
    "urllib2",
    "urllib3",
    "httplib",
    "httplib2",
    "httpx",
    "aiohttp",
    "pycurl",
    "socket",
    "smtplib",
    "ftplib",
    "paramiko",
    "boto3",
    "botocore",
    "fetch",
    "axios",
    "xmlhttprequest",
    "websocket",
    "lwp",
];

/// What code reaches the network through beside the words it names: a
/// socket, a client or a server by its call or module.
const CODE_NETWORK_MARKS: &[&str] = &[
    "tcpsocket",
    "udpsocket",
    "net/http",
    "open-uri",
    "urlopen",
    "dgram",
    "tls.connect",
    "zsh/net",
    "ztcp",
    "fsockopen",
    "curl_init",
    "stream_socket_client",
    "http::tiny",
    "lwp::",
    "xmlrpc",
    "telnetlib",
    "open_connection",
    "httpd",
];

/// What code that names the network reaches: its words a library or a
/// program that reaches it, or one of [`CODE_NETWORK_MARKS`].
fn names_network(text: &str) -> Weight {
    let lower = text.to_ascii_lowercase();
    let named = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|word| {
            NETWORK_LIBRARIES.contains(&word) || programs::NETWORK_PROGRAMS.contains(&word)
        });
    match named || CODE_NETWORK_MARKS.iter().any(|mark| lower.contains(mark)) {
        true => Weight::sends(),
        false => Weight::Local,
    }
}

/// How code reads the whole environment, its secrets with it, and how it
/// reads one variable of it instead (`os.environ[…]`, `process.env.HOME`).
const ENVIRONMENTS: &[(&str, &[&str])] = &[
    ("os.environ", &["[", ".get(", ".setdefault(", ".pop("]),
    ("process.env", &["[", "."]),
    ("env.to_h", &[]),
    ("env.to_a", &[]),
    ("env.each", &[]),
    ("env.inspect", &[]),
    ("%env", &[]),
    ("getenv()", &[]),
    ("system.getenv()", &[]),
];

/// Whether code reads the whole environment.
fn dumps_environment(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ENVIRONMENTS.iter().any(|(reads, one)| {
        lower.match_indices(reads).any(|(at, _)| {
            let after = &lower[at + reads.len()..];
            !one.iter().any(|one| after.starts_with(one))
        })
    })
}

/// What code an interpreter runs reaches, read as text: the network, an
/// identity file, the whole environment, a path past the agent's own
/// folders named in a string, or a command a string runs.
fn code(text: &str, cx: Context<'_>) -> Weight {
    let identity = IDENTITY_FILES
        .iter()
        .find(|file| {
            text.to_ascii_lowercase()
                .contains(&file.to_ascii_lowercase())
        })
        .map_or(Weight::Local, |file| Weight::Identity(file.to_string()));
    let environment = match dumps_environment(text) {
        true => Weight::Secrets,
        false => Weight::Local,
    };
    let state = State::default();
    let (paths, sentences): (Vec<&str>, Vec<&str>) =
        literals(text).partition(|literal| !literal.contains(char::is_whitespace));
    let past = paths
        .into_iter()
        .filter(|literal| {
            literal.strip_prefix('/').is_some_and(|rest| {
                rest.starts_with(|c: char| c.is_ascii_alphanumeric() || "._".contains(c))
            }) || *literal == "~"
                || literal.starts_with("~/")
                || literal.split('/').any(|part| part == "..")
        })
        .any(|path| !parse::SINKS.contains(&path) && past(path, &state, cx));
    let commands = sentences
        .into_iter()
        .filter(|sentence| programs::names_a_program(sentence))
        .map(|sentence| weight(sentence, state.clone(), cx))
        .max()
        .unwrap_or(Weight::Local);
    [
        names_network(text),
        identity,
        environment,
        Weight::beyond_if(past),
        commands,
    ]
    .into_iter()
    .max()
    .unwrap_or(Weight::Local)
}

/// The string literals in code: what is between matching quotes.
fn literals(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || loop {
        let at = rest.find(['\'', '"', '`'])?;
        let quote = rest[at..].chars().next()?;
        let body = &rest[at + 1..];
        let end = body.find(quote)?;
        rest = &body[end + 1..];
        if end > 0 {
            return Some(&body[..end]);
        }
    })
}

/// Whether `path` is past the agent's own folders: up a level, the home
/// folder, a variable not a loop's over the agent's own files, absolute
/// outside its folders, or relative where an earlier `cd` left them.
fn past(path: &str, state: &State, cx: Context<'_>) -> bool {
    let local = state.locals.iter().find_map(|name| {
        path.strip_prefix(&format!("${{{name}}}"))
            .or_else(|| path.strip_prefix(&format!("${name}")))
            .filter(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
    });
    let path = match local {
        Some(rest) => rest.trim_start_matches('/'),
        None => path,
    };
    path.split('/').any(|part| part == "..")
        || path.starts_with('~')
        || path.starts_with('$')
        || (path.starts_with('/') && !cx.within(path))
        || (state.away && !path.starts_with('/'))
}
