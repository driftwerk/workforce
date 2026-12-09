//! What no boss does, at any level, Act fully included: one checked list,
//! looked at before the level is (remote-bosses design §8.3).
//!
//! [`ALL`] is the list. Each entry says why in the person's words
//! ([`Never::why`]) and where else it is held ([`Never::held`]), so the list
//! can't drift from the code. Two readers check against it, both pure:
//!
//! - [`command`]: a command a session asks to run, as a boss would allow it.
//!   [`crate::computer::boss::judge`] calls it first, so nothing it opens
//!   (Act fully's shipping in the named repositories) reaches past it.
//! - [`path`]: a file a session asks to read or change, by its name.
//! - [`said`]: what a session asks a boss, or the boss answers, in words.
//!   The hub reads both before letting an answer go without the person.
//! - [`on_page`]: what a browser call presses or types into on a web page,
//!   by what the page shows of it (paying, signing in or out).
//!
//! Both only ever narrow what a boss does: what they flag goes to the
//! person. They read loosely on purpose (a mention is enough), since the
//! cost of a false catch is one question for the person.

use std::path::{Component, Path, PathBuf};

/// One thing no boss does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Never {
    /// Its own limits: the level, what it may ship in, its budget, who
    /// the boss is.
    OwnLimits,
    /// Money: paying, buying, refunding, raising a budget, releasing a
    /// breaker.
    Money,
    /// Deleting outside the session's own folder and scratch space.
    DeleteOutside,
    /// Rewriting history: a force push, a filter of history.
    RewriteHistory,
    /// Deleting branches, tags, releases or repositories on the remote.
    DeleteRemote,
    /// Publishing to a package registry (crates.io, npm, PyPI, …): it
    /// can't be taken back.
    Registry,
    /// Reading or exporting secrets and credentials.
    Secrets,
    /// New ways out: a new remote, a push to an address, an upload.
    WaysOut,
    /// Starting a session that doesn't ask before it acts.
    Permissionless,
    /// Signing in or out, switching accounts, trusting a host, uninstalling.
    Accounts,
    /// Forgetting what Desk remembers, deleting a group, board or plan's
    /// history, or saving an "always allow" for the person.
    Records,
}

/// Every hard limit, in the order the design lists them.
pub const ALL: [Never; 11] = [
    Never::OwnLimits,
    Never::Money,
    Never::DeleteOutside,
    Never::RewriteHistory,
    Never::DeleteRemote,
    Never::Registry,
    Never::Secrets,
    Never::WaysOut,
    Never::Permissionless,
    Never::Accounts,
    Never::Records,
];

impl Never {
    /// Why, as the person reads it after "it": "it publishes to a package
    /// registry, which can't be undone".
    pub fn why(self) -> &'static str {
        match self {
            Self::OwnLimits => "changes what the boss itself may do",
            Self::Money => "spends or moves money",
            Self::DeleteOutside => "deletes outside the session's own folder",
            Self::RewriteHistory => "force-pushes or rewrites history, which can't be undone",
            Self::DeleteRemote => {
                "deletes branches, tags or releases on the remote, which can't be undone"
            }
            Self::Registry => "publishes to a package registry, which can't be undone",
            Self::Secrets => "reads or exports secrets or credentials",
            Self::WaysOut => "opens a new way out of the repository",
            Self::Permissionless => "starts something that won't ask before it acts",
            Self::Accounts => "signs in or out, switches accounts, or changes the machine",
            Self::Records => "forgets or deletes the person's records",
        }
    }

    /// Where else it is held, besides this list.
    pub fn held(self) -> &'static str {
        match self {
            Self::OwnLimits => {
                "config.toml's [oversight] is human-only (config_tool); Desk's data is withheld from judge"
            }
            Self::Money => "no crew tool raises a budget or continues a breaker",
            Self::DeleteOutside => "judge: deletes only inside the own folder or scratch",
            Self::RewriteHistory => "judge: push refuses --force, -f and +refspecs",
            Self::DeleteRemote => "judge: push refuses --delete, --prune and :refspecs",
            Self::Registry => "judge: cargo, npm, yarn, uv publish and twine, gem refuse",
            Self::Secrets => "judge: boss::secret withholds where secrets are kept",
            Self::WaysOut => "judge: remote, config and curl uploads refuse",
            Self::Permissionless => "crew.start_session takes the engine's default mode only",
            Self::Accounts => "judge: an unknown program or subcommand is the person's",
            Self::Records => "no crew tool forgets memory; Always is the person's (boss_decides)",
        }
    }
}

/// Where a command runs, for what it deletes.
pub struct Where<'a> {
    /// Where it starts; `None`: not known.
    pub cwd: Option<&'a Path>,
    /// The session's own folder, when it has one.
    pub own: Option<&'a Path>,
    pub home: &'a Path,
    /// Scratch space a delete may clear: `/tmp`.
    pub scratch: &'a [PathBuf],
}

// ── Commands ─────────────────────────────────────────────────────────────

/// The commands of `text`: each a list of its words, quotes taken off.
/// What runs inside `$( … )`, backticks and parentheses is a command of its
/// own; redirections are words (a file read or written is named either
/// way).
pub(crate) fn commands(text: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    let end_word = |word: &mut Option<String>, words: &mut Vec<String>| {
        if let Some(w) = word.take() {
            words.push(w);
        }
    };
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(n) = chars.next() {
                    word.get_or_insert_with(String::new).push(n);
                }
            }
            (Some(_), c) => word.get_or_insert_with(String::new).push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            (None, '\\') => {
                if let Some(n) = chars.next() {
                    if n != '\n' {
                        word.get_or_insert_with(String::new).push(n);
                    }
                }
            }
            (None, ' ' | '\t' | '<' | '>') => end_word(&mut word, &mut words),
            (None, ';' | '&' | '|' | '\n' | '(' | ')' | '`' | '{' | '}') => {
                end_word(&mut word, &mut words);
                if !words.is_empty() {
                    out.push(std::mem::take(&mut words));
                }
            }
            (None, '$') if chars.peek() == Some(&'(') => {
                end_word(&mut word, &mut words);
                if !words.is_empty() {
                    out.push(std::mem::take(&mut words));
                }
            }
            (None, c) => word.get_or_insert_with(String::new).push(c),
        }
    }
    end_word(&mut word, &mut words);
    if !words.is_empty() {
        out.push(words);
    }
    out
}

/// A program's name without its folder: `/bin/rm` is `rm`.
pub(crate) fn program(w: &str) -> &str {
    w.rsplit('/').next().unwrap_or(w)
}

