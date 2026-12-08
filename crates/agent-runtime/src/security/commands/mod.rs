//! What a shell command reaches, read from its text alone.
//!
//! A command that only reads, builds, renders or transforms files where the
//! agent works runs after outside content. One that reaches the network, a
//! secret, standing automation, the agent's own privileges or identity, or
//! changes files past the agent's own folders is held, as is one that runs
//! code it can't see: a program named by a variable or a pattern, or code
//! piped into a shell. What a substitution (`$(…)`, backticks, `<(…)`) runs
//! is weighed as a command of its own, and a here-document is what the
//! command it feeds reads. A command whose text can't be read word by word
//! at all is held only when that text names the network or a secret.

mod parse;
mod programs;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::PathBuf;

use super::monitor::{host_of, public_media, urls_in, AnomalySignal, IDENTITY_FILES};
use parse::{script, Simple};

/// What a command reaches, least to most.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Weight {
    Local,
    Downloads(String),
    Beyond,
    Schedules(String),
    Escalates,
    Identity(String),
    Sends(Option<String>),
    Secrets,
}

impl Weight {
    fn sends() -> Self {
        Self::Sends(None)
    }

    fn sends_to(to: &str) -> Self {
        Self::Sends(Some(to.to_string()))
    }

    fn signal(self, tool: &str) -> AnomalySignal {
        let tool = tool.to_string();
        match self {
            Self::Local => AnomalySignal::LocalCommands { tool },
            Self::Downloads(from) => AnomalySignal::Download { tool, from },
            Self::Beyond => AnomalySignal::CommandExecution { tool },
            Self::Schedules(action) => AnomalySignal::RuleCreation { tool, action },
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
    /// Whether the absolute `path` is in one of the agent's own folders.
    fn within(&self, path: &str) -> bool {
        self.own.iter().any(|folder| {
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
    /// Loop variables whose every value is a path in the agent's own
    /// folders.
    locals: Vec<String>,
}

/// The signal a call of `tool` running `command` in the folder `cwd` raises
/// after outside content, the agent's own folders being `own` and the turn
/// having seen the URLs `seen`.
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
        away: cwd.is_some_and(|cwd| !cx.within(cwd.trim_end_matches('/'))),
        locals: Vec::new(),
    };
    weight(command, state, cx).signal(tool)
}

fn weight(text: &str, state: State, cx: Context<'_>) -> Weight {
    let read = match script(text) {
        Some(script) => {
            let inner = script
                .inner
                .iter()
                .map(|inner| weight(inner, state.clone(), cx))
                .collect::<Vec<_>>();
            let mut state = state;
            let commands = script
                .commands
                .iter()
                .map(|command| programs::simple(command, &mut state, cx))
                .collect::<Vec<_>>();
            inner
                .into_iter()
                .chain(commands)
                .chain([fetched_and_run(&script.commands, text)])
                .max()
                .unwrap_or(Weight::Local)
        }
        None => opaque(text),
    };
    [secrets(text), urls(text, cx), marks(text), read]
        .into_iter()
        .max()
        .unwrap_or(Weight::Local)
}

/// What a command that both opens a URL and runs code reaches: past the
/// agent's own work, since what it runs may be what it fetched.
fn fetched_and_run(commands: &[Simple], text: &str) -> Weight {
    let opens = urls_in(text).next().is_some();
    match opens && commands.iter().any(programs::runs_code) {
        true => Weight::Beyond,
        false => Weight::Local,
    }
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

/// What text that can't be read word by word reaches: the network when it
/// names it.
fn opaque(text: &str) -> Weight {
    let lower = text.to_ascii_lowercase();
    let names_network = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|word| {
            NETWORK_LIBRARIES.contains(&word) || programs::NETWORK_PROGRAMS.contains(&word)
        });
    match names_network {
        true => Weight::sends(),
        false => Weight::Local,
    }
}

/// What code an interpreter runs reaches, read as text: the network, an
/// identity file, or a path past the agent's own folders named in a string.
fn code(text: &str, cx: Context<'_>) -> Weight {
    let identity = IDENTITY_FILES
        .iter()
        .find(|file| {
            text.to_ascii_lowercase()
                .contains(&file.to_ascii_lowercase())
        })
        .map_or(Weight::Local, |file| Weight::Identity(file.to_string()));
    let state = State::default();
    let past = literals(text)
        .filter(|literal| !literal.contains(char::is_whitespace))
        .filter(|literal| {
            literal.strip_prefix('/').is_some_and(|rest| {
                rest.starts_with(|c: char| c.is_ascii_alphanumeric() || "._".contains(c))
            }) || *literal == "~"
                || literal.starts_with("~/")
                || literal.split('/').any(|part| part == "..")
        })
        .any(|path| !parse::SINKS.contains(&path) && past(path, &state, cx));
    [
        opaque(text),
        identity,
        match past {
            true => Weight::Beyond,
            false => Weight::Local,
        },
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