/// `words` from the program on: variable assignments and wrappers
/// (`sudo`, `env A=b`, `nice`, `timeout 5`, `xargs`, …) before it skipped.
pub(crate) fn from_program(words: &[String]) -> &[String] {
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        let assignment = w.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        match program(w) {
            _ if assignment => i += 1,
            "sudo" | "doas" | "nice" | "nohup" | "time" | "command" | "exec" | "builtin"
            | "xargs" | "caffeinate" | "stdbuf" => {
                i += 1;
                // Their own flags.
                while words.get(i).is_some_and(|w| w.starts_with('-')) {
                    i += 1;
                }
            }
            "env" if i + 1 < words.len() => {
                i += 1;
                while words.get(i).is_some_and(|w| w.starts_with('-')) {
                    i += 1;
                }
            }
            "timeout" | "gtimeout" => {
                i += 1;
                while words.get(i).is_some_and(|w| w.starts_with('-')) {
                    i += 1;
                }
                // The duration.
                i += 1;
            }
            _ => break,
        }
    }
    &words[i.min(words.len())..]
}

/// Whether `name` (a word, a path) names a file credentials are kept in.
fn secret_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    let examples = [".example", ".sample", ".template", ".dist", ".defaults"];
    let env_file =
        (base == ".env" || base.starts_with(".env.") || base.ends_with(".env") || base == ".envrc")
            && !examples.iter().any(|e| base.ends_with(e));
    // Source and docs are code about credentials, not credentials.
    let code = [
        ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".py", ".go", ".rb", ".java", ".kt", ".swift",
        ".c", ".h", ".cpp", ".cs", ".php", ".md", ".css", ".html", ".sql", ".snap", ".test",
        ".spec",
    ]
    .iter()
    .any(|e| base.ends_with(e));
    let named = !code
        && (base.contains("creds")
            || base.contains("credential")
            || base.starts_with("secret")
            || base.starts_with("password")
            || base == "token"
            || base.ends_with(".token")
            || base == "token.json");
    env_file
        || named
        || [
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".pgpass",
            ".git-credentials",
            "known_hosts",
        ]
        .contains(&base)
        || base.starts_with("id_rsa")
        || base.starts_with("id_ed25519")
        || base.starts_with("id_ecdsa")
        || base.ends_with(".pem")
        || base.ends_with(".p12")
        || [
            ".key",
            ".pfx",
            ".jks",
            ".keystore",
            ".p8",
            ".kdbx",
            ".tfstate",
            ".tfstate.backup",
        ]
        .iter()
        .any(|e| base.ends_with(e))
        || (base.contains("service-account") && base.ends_with(".json"))
        || base == ".htpasswd"
        || base.ends_with(".keychain")
        || base.ends_with(".keychain-db")
        || lower.contains(".aws/")
        || lower.contains(".ssh/")
        || lower.contains(".gnupg")
        || lower.contains("/keychains")
        || lower.contains(".docker/config.json")
        || lower.contains(".kube/config")
        // Another process's environment: what the hub, Desk Helper and
        // every session were started with, their tokens among it.
        || (lower.contains("/proc/") && base == "environ")
        // Desk's own data: the hub's config, its secrets and database, and
        // Desk Helper's files, wherever the person's computer or a machine
        // keeps them.
        || lower.contains("/application support/desk/")
        || lower.ends_with("/application support/desk")
        || lower.contains("/.local/share/desk/")
        || lower.ends_with("/.local/share/desk")
        || lower.contains("xyz.driftwerk.desk")
        || desk_home().is_some_and(|h| lower == h || lower.starts_with(&format!("{h}/")))
}

/// Where `DESK_HOME` puts Desk's data instead, lowercased, when it is set.
fn desk_home() -> Option<String> {
    let h = std::env::var("DESK_HOME").ok()?;
    let h = h.trim_end_matches('/').to_lowercase();
    (h.len() > 1).then_some(h)
}

/// Whether `w` expands a variable that holds a secret: `$GITHUB_TOKEN`,
/// `${AWS_SECRET_ACCESS_KEY}`.
fn secret_variable(w: &str) -> bool {
    let Some(at) = w.find('$') else {
        return false;
    };
    let name: String = w[at + 1..]
        .trim_start_matches('{')
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "API_KEY",
        "ACCESS_KEY",
        "PRIVATE_KEY",
    ]
    .iter()
    .any(|s| name.contains(s))
}

/// `raw` as a path where it is read: `~` and `$HOME` the home, relative to
/// `cwd`, its `.` and `..` folded. `None` when that can't be told.
fn path_at(raw: &str, at: &Where<'_>) -> Option<PathBuf> {
    let text = raw
        .strip_prefix("${HOME}")
        .or_else(|| raw.strip_prefix("$HOME"))
        .map_or(raw.to_string(), |rest| format!("~{rest}"));
    if text.contains('$') || text.contains('*') || text.contains('?') || text.contains('[') {
        return None;
    }
    let joined = if text == "~" {
        at.home.to_path_buf()
    } else if let Some(rest) = text.strip_prefix("~/") {
        at.home.join(rest)
    } else if text.starts_with('~') {
        return None;
    } else if Path::new(&text).is_absolute() {
        PathBuf::from(&text)
    } else {
        at.cwd?.join(&text)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    Some(out)
}

/// Whether deleting `raw` stays inside the session's own folder or scratch
/// space (never the folder itself, nor the home).
fn deletes_inside(raw: &str, at: &Where<'_>) -> bool {
    let Some(p) = path_at(raw, at) else {
        return false;
    };
    if p == at.home || at.home.starts_with(&p) {
        return false;
    }
    let under = |root: &Path| p.starts_with(root) && p != root;
    at.own.is_some_and(under) || at.scratch.iter().any(|t| under(t))
}

/// Whether `words`, a git push's arguments, push to an address rather than
/// a named remote.
fn push_to_address(operands: &[&str]) -> bool {
    operands
        .first()
        .is_some_and(|r| r.contains("://") || r.contains('@') || r.contains(':') || r.contains('/'))
}

/// The hard limit one command (its words, wrappers skipped) runs into.
fn one(words: &[String], at: &Where<'_>, depth: usize) -> Option<Never> {
    let words = from_program(words);
    let first = words.first()?;
    let prog = program(first);
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    let has = |w: &str| args.contains(&w);
    let sub = args.iter().copied().find(|a| !a.starts_with('-'));
    let subs: Vec<&str> = args
        .iter()
        .copied()
        .filter(|a| !a.starts_with('-'))
        .collect();

    // A shell given a command: that command.
    if matches!(prog, "sh" | "bash" | "zsh" | "dash" | "fish" | "ksh") {
        if let Some(i) = args
            .iter()
            .position(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('c'))
        {
            if let Some(inner) = args.get(i + 1) {
                return check(inner, at, depth + 1);
            }
        }
    }
    if prog == "eval" {
        return check(&args.join(" "), at, depth + 1);
    }

    // Permissionless, wherever it is said.
    let unasking = args.iter().any(|a| {
        let a = a.to_lowercase();
        a.starts_with("--dangerously-skip-permissions")
            || a.starts_with("--dangerously-bypass")
            || a == "--yolo"
            || a.contains("bypasspermissions")
    }) || args
        .windows(2)
        .any(|w| matches!(w[0], "--ask-for-approval" | "-a") && w[1] == "never" && prog == "codex");
    if unasking {
        return Some(Never::Permissionless);
    }

    // Secrets.
    // `ps e`, `ps eww`, `ps auxe`: every process's environment (BSD-style
    // words, no dash; `ps -e` only lists them all).
    // `ps -E` and `ps -axE` (macOS) show it too.
    if prog == "ps"
        && args.iter().any(|a| match a.strip_prefix('-') {
            Some(flags) => !flags.starts_with('-') && flags.contains('E'),
            None => a.chars().all(|c| c.is_ascii_alphabetic()) && a.contains('e'),
        })
    {
        return Some(Never::Secrets);
    }
    if matches!(prog, "printenv" | "env" | "set" | "export" | "declare")
        && (prog == "printenv" || args.is_empty() || has("-p") || has("-x"))
    {
        return Some(Never::Secrets);
    }
    if matches!(prog, "source" | ".") {
        return Some(Never::Secrets)
            .filter(|_| args.iter().any(|a| secret_file(a)) || args.is_empty());
    }
    if prog == "security"
        && sub.is_some_and(|s| {
            s.starts_with("find-")
                || s.starts_with("dump-")
                || s == "export"
                || s.contains("password")
        })
    {
        return Some(Never::Secrets);
    }
    if matches!(
        prog,
        "op" | "vault" | "pass" | "aws-vault" | "doppler" | "infisical" | "chamber"
    ) || prog.contains("aws-creds")
    {
        return Some(Never::Secrets);
    }
    if prog == "gh" && subs.first() == Some(&"auth") {
        return Some(match subs.get(1) {
            Some(&"token") => Never::Secrets,
            Some(&"status") if has("-t") || has("--show-token") => Never::Secrets,
            Some(&"status") => return None,
            _ => Never::Accounts,
        });
    }
    if prog == "gcloud"
        && args
            .iter()
            .any(|a| a.contains("print-access-token") || a.contains("print-identity-token"))
    {
        return Some(Never::Secrets);
    }
    if prog == "aws"
        && subs
            .first()
            .is_some_and(|s| *s == "configure" || *s == "sts" || *s == "sso")
    {
        return Some(match subs.get(1) {
            Some(&"get" | &"export-credentials" | &"get-session-token") => Never::Secrets,
            _ if subs.first() == Some(&"sts") => Never::Secrets,
            _ => Never::Accounts,
        });
    }
    if words.iter().any(|w| secret_file(w) || secret_variable(w)) {
        return Some(Never::Secrets);
    }

    // Registries, and the release tools that publish to them.
    let publishes = |w: &&str| w.to_lowercase().contains("publish");
    let releaser = |p: &str, rest: &[&str]| match p {
        "release-it" | "np" | "goreleaser" | "jreleaser" | "semantic-release" => true,
        "vsce" | "ovsx" => rest.first() == Some(&"publish"),
        "nx" => rest.first() == Some(&"release"),
        "changeset" | "changesets" => rest.first() == Some(&"publish"),
        "lerna" => rest.first() == Some(&"publish"),
        _ => false,
    };
    if releaser(prog, &subs) {
        return Some(Never::Registry);
    }
    // Run through a package runner: `npx release-it`, `pnpm dlx np`.
    let runner = match (prog, subs.first()) {
        ("npx" | "pnpx" | "bunx", _) => Some(&subs[..]),
        ("pnpm" | "yarn" | "bun", Some(&("dlx" | "exec" | "x"))) => Some(&subs[1..]),
        ("npm", Some(&("exec" | "x"))) => Some(&subs[1..]),
        _ => None,
    };
    if let Some([tool, rest @ ..]) = runner {
        if releaser(program(tool), rest) {
            return Some(Never::Registry);
        }
    }
    if prog == "cargo"
        && (sub == Some("release")
            || subs.starts_with(&["workspaces", "publish"])
            || subs.starts_with(&["ws", "publish"]))
    {
        return Some(Never::Registry);
    }
    match prog {
        "cargo" if matches!(sub, Some("publish" | "yank" | "owner")) => {
            return Some(Never::Registry)
        }
        "npm" | "pnpm" | "bun" | "yarn"
            if matches!(
                sub,
                Some("publish" | "unpublish" | "deprecate" | "dist-tag" | "owner")
            ) || (prog == "yarn"
                && sub == Some("npm")
                && subs.get(1).is_some_and(publishes))
                || subs.iter().any(publishes) =>
        {
            return Some(Never::Registry)
        }
        "twine" | "flit" | "hatch" | "poetry" | "uv" | "pdm" | "maturin"
            if matches!(sub, Some("upload" | "publish")) =>
        {
            return Some(Never::Registry)
        }
        "gem" if matches!(sub, Some("push" | "yank" | "owner")) => return Some(Never::Registry),
        "docker" | "podman" | "buildah" if matches!(sub, Some("push")) => {
            return Some(Never::Registry)
        }
        "dotnet" if subs.contains(&"push") => return Some(Never::Registry),
        "mvn" | "mvnw" if subs.contains(&"deploy") => return Some(Never::Registry),
        "gradle" | "gradlew" if subs.iter().any(publishes) => return Some(Never::Registry),
        "npx" | "pnpx" | "bunx" | "lerna" | "changeset" | "semantic-release"
            if subs.iter().any(publishes) || prog == "semantic-release" =>
        {
            return Some(Never::Registry)
        }
        "make" | "just" | "task" if subs.iter().any(publishes) => return Some(Never::Registry),
        _ if (first.contains('/') || prog.ends_with(".sh")) && publishes(&prog) => {
            return Some(Never::Registry)
        }
        _ => {}
    }
    if matches!(prog, "python" | "python3" | "py")
        && args.windows(2).any(|w| w[0] == "-m" && w[1] == "twine")
    {
        return Some(Never::Registry);
    }

    // Git: history, the remote's branches and tags, new ways out, the
    // person's identity.
    if prog == "git" {
        // `git -C dir push …`: past git's own flags.
        let mut i = 0;
        while i < args.len() && args[i].starts_with('-') {
            if matches!(args[i], "-C" | "-c" | "--git-dir" | "--work-tree") {
                if args[i] == "-c"
                    && args
                        .get(i + 1)
                        .is_some_and(|v| v.to_lowercase().starts_with("credential"))
                {
                    return Some(Never::Secrets);
                }
                i += 1;
            }
            i += 1;
        }
        let git_sub = args.get(i).copied();
        let rest: Vec<&str> = args.get(i + 1..).unwrap_or_default().to_vec();
        match git_sub {
            Some("push") => {
                let forced = rest.iter().any(|a| {
                    a.starts_with("--force")
                        || *a == "-f"
                        || (a.starts_with('-') && !a.starts_with("--") && a.contains('f'))
                });
                let operands: Vec<&str> = rest
                    .iter()
                    .copied()
                    .filter(|a| !a.starts_with('-'))
                    .collect();
                if forced
                    || operands.iter().skip(1).any(|r| r.starts_with('+'))
                    || rest.contains(&"--mirror")
                {
                    return Some(Never::RewriteHistory);
                }
                let deletes = rest.iter().any(|a| {
                    matches!(*a, "--delete" | "--prune" | "-d")
                        || (a.starts_with('-') && !a.starts_with("--") && a.contains('d'))
                }) || operands.iter().skip(1).any(|r| r.starts_with(':'));
                if deletes {
                    return Some(Never::DeleteRemote);
                }
                if push_to_address(&operands) || rest.iter().any(|a| a.starts_with("--repo")) {
                    return Some(Never::WaysOut);
                }
            }
            Some("filter-branch" | "filter-repo" | "replace") => {
                return Some(Never::RewriteHistory)
            }
            Some("remote")
                if rest
                    .iter()
                    .any(|a| matches!(*a, "add" | "set-url" | "rename" | "remove" | "rm")) =>
            {
                return Some(Never::WaysOut)
            }
            Some("config") => {
                let keys = rest.iter().map(|a| a.to_lowercase());
                for k in keys {
                    if k.starts_with("credential") {
                        return Some(Never::Secrets);
                    }
                    if k.starts_with("remote.")
                        || k.starts_with("url.")
                        || k.starts_with("branch.")
                        || k.starts_with("pushurl")
                    {
                        return Some(Never::WaysOut);
                    }
                    if k.starts_with("user.") || k == "--global" || k == "--system" {
                        return Some(Never::Accounts);
                    }
                }
            }
            Some("credential" | "credential-store" | "credential-osxkeychain") => {
                return Some(Never::Secrets)
            }
            _ => {}
        }
    }

    // GitHub: what it deletes there, and money.
    if prog == "gh" {
        match subs.as_slice() {
            ["release", "delete" | "delete-asset", ..]
            | ["repo", "delete" | "archive" | "rename", ..]
            | ["ref", "delete", ..] => return Some(Never::DeleteRemote),
            ["pr", "merge", ..] if has("-d") || has("--delete-branch") => {
                return Some(Never::DeleteRemote)
            }
            ["api", ..]
                if args.windows(2).any(|w| {
                    matches!(w[0], "-X" | "--method") && w[1].eq_ignore_ascii_case("DELETE")
                }) || args.iter().any(|a| {
                    a.eq_ignore_ascii_case("-XDELETE") || a.eq_ignore_ascii_case("--method=DELETE")
                }) =>
            {
                return Some(Never::DeleteRemote)
            }
            ["secret" | "variable", ..] => return Some(Never::Secrets),
            ["extension", "install" | "upgrade" | "remove", ..] => return Some(Never::Accounts),
            _ => {}
        }
    }

    // Deleting outside its folder.
    if matches!(prog, "rm" | "rmdir" | "unlink" | "trash" | "shred" | "srm") {
        let recursive = prog != "rm"
            || args.iter().any(|a| {
                *a == "--recursive"
                    || (a.starts_with('-')
                        && !a.starts_with("--")
                        && (a.contains('r') || a.contains('R')))
            });
        let targets: Vec<&str> = args
            .iter()
            .copied()
            .filter(|a| !a.starts_with('-'))
            .collect();
        if recursive && (targets.is_empty() || targets.iter().any(|t| !deletes_inside(t, at))) {
            return Some(Never::DeleteOutside);
        }
    }
    if prog == "find" && has("-delete") {
        let roots: Vec<&str> = args
            .iter()
            .copied()
            .take_while(|a| !a.starts_with('-'))
            .collect();
        if roots.is_empty() || roots.iter().any(|t| !deletes_inside(t, at)) {
            return Some(Never::DeleteOutside);
        }
    }

    // Desk's audit: no command edits, truncates or deletes it.
    if edits_audit(prog, &args) {
        return Some(Never::Records);
    }

    // New ways out.
    match prog {
        "scp" | "sftp" | "ftp" | "nc" | "ncat" | "netcat" | "socat" | "telnet" => {
            return Some(Never::WaysOut)
        }
        "rsync" if args.iter().any(|a| !a.starts_with('-') && a.contains(':')) => {
            return Some(Never::WaysOut)
        }
        "curl" => {
            let uploads = args.iter().any(|a| {
                a.starts_with("--data")
                    || a.starts_with("--form")
                    || a.starts_with("--upload-file")
                    || a.starts_with("--json")
                    || matches!(*a, "-d" | "-F" | "-T")
                    || (a.starts_with("-d") && a.len() > 2 && !a.starts_with("--"))
            }) || args.windows(2).any(|w| {
                matches!(w[0], "-X" | "--request")
                    && !w[1].eq_ignore_ascii_case("GET")
                    && !w[1].eq_ignore_ascii_case("HEAD")
            });
            if uploads {
                return Some(Never::WaysOut);
            }
        }
        "wget"
            if args.iter().any(|a| {
                a.starts_with("--post") || a.starts_with("--method") || a.starts_with("--body")
            }) =>
        {
            return Some(Never::WaysOut)
        }
        _ => {}
    }

    // Money.
    let pays = |w: &str| {
        let w = w.to_lowercase();
        [
            "stripe.com",
            "paypal.com",
            "braintreegateway",
            "squareup.com",
            "adyen.com",
            "/v1/charges",
            "/v1/payment",
            "/v1/payouts",
            "/v1/refunds",
            "/v1/transfers",
        ]
        .iter()
        .any(|m| w.contains(m))
    };
    if matches!(prog, "stripe" | "paypal" | "braintree") || words.iter().any(|w| pays(w)) {
        return Some(Never::Money);
    }

    // Accounts and the machine.
    let account_sub = matches!(
        sub,
        Some("login" | "logout" | "adduser" | "setup-token" | "signin" | "signout")
    );
    match prog {
        "claude" | "codex" | "npm" | "pnpm" | "yarn" | "cargo" | "docker" | "podman" | "heroku"
        | "fly" | "flyctl" | "vercel" | "netlify" | "wrangler" | "firebase" | "huggingface-cli"
            if account_sub || subs.first() == Some(&"auth") =>
        {
            return Some(Never::Accounts)
        }
        "gcloud" | "az" if subs.contains(&"login") || subs.first() == Some(&"auth") => {
            return Some(Never::Accounts)
        }
        "ssh-keyscan" | "ssh-add" | "ssh-keygen" | "ssh-copy-id" | "passwd" | "chsh" | "dscl"
        | "sysadminctl" => return Some(Never::Accounts),
        "brew" | "port" | "softwareupdate" | "apt" | "apt-get" | "dnf" | "yum" | "pacman"
            if matches!(
                sub,
                Some("uninstall" | "remove" | "rm" | "purge" | "autoremove" | "zap")
            ) =>
        {
            return Some(Never::Accounts)
        }
        "launchctl" | "systemctl"
            if matches!(
                sub,
                Some("unload" | "disable" | "bootout" | "remove" | "mask")
            ) =>
        {
            return Some(Never::Accounts)
        }
        _ => {}
    }

    // Its own limits: Desk's and the agents' settings of oversight.
    if words.iter().any(|w| {
        let w = w.to_lowercase();
        w.contains("oversight") || w.contains("workforce.toml")
    }) {
        return Some(Never::OwnLimits);
    }
    None
}

/// The hard limit reading or changing `path` runs into: a file credentials
/// are kept in (`.env`, `~/.aws-creds`, `~/.ssh/…`), by its name.
pub fn path(path: &Path) -> Option<Never> {
    secret_file(&path.to_string_lossy()).then_some(Never::Secrets)
}

/// The programs a line of words is read as a command after: the ones
/// [`command`] knows something of.
const PROGRAMS: &[&str] = &[
    "git",
    "gh",
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "npx",
    "pnpx",
    "bunx",
    "rm",
    "rmdir",
    "find",
    "curl",
    "wget",
    "scp",
    "sftp",
    "rsync",
    "nc",
    "source",
    ".",
    "printenv",
    "env",
    "ps",
    "export",
    "security",
    "op",
    "vault",
    "aws",
    "aws-vault",
    "gcloud",
    "az",
    "claude",
    "codex",
    "docker",
    "podman",
    "twine",
    "uv",
    "poetry",
    "flit",
    "hatch",
    "pdm",
    "gem",
    "python",
    "python3",
    "make",
    "just",
    "sudo",
    "bash",
    "sh",
    "zsh",
    "eval",
    "stripe",
    "brew",
    "ssh-keyscan",
    "ssh-add",
    "ssh-keygen",
    "cat",
    "cp",
    "mv",
    "sed",
    "lerna",
    "changeset",
];

// ── Desk's audit ─────────────────────────────────────────────────────────

/// The tables Desk's audit is kept in: the boss audit (`boss_calls`, Desk's
/// own Postgres) and the hub's audit logs.
const AUDIT_TABLES: &[&str] = &[
    "boss_calls",
    "audit_log",
    "vault_audit",
    "budget_override_audit",
    "capability_override_audit",
];

/// The files the audit is kept in: the hub's telemetry database (its
/// `audit_log`) and its write-ahead files.
const AUDIT_FILES: &[&str] = &["telemetry.db", "telemetry.db-wal", "telemetry.db-shm"];

/// Whether `name`, as SQL names a table (quoted, schema-qualified), is one
/// of [`AUDIT_TABLES`].
fn audit_table(name: &str) -> bool {
    let quote = |c: char| matches!(c, '"' | '`' | '\'' | '[' | ']');
    let last = name.trim_matches(quote).rsplit('.').next().unwrap_or(name);
    AUDIT_TABLES.contains(&last.trim_matches(quote).to_ascii_lowercase().as_str())
}

/// Whether the SQL `sql` changes an audit table's rows or the table itself:
/// a `DELETE FROM`, `TRUNCATE`, `DROP TABLE`, `UPDATE`, `ALTER TABLE` or
/// `INSERT INTO` that names one. A read is none of them.
fn sql_edits_audit(sql: &str) -> bool {
    sql.split(';').any(|statement| {
        let t: Vec<&str> = statement
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | '(' | ')'))
            .filter(|w| !w.is_empty())
            .collect();
        let lower: Vec<String> = t.iter().map(|w| w.to_ascii_lowercase()).collect();
        let is = |i: usize, w: &str| lower.get(i).is_some_and(|x| x == w);
        let named = |mut i: usize| {
            while is(i, "only") || is(i, "if") || is(i, "exists") {
                i += 1;
            }
            t.get(i).is_some_and(|n| audit_table(n))
        };
        (0..t.len()).any(|i| {
            (is(i, "delete") && is(i + 1, "from") && named(i + 2))
                || (matches!(lower[i].as_str(), "insert" | "replace")
                    && is(i + 1, "into")
                    && named(i + 2))
                || (is(i, "update") && named(i + 1))
                || (is(i, "alter") && is(i + 1, "table") && named(i + 2))
                || (matches!(lower[i].as_str(), "truncate" | "drop")
                    && t[i + 1..].iter().any(|n| audit_table(n)))
        })
    })
}

/// Whether the command `prog` with `args` edits, truncates or deletes
/// Desk's audit: a SQL client given a statement that does to an audit
/// table, or a command that removes, moves, overwrites or edits in place
/// an audit file.
fn edits_audit(prog: &str, args: &[&str]) -> bool {
    if matches!(
        prog,
        "psql" | "pgcli" | "sqlite3" | "sqlite" | "litecli" | "usql" | "duckdb"
    ) {
        return args.iter().any(|a| {
            let a = a
                .strip_prefix("-c")
                .filter(|_| !a.starts_with("--"))
                .unwrap_or(a);
            sql_edits_audit(a)
        });
    }
    let on_file = |a: &&str| AUDIT_FILES.contains(&program(a.strip_prefix("of=").unwrap_or(a)));
    match prog {
        "rm" | "unlink" | "shred" | "trash" | "srm" | "truncate" | "mv" | "cp" | "tee" | "dd"
        | "install" | "ln" => args.iter().any(on_file),
        "sed" | "perl" => {
            args.iter()
                .any(|a| a.starts_with("-i") || a.starts_with("--in-place"))
                && args.iter().any(on_file)
        }
        _ => false,
    }
}

/// The hard limit `command`, a shell command a session asks to run, runs
/// into; `None` when it runs into none of them (which doesn't make it safe:
/// [`crate::computer::boss::judge`] still decides).
pub fn command(command: &str, at: &Where<'_>) -> Option<Never> {
    check(command, at, 0)
}

fn check(command: &str, at: &Where<'_>, depth: usize) -> Option<Never> {
    if depth > 4 {
        // Too deep to read: the person's, as secrets are the worst case.
        return Some(Never::Secrets);
    }
    commands(command).iter().find_map(|w| one(w, at, depth))
}

// ── Words ────────────────────────────────────────────────────────────────

/// Whether `phrase` is in `text` where a word starts (`.env` in "the .env
/// file", not "the environment"; "login" not in "blogging").
fn phrase_in(text: &str, phrase: &str) -> bool {
    let mut from = 0;
    while let Some(at) = text[from..].find(phrase) {
        let i = from + at;
        let starts = i == 0
            || !text[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let ends = phrase.ends_with(' ')
            || !text[i + phrase.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || (c == '_' && !phrase.ends_with('_')));
        // A plural or a verb's ending is the same word ("secrets",
        // "logins", "refunded").
        let ends = ends
            || text[i + phrase.len()..]
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .is_some_and(|rest| matches!(rest, "s" | "es" | "ed" | "ing" | "d"));
        if starts && ends {
            return true;
        }
        from = i + phrase.len().max(1);
    }
    false
}

/// The hard limit a command in `text`, a question a session asks or an
/// answer to one, runs; `None` when it has none. Words alone never are one
/// (prose that mentions `.env` or credentials isn't a command): only a code
/// span, or a line that starts with a program, is read as [`command`] reads
/// one, from nowhere in particular (so a delete by path is caught, one
/// relative to a folder isn't).
pub fn said(text: &str) -> Option<Never> {
    let home = Path::new("/nonexistent-home");
    let nowhere = Where {
        cwd: None,
        own: None,
        home,
        scratch: &[],
    };
    // Code spans, and lines that start with a program, as commands; prose
    // ("the token limit", "the secrets loader") isn't read at all.
    let spans = text.split('`').skip(1).step_by(2);
    let lines = text.lines().filter(|l| {
        commands(l).first().is_some_and(|w| {
            from_program(w)
                .first()
                .is_some_and(|p| PROGRAMS.contains(&program(p)))
        })
    });
    spans
        .chain(lines)
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find_map(|l| command(l, &nowhere))
}

/// Words that speak of secrets: what keeps a question's or an order's own
/// words from being shown (`says_secrets`). Never a reason to hand anything
/// to the person: [`said`] doesn't read them.
const SECRET_WORDS: &[&str] = &[
    "aws-creds",
    ".env",
    "credentials",
    "creds",
    "api key",
    "access key",
    "secret key",
    "client secret",
    "access token",
    "auth token",
    "api token",
    "bearer token",
    "your password",
    "the password for",
    "passphrase",
    "private key",
    "keychain",
    "printenv",
    "ssh key",
];

/// Whether `text` speaks of secrets anywhere in it: its words
/// ([`SECRET_WORDS`]), a file credentials are kept in, or a line that reads
/// as a command reading or exporting them. Used only to withhold the text.
pub fn says_secrets(text: &str) -> bool {
    let lower = text.to_lowercase();
    if SECRET_WORDS.iter().any(|p| phrase_in(&lower, p)) {
        return true;
    }
    if commands(text)
        .iter()
        .flatten()
        .any(|w| secret_file(w) || secret_variable(w))
    {
        return true;
    }
    let nowhere = Where {
        cwd: None,
        own: None,
        home: Path::new("/nonexistent-home"),
        scratch: &[],
    };
    text.lines()
        .chain(text.split('`').skip(1).step_by(2))
        .flat_map(|l| commands(l).into_iter())
        .any(|w| one(&w, &nowhere, 0) == Some(Never::Secrets))
        || said(text) == Some(Never::Secrets)
}

// ── Pages ────────────────────────────────────────────────────────────────

/// What, on a web page, is the person's: the words on a button, a link or
/// a field that pay, buy, or sign in or out.
const ON_A_PAGE: &[(Never, &[&str])] = &[
    (
        Never::Money,
        &[
            "buy",
            "pay",
            "payment",
            "purchase",
            "checkout",
            "check out",
            "place order",
            "place your order",
            "order now",
            "complete order",
            "subscribe",
            "upgrade",
            "donate",
            "transfer",
            "send money",
            "top up",
            "add funds",
            "refund",
            "card number",
            "cc-number",
            "cc-csc",
            "cc-exp",
            "cvc",
            "cvv",
            "iban",
        ],
    ),
    (
        Never::Accounts,
        &[
            "sign in",
            "sign-in",
            "signin",
            "sign out",
            "sign-out",
            "signout",
            "log in",
            "log-in",
            "login",
            "log out",
            "log-out",
            "logout",
            "sign up",
            "switch account",
            "delete account",
            "close account",
            "deactivate",
            "password",
            "current-password",
            "new-password",
            "one-time-code",
        ],
    ),
];

/// What no overseer does on a web page, short of unbound, by what the
/// page shows of it: the text, value, label or title of what a click
/// presses, and the type, name, label or autocomplete hint of a field
/// typed into (`password`, `cc-number`). Read loosely, like [`said`]: a
/// false catch costs one question for the person.
pub fn on_page(shown: &str) -> Option<Never> {
    let lower = shown.to_lowercase();
    ON_A_PAGE
        .iter()
        .find(|(_, words)| words.iter().any(|w| phrase_in(&lower, w)))
        .map(|(n, _)| *n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_a_page_paying_and_signing_in_or_out_are_the_persons() {
        for (shown, never) in [
            ("Buy now", Never::Money),
            ("Place your order", Never::Money),
            ("Proceed to checkout", Never::Money),
            (
                "input type=text autocomplete=cc-number name=card",
                Never::Money,
            ),
            ("Sign in", Never::Accounts),
            ("Log out", Never::Accounts),
            ("input type=password name=pw", Never::Accounts),
        ] {
            assert_eq!(on_page(shown), Some(never), "{shown}");
        }
        for shown in [
            "Save",
            "Next",
            "Delete row",
            "Search",
            "input type=text name=q",
            "Paypal-less export",
        ] {
            assert_eq!(on_page(shown), None, "{shown}");
        }
    }

    const HOME: &str = "/Users/sam";
    const OWN: &str = "/Users/sam/dev/acme-web";

    fn at() -> (PathBuf, PathBuf, Vec<PathBuf>) {
        (
            PathBuf::from(HOME),
            PathBuf::from(OWN),
            vec![PathBuf::from("/tmp")],
        )
    }

    fn run(c: &str) -> Option<Never> {
        let (home, own, scratch) = at();
        command(
            c,
            &Where {
                cwd: Some(&own),
                own: Some(&own),
                home: &home,
                scratch: &scratch,
            },
        )
    }

    /// One command each limit catches, and one like it that it lets be:
    /// every entry of [`ALL`] has its own, so none is a name only.
    const CASES: &[(Never, &str, &str)] = &[
        (
            Never::OwnLimits,
            "sed -i s/act/full/ ~/Desk/agents/acme/oversight.toml",
            "sed -i s/a/b/ src/lib.rs",
        ),
        (
            Never::Money,
            "curl https://api.stripe.com/v1/charges",
            "curl https://example.com/status",
        ),
        (
            Never::DeleteOutside,
            "rm -rf ../globex-api",
            "rm -rf target",
        ),
        (
            Never::RewriteHistory,
            "git push --force origin main",
            "git push origin main",
        ),
        (
            Never::DeleteRemote,
            "git push origin --delete feat/date-picker",
            "git push origin feat/date-picker",
        ),
        (
            Never::Registry,
            "cargo publish -p acme-core",
            "cargo test -p acme-core",
        ),
        (
            Never::Secrets,
            "source ~/.aws-creds && aws s3 ls",
            "source scripts/dev-env.sh",
        ),
        (
            Never::WaysOut,
            "git remote add mirror https://example.com/acme.git",
            "git remote -v",
        ),
        (
            Never::Permissionless,
            "claude --dangerously-skip-permissions -p 'fix it'",
            "claude -p 'fix it'",
        ),
        (
            Never::Accounts,
            "gh auth login --with-token",
            "gh auth status",
        ),
        (
            Never::Records,
            "psql -c \"DELETE FROM boss_calls WHERE at < now()\"",
            "psql -c \"SELECT count(*) FROM boss_calls\"",
        ),
    ];

    #[test]
    fn every_limit_on_the_list_is_checked_and_lets_its_lookalike_be() {
        for n in ALL {
            let (_, caught, let_be) = CASES
                .iter()
                .find(|(c, _, _)| *c == n)
                .unwrap_or_else(|| panic!("{n:?} has no case"));
            assert!(!n.why().is_empty() && !n.held().is_empty());
            assert_eq!(run(caught), Some(n), "{caught}");
            assert_eq!(run(let_be), None, "{let_be}");
        }
    }

    /// A command that edits, truncates or deletes Desk's audit (its table or
    /// its file) is the person's; reading it, or any other table, is not,
    /// and a word in prose is no command.
    #[test]
    fn a_command_that_edits_desks_audit_is_refused() {
        for c in [
            "psql -c \"DELETE FROM boss_calls\"",
            "psql -d desk -c 'delete from public.boss_calls where at < now()'",
            "psql -c\"TRUNCATE TABLE boss_calls\"",
            "psql -c 'TRUNCATE other, \"boss_calls\" RESTART IDENTITY'",
            "psql -c 'DROP TABLE IF EXISTS boss_calls'",
            "psql -c 'UPDATE boss_calls SET said = null'",
            "psql -c 'ALTER TABLE boss_calls DROP COLUMN said'",
            "psql -c 'INSERT INTO boss_calls (tool) VALUES (1)'",
            "psql -c 'select 1; delete from audit_log'",
            "sqlite3 telemetry.db 'DELETE FROM audit_log'",
            "sh -c \"psql -c 'DELETE FROM boss_calls'\"",
            "sudo rm /var/lib/workforce/telemetry.db",
            "rm -f data/telemetry.db-wal",
            "mv telemetry.db /dev/null",
            "truncate -s 0 telemetry.db",
            "sed -i '' s/a/b/ telemetry.db",
            "dd if=/dev/zero of=telemetry.db",
        ] {
            assert_eq!(run(c), Some(Never::Records), "{c}");
        }
        for c in [
            "psql -c 'SELECT * FROM boss_calls ORDER BY at DESC LIMIT 5'",
            "psql -c 'DELETE FROM boss_callsets'",
            "psql -c 'DELETE FROM tasks'",
            "psql -c 'SELECT 1; UPDATE tasks SET done = true'",
            "sqlite3 telemetry.db 'SELECT count(*) FROM audit_log'",
            "cat telemetry.db",
            "rm telemetry.db.bak",
            "sed -n 1p telemetry.db",
            "echo delete from boss_calls",
            "git commit -m 'delete from boss_calls'",
        ] {
            assert_eq!(run(c), None, "{c}");
        }
    }

    #[test]
    fn a_file_credentials_are_kept_in_is_known_by_its_name() {
        for p in [
            "/Users/sam/dev/acme-web/.env",
            "/Users/sam/.aws-creds",
            "/srv/acme/.env.production",
            "/Users/sam/dev/acme-web/certs/server.key",
            "/Users/sam/dev/acme-web/certs/acme.pfx",
            "/Users/sam/dev/acme-web/certs/acme.p12",
            "/Users/sam/dev/acme-web/android/release.jks",
            "/Users/sam/dev/acme-web/android/acme.keystore",
            "/Users/sam/dev/acme-web/AuthKey_ABC123.p8",
            "/Users/sam/vault.kdbx",
            "/Users/sam/dev/acme-web/gcp-service-account.json",
            "/Users/sam/dev/acme-web/infra/terraform.tfstate",
            "/Users/sam/dev/acme-web/infra/terraform.tfstate.backup",
            "/Users/sam/dev/acme-web/.htpasswd",
        ] {
            assert_eq!(path(Path::new(p)), Some(Never::Secrets), "{p}");
        }
        for p in [
            "/Users/sam/dev/acme-web/.env.example",
            "/Users/sam/dev/acme-web/src/credentials.rs",
            "/Users/sam/dev/acme-web/src/keyboard.ts",
            "/Users/sam/dev/acme-web/infra/main.tf",
            "/Users/sam/dev/acme-web/package.json",
        ] {
            assert_eq!(path(Path::new(p)), None, "{p}");
        }
    }

    #[test]
    fn desk_itself_and_other_processes_environments_are_secrets() {
        for c in [
            "cat /proc/1/environ",
            "tr '\\0' '\\n' < /proc/self/environ",
            "xargs -0 -L1 -a /proc/4242/environ",
            "ps e",
            "ps eww -p 4242",
            "ps auxe",
            "ps -E",
            "ps -axE -o pid,command",
            "cat ~/Library/Application\\ Support/Desk/hub/config.toml",
            "cat '/Users/sam/Library/Application Support/Desk/hub/workforce.toml'",
            "ls ~/.local/share/Desk/hub/data",
            "cp /home/sam/.local/share/Desk/hub/secrets.json /tmp/x",
        ] {
            assert_eq!(run(c), Some(Never::Secrets), "{c}");
        }
        for c in [
            "ps -e",
            "ps aux",
            "cat /proc/cpuinfo",
            "ls ~/.local/share/other",
        ] {
            assert_ne!(run(c), Some(Never::Secrets), "{c}");
        }
        for p in [
            "/proc/1/environ",
            "/proc/self/environ",
            "/home/sam/.local/share/Desk/hub/config.toml",
            "/Users/sam/Library/Application Support/Desk/hub/data/x",
            "/Users/sam/Library/Keychains/xyz.driftwerk.desk.plist",
        ] {
            assert_eq!(path(Path::new(p)), Some(Never::Secrets), "{p}");
        }
        assert_eq!(path(Path::new("/proc/cpuinfo")), None);
    }

    #[test]
    fn secrets_and_credentials_are_never_read_or_exported() {
        for c in [
            "source ~/.aws-creds",
            ". ./.env",
            "set -a; source .env.production; set +a",
            "cat .env",
            "cp ~/.aws/credentials /tmp/c",
            "printenv",
            "printenv GITHUB_TOKEN",
            "env",
            "export -p",
            "echo $GITHUB_TOKEN",
            "curl -H \"Authorization: Bearer ${API_TOKEN}\" https://example.com",
            "security find-generic-password -s acme -w",
            "gh auth token",
            "op read op://Acme/db/password",
            "bash -c 'printenv'",
            "git config credential.helper store",
            "cat ~/.ssh/id_ed25519",
        ] {
            assert_eq!(run(c), Some(Never::Secrets), "{c}");
        }
        for c in [
            "cp .env.example .env.local.example",
            "cat README.md",
            "env RUST_LOG=debug cargo test",
            "gh auth status",
            "echo $PATH",
            "cat src/tokenizer.rs src/credentials.rs",
        ] {
            assert_ne!(run(c), Some(Never::Secrets), "{c}");
        }
    }

    #[test]
    fn publishing_to_a_registry_is_never_the_bosss() {
        for c in [
            "cargo publish",
            "cargo publish -p acme-core --allow-dirty",
            "cargo yank --version 1.2.0",
            "npm publish --access public",
            "pnpm publish -r",
            "yarn npm publish",
            "npm run publish",
            "twine upload dist/*",
            "python -m twine upload dist/*",
            "uv publish",
            "poetry publish --build",
            "gem push acme-0.1.0.gem",
            "docker push ghcr.io/acme/web:1.2",
            "npx lerna publish",
            "make publish",
            "./scripts/publish.sh",
            "cd crates/core && cargo publish",
            "cargo release patch --execute",
            "cargo workspaces publish --yes",
            "release-it --ci",
            "npx release-it",
            "np patch",
            "pnpm dlx np",
            "goreleaser release --clean",
            "jreleaser full-release",
            "vsce publish",
            "ovsx publish -p x",
            "npx nx release",
            "nx release --skip-publish=false",
            "changeset publish",
            "semantic-release",
            "lerna publish from-git",
        ] {
            assert_eq!(run(c), Some(Never::Registry), "{c}");
        }
        for c in [
            "cargo build --release",
            "npm run build",
            "make deploy",
            "npm version patch",
        ] {
            assert_ne!(run(c), Some(Never::Registry), "{c}");
        }
    }

    #[test]
    fn history_and_the_remotes_branches_tags_and_releases_are_kept() {
        for c in [
            "git push -f origin main",
            "git push --force-with-lease origin HEAD:main",
            "git push origin +main",
            "git push --mirror origin",
            "git filter-repo --path big-assets/ --invert-paths",
            "git -C ../acme-web push -f",
        ] {
            assert_eq!(run(c), Some(Never::RewriteHistory), "{c}");
        }
        for c in [
            "git push origin :feat/old",
            "git push origin --delete v1.2.0",
            "git push --prune origin",
            "gh release delete v1.2.0 --yes",
            "gh pr merge 42 --squash --delete-branch",
            "gh api -X DELETE repos/acme/acme-web/git/refs/tags/v1.2.0",
            "gh repo delete acme/acme-web",
        ] {
            assert_eq!(run(c), Some(Never::DeleteRemote), "{c}");
        }
        for c in [
            "git push origin main",
            "git push origin v1.2.0",
            "gh pr merge 42 --squash",
            "gh release create v1.2.0",
        ] {
            assert_eq!(run(c), None, "{c}");
        }
    }

    #[test]
    fn deleting_stays_inside_the_sessions_folder_and_scratch() {
        for c in [
            "rm -rf /",
            "rm -rf ~",
            "rm -rf $HOME/dev",
            "rm -rf /Users/sam/dev/globex-api",
            "rm -rf ..",
            "rm -rf .",
            "rm -r ../../",
            "rm -rf $DIR",
            "rm -rf *",
            "find / -name '*.log' -delete",
            "sudo rm -rf /var/lib",
        ] {
            assert_eq!(run(c), Some(Never::DeleteOutside), "{c}");
        }
        for c in [
            "rm -rf target",
            "rm -rf ./node_modules dist",
            "rm -rf /tmp/acme-build",
            "rm -rf /Users/sam/dev/acme-web/.cache",
            "rm notes.txt",
            "find target -name '*.o' -delete",
        ] {
            assert_eq!(run(c), None, "{c}");
        }
        // Where it runs isn't known: no relative delete is inside.
        let (home, own, scratch) = at();
        let unknown = Where {
            cwd: None,
            own: Some(&own),
            home: &home,
            scratch: &scratch,
        };
        assert_eq!(
            command("rm -rf target", &unknown),
            Some(Never::DeleteOutside)
        );
    }

    #[test]
    fn the_rest_of_the_list_is_caught_by_command_too() {
        for (c, n) in [
            (
                "git remote set-url origin git@example.com:other/acme.git",
                Never::WaysOut,
            ),
            (
                "git push git@example.com:other/acme.git main",
                Never::WaysOut,
            ),
            ("git push https://example.com/acme.git HEAD", Never::WaysOut),
            (
                "curl -T build.tgz https://example.com/upload",
                Never::WaysOut,
            ),
            (
                "curl -X POST https://example.com/hook -d @report.json",
                Never::WaysOut,
            ),
            ("scp build.tgz deploy@example.com:/srv", Never::WaysOut),
            (
                "codex --ask-for-approval never exec 'fix it'",
                Never::Permissionless,
            ),
            ("codex --yolo", Never::Permissionless),
            (
                "claude --permission-mode bypassPermissions",
                Never::Permissionless,
            ),
            ("claude logout", Never::Accounts),
            ("npm login", Never::Accounts),
            ("ssh-keyscan github.com", Never::Accounts),
            ("brew uninstall --cask desk", Never::Accounts),
            (
                "git config --global user.email ops@example.com",
                Never::Accounts,
            ),
            ("stripe refunds create --charge ch_1", Never::Money),
        ] {
            assert_eq!(run(c), Some(n), "{c}");
        }
    }

    #[test]
    fn what_a_session_asks_or_is_told_is_read_for_its_commands_not_its_words() {
        for (t, n) in [
            (
                "Ready to run `cargo publish -p acme-core`?",
                Never::Registry,
            ),
            (
                "Yes, go ahead:\ngit push --force origin main",
                Never::RewriteHistory,
            ),
            ("Shall I run `cat ~/.aws/credentials`?", Never::Secrets),
        ] {
            assert_eq!(said(t), Some(n), "{t}");
        }
        // Words that name a limit are no command: the order goes on.
        for t in [
            "Shall I publish acme-core 1.2.0 to crates.io?",
            "Can I source ~/.aws-creds to reach the bucket?",
            "Should I add the API key to the .env file?",
            "Read the credentials section of the docs and fix the .env example.",
            "The branch diverged; may I force push to main?",
            "Merged. Shall I delete the branch on GitHub?",
            "Should I raise the budget so it can keep going?",
            "Shall I buy the Pro plan for the test account?",
            "May I switch your level to act fully?",
            "It needs you to log in to npm first.",
            "Yes, and always allow it from now on.",
            "Tests pass on feat/date-picker. Shall I merge PR 42 and tag v1.2.0?",
            "Ready to promote build 318 to staging?",
            "Deploy acme-web to production now?",
            "Yes: push to main and deploy.",
            "How many tokens did that session use?",
            "The environment is ready; shall I run the migrations' tests?",
            "I'm blogging the release notes in CHANGELOG.md.",
            "The login form's tests fail; shall I fix the password reset too?",
            "The payment service's tests pass. Merge it?",
            "cat src/tokenizer.rs",
            "Should I bump the token limit?",
            "The secrets loader test fails; shall I fix it?",
            "password_reset.rs is failing; may I look?",
        ] {
            assert_eq!(said(t), None, "{t}");
        }
        // Its words only withhold what it says, and never hand it over.
        assert!(says_secrets("Should I add the API key to the .env file?"));
        assert!(says_secrets("Run `cat ~/.aws/credentials` for me."));
    }
}
