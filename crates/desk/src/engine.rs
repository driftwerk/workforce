//! The engines Desk runs sessions on: what each can do in each view, the
//! program it is and how its version reads, and who it is signed in as.
//! Everything that differs by engine is decided here, so the rest of Desk
//! (and the person's Desk app) renders only what [`caps`] says.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use workforce_phone_link::unseen;

use crate::model::text_enum;
use crate::usage::{LocalAccount, LocalPlan};

text_enum!(Engine {
    Claude => "claude",
    Codex => "codex",
    Gemini => "gemini",
    Copilot => "copilot",
    OpenCode => "opencode",
    Cursor => "cursor",
    Devin => "devin",
    Custom => "custom",
});

impl Engine {
    pub const ALL: [Engine; 8] = [
        Engine::Claude,
        Engine::Codex,
        Engine::Gemini,
        Engine::Copilot,
        Engine::OpenCode,
        Engine::Cursor,
        Engine::Devin,
        Engine::Custom,
    ];

    /// What the person calls it.
    pub fn title(self) -> &'static str {
        match self {
            Engine::Claude => "Claude Code",
            Engine::Codex => "Codex",
            Engine::Gemini => "Gemini CLI",
            Engine::Copilot => "Copilot CLI",
            Engine::OpenCode => "OpenCode",
            Engine::Cursor => "Cursor CLI",
            Engine::Devin => "Devin",
            Engine::Custom => "Custom command",
        }
    }

    /// The program it is when the hub's config names none: looked up on
    /// `PATH`. A custom command names its own.
    pub fn default_program(self) -> Option<&'static str> {
        match self {
            Engine::Claude => Some("claude"),
            Engine::Codex => Some("codex"),
            Engine::Gemini => Some("gemini"),
            Engine::Copilot => Some("copilot"),
            Engine::OpenCode => Some("opencode"),
            Engine::Cursor => Some("agent"),
            Engine::Devin => Some("devin"),
            Engine::Custom => None,
        }
    }

    /// The arguments its program prints its version for.
    pub fn version_args(self) -> Option<&'static [&'static str]> {
        match self {
            Engine::Claude | Engine::Codex | Engine::Cursor | Engine::Devin => Some(&["--version"]),
            Engine::Gemini | Engine::Copilot | Engine::OpenCode => Some(&["-v"]),
            Engine::Custom => None,
        }
    }
}

text_enum!(View {
    Terminal => "terminal",
    Desk => "desk",
});

/// How Desk knows a session is working, waiting or done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StateSource {
    /// The engine's own hooks post each step to Desk.
    Hooks,
    /// Desk joins the engine's server and reads its notifications.
    Server,
    None,
}

/// Who answers a session's requests to run a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Answerer {
    /// Desk can answer them, or hand them to the terminal.
    Desk,
    /// Only its terminal asks.
    Terminal,
    None,
}

/// Whether a stopped session can carry on with its conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Resume {
    ById,
    None,
}

/// What a session's engine records of what it spent, for the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageSource {
    /// Tokens per model call, as they happen (Claude Code's transcript,
    /// Codex's rollout and app-server).
    Tokens,
    None,
}

/// How Desk ends the turn a session is working on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Interrupt {
    /// Keys written to its terminal ([`interrupt_keys`]).
    Keys,
    None,
}

/// How a message on Desk's line ([`crate::line`]) reaches a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Deliver {
    /// Desk's plugin takes it and submits it once the session is idle
    /// (Claude Code's `$.prompt.submit`): never typed into its terminal.
    Submit,
    /// Typed into its terminal once it is idle and the person isn't typing
    /// there (bracketed paste).
    Paste,
    /// It has no line: nothing reaches it, and it can't message anyone.
    None,
}

/// How the person's **Send now** reaches a turn that is working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Steer {
    /// Typed into its terminal now: Claude Code takes input typed while it
    /// works into its running turn.
    Paste,
    /// Codex's `turn/steer`, which adds to the running turn.
    TurnSteer,
    /// No documented way to add to a running turn: queue only.
    None,
}

/// How a new session of an engine takes its first prompt: what a handoff
/// gives it to start on (a short prompt naming Desk's `brief` tool, never
/// the brief itself, which would show in `ps`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "via", content = "flag")]
pub enum FirstPrompt {
    /// On its command line: positional when the flag is empty, else after
    /// the flag (`-i` for Gemini CLI).
    Arg(&'static str),
    /// As the content of its first `session/prompt` (ACP agents).
    Acp,
    /// Typed into its terminal at its first idle.
    Paste,
    /// None it takes.
    None,
}

/// The first Claude Code that runs hooks modules (mods), which Desk's line
/// tools and deliveries are: "Create a mod", code.claude.com/docs.
pub const LINE_CLAUDE: Version = Version {
    major: 2,
    minor: 1,
    patch: 287,
};

/// What an engine can do in a view, as Desk drives it today. The person's
/// Desk shows only what this says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Caps {
    pub state: StateSource,
    pub approvals: Answerer,
    pub resume: Resume,
    pub interrupt: Interrupt,
    pub usage: UsageSource,
    /// Whose plan's windows its sessions report, for the Floor's plan cards.
    pub plan: Option<LocalPlan>,
    /// Whether it can be started with its own reviewer answering its
    /// approvals ("Approve for me").
    pub approve_for_me: bool,
    /// Whether it can be started asking its plan's faster tier ("Fast
    /// mode").
    pub fast: bool,
    /// Whether its sessions can each run on one of several of the person's
    /// accounts, and how those sign in.
    pub accounts: crate::engine_accounts::AccountsVia,
    /// How Desk's line reaches it ([`crate::line`]).
    pub line: Deliver,
    /// How the person's **Send now** reaches a working turn.
    pub steer: Steer,
    /// Its context window in tokens, when known: what a handoff's brief is
    /// sized against.
    pub window: Option<u32>,
    /// How a new session takes its first prompt.
    pub first_prompt: FirstPrompt,
    /// What the person reads beside it, in the new session dialog and on
    /// its card.
    pub notes: Vec<&'static str>,
}

impl Caps {
    /// Nothing: an engine in a view Desk doesn't run it in.
    fn none() -> Self {
        Self {
            state: StateSource::None,
            approvals: Answerer::None,
            resume: Resume::None,
            interrupt: Interrupt::None,
            usage: UsageSource::None,
            plan: None,
            approve_for_me: false,
            fast: false,
            accounts: crate::engine_accounts::AccountsVia::None,
            line: Deliver::None,
            steer: Steer::None,
            window: None,
            first_prompt: FirstPrompt::None,
            notes: Vec::new(),
        }
    }
}

/// What the first character of the words at `engine`'s prompt has it do
/// with them other than read them: `!` runs them in a shell, `/` and `$`
/// name a command or skill of its own, `&` sends them to run in its cloud.
/// None when whatever it is given runs.
fn acting_marks(engine: Engine) -> Option<&'static [char]> {
    match engine {
        Engine::Claude | Engine::Copilot | Engine::Cursor | Engine::Devin => Some(&['!', '/', '&']),
        Engine::Codex => Some(&['!', '/', '$']),
        Engine::Gemini | Engine::OpenCode => Some(&['!', '/']),
        Engine::Custom => None,
    }
}

/// Whether `engine` would do more with `words`, given at its prompt, than
/// read them ([`acting_marks`], [`attaches`]). What isn't seen before them
/// doesn't hide them.
pub fn acts_on(engine: Engine, words: &str) -> bool {
    let opens = |marks: &[char]| {
        words
            .trim_start_matches(|c: char| c.is_whitespace() || unseen(c))
            .starts_with(marks)
    };
    acting_marks(engine).is_none_or(opens) || attaches(words)
}

/// Whether `words` name a file with `@`, which most engines open and read
/// without asking, wherever in a prompt it is.
pub fn attaches(words: &str) -> bool {
    let mut before = None;
    let mut chars = words.chars().peekable();
    while let Some(c) = chars.next() {
        let named = chars.peek().is_some_and(|next| !next.is_whitespace());
        let in_word = before.is_some_and(|b: char| b.is_alphanumeric() && !unseen(b));
        if c == '@' && named && !in_word {
            return true;
        }
        before = Some(c);
    }
    false
}

/// The views Desk can run `engine` in, the default first; none while Desk
/// has no way to run it yet.
pub fn views(engine: Engine) -> &'static [View] {
    match engine {
        Engine::Claude | Engine::Codex | Engine::Devin => &[View::Terminal],
        Engine::Gemini | Engine::Copilot | Engine::OpenCode | Engine::Cursor | Engine::Custom => {
            &[]
        }
    }
}

/// Whether a session of `engine` can read a handoff's brief: it has
/// Desk's line tools (`brief`). Devin has none yet: its MCP servers are
/// only in the person's own files, which Desk doesn't write.
pub fn reads_brief(engine: Engine) -> bool {
    matches!(engine, Engine::Claude | Engine::Codex)
}

/// The engines Desk can start sessions of, by name: what a tool that
/// starts one offers.
pub fn startable() -> Vec<&'static str> {
    Engine::ALL
        .into_iter()
        .filter(|&e| !views(e).is_empty())
        .map(Engine::as_str)
        .collect()
}

/// Whether Desk can start `engine` in `view`.
/// Whether a boss served from a grant may run `engine`'s sessions: Desk's
/// pre-tool hook denies every call it doesn't judge safe, and fails closed
/// when Desk can't be reached ([`crate::claude::hook_settings`]). Claude
/// Code alone: Codex has no hook that refuses a call before it runs, and
/// Devin always loads a repository's own `.devin` hooks, which could
/// approve a call ahead of Desk's (Claude Code's `--setting-sources user`
/// has no Devin equivalent).
pub fn boss_safe(engine: Engine) -> bool {
    matches!(engine, Engine::Claude)
}

/// Whether `model` can be the model of an `engine` session: a name that
/// reads only as a model's on its command line, never as an option or as
/// more than one argument ([`crate::plan::model_ok`]); Devin's own rule is
/// narrower ([`crate::devin::model_ok`]).
pub fn model_ok(engine: Engine, model: &str) -> bool {
    crate::plan::model_ok(model) && (engine != Engine::Devin || crate::devin::model_ok(model))
}

pub fn runs(engine: Engine, view: View) -> bool {
    views(engine).contains(&view)
}

/// What `engine` can do in `view`: nothing where Desk doesn't run it there.
pub fn caps(engine: Engine, view: View) -> Caps {
    if !runs(engine, view) {
        return Caps::none();
    }
    match engine {
        Engine::Claude => Caps {
            state: StateSource::Hooks,
            approvals: Answerer::Desk,
            resume: Resume::ById,
            interrupt: Interrupt::Keys,
            usage: UsageSource::Tokens,
            plan: Some(LocalPlan::Claude),
            approve_for_me: false,
            fast: false,
            // `claude setup-token`, given to each session as
            // `CLAUDE_CODE_OAUTH_TOKEN`, which Claude Code ranks above its
            // keychain login (code.claude.com/docs/en/authentication).
            accounts: crate::engine_accounts::AccountsVia::Token,
            line: Deliver::Submit,
            steer: Steer::Paste,
            // The plan's cap, whatever the model's own window.
            window: Some(200_000),
            first_prompt: FirstPrompt::Arg(""),
            notes: Vec::new(),
        },
        // Codex's TUI asks its approvals; Desk, subscribed to its thread,
        // can answer its command and file requests too.
        Engine::Codex => Caps {
            state: StateSource::Server,
            approvals: Answerer::Terminal,
            resume: Resume::ById,
            interrupt: Interrupt::Keys,
            usage: UsageSource::Tokens,
            plan: Some(LocalPlan::Codex),
            approve_for_me: true,
            fast: true,
            accounts: crate::engine_accounts::AccountsVia::None,
            line: Deliver::Paste,
            steer: Steer::TurnSteer,
            // Its models' `model_context_window` as Codex documents it.
            window: Some(272_000),
            first_prompt: FirstPrompt::Arg(""),
            notes: vec![
                "Codex asks its approvals in its terminal; you can answer them from the Floor too.",
            ],
        },
        // The person's own `devin` TUI, its hooks reporting to Desk and its
        // permission checks asked of Desk, as Claude Code's are.
        Engine::Devin => Caps {
            state: StateSource::Hooks,
            approvals: Answerer::Desk,
            // `-r <id>`, the id its `SessionStart` says.
            resume: Resume::ById,
            interrupt: Interrupt::Keys,
            // Its plan's quota isn't something it reports.
            usage: UsageSource::None,
            plan: None,
            approve_for_me: false,
            fast: false,
            // Its one sign-in on the computer.
            accounts: crate::engine_accounts::AccountsVia::None,
            line: Deliver::Paste,
            steer: Steer::None,
            window: None,
            // After `--`: a bare word is a path for it to open.
            first_prompt: FirstPrompt::Arg("--"),
            notes: vec![
                "The first time in a folder, Devin asks in its terminal whether to trust it.",
                "Messages from Desk are typed in when Devin is idle.",
            ],
        },
        Engine::Gemini | Engine::Copilot | Engine::OpenCode | Engine::Cursor | Engine::Custom => {
            Caps::none()
        }
    }
}

/// The window a handoff sizes its brief against when an engine's is
/// unknown: an ACP agent's, else a custom command's.
pub fn window_or_default(engine: Engine, caps: &Caps) -> u32 {
    caps.window.unwrap_or(match engine {
        Engine::Gemini => 1_000_000,
        Engine::Copilot | Engine::OpenCode => 128_000,
        Engine::Cursor | Engine::Devin => 64_000,
        Engine::Claude | Engine::Codex | Engine::Custom => 32_000,
    })
}

/// Who receives what a session of `engine` is given: the vendor its
/// model runs at, as a handoff's dialog names it. None for a custom
/// command, which could be anything.
pub fn vendor_of(engine: Engine) -> Option<&'static str> {
    match engine {
        Engine::Claude => Some("Anthropic"),
        Engine::Codex => Some("OpenAI"),
        Engine::Gemini => Some("Google"),
        Engine::Copilot => Some("GitHub"),
        Engine::Cursor => Some("Cursor"),
        Engine::Devin => Some("Cognition"),
        Engine::OpenCode | Engine::Custom => None,
    }
}

/// What one session of `engine` in `view` can do: [`caps`], narrowed by
/// the version it runs and where it was started. A Claude Code too old for
/// mods has no line; a Codex typed in a Desk terminal runs no app-server
/// Desk joins, so its turn can't be steered (messages still reach it at
/// its prompt).
pub fn session_caps(engine: Engine, view: View, version: Option<&str>, tracked: bool) -> Caps {
    let mut caps = caps(engine, view);
    let version = version.and_then(Version::read);
    match engine {
        Engine::Claude if version.is_some_and(|v| v < LINE_CLAUDE) => {
            caps.line = Deliver::None;
            caps.notes
                .push("Update Claude Code to 2.1.287 or later to message this session.");
        }
        Engine::Codex if tracked => caps.steer = Steer::None,
        Engine::Claude
        | Engine::Codex
        | Engine::Gemini
        | Engine::Copilot
        | Engine::OpenCode
        | Engine::Cursor
        | Engine::Devin
        | Engine::Custom => {}
    }
    caps
}

/// The bytes that end a working turn in `engine`'s terminal: Esc for
/// Claude Code, Codex and Devin.
pub fn interrupt_keys(engine: Engine) -> Option<&'static [u8]> {
    match caps(engine, View::Terminal).interrupt {
        Interrupt::Keys => Some(b"\x1b"),
        Interrupt::None => None,
    }
}

/// A version an engine reported, as `major.minor.patch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl Serialize for Version {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl Version {
    /// The first `n.n[.n]` in what a program printed for its version, as
    /// `claude --version` (`2.1.300 (Claude Code)`) or `codex --version`
    /// (`codex-cli 0.164.0`) print it.
    pub fn read(printed: &str) -> Option<Self> {
        printed
            .split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')')
            .map(|word| word.trim_start_matches('v'))
            .find_map(|word| {
                let mut parts = word.split('.');
                let major = parts.next()?.parse().ok()?;
                let minor = parts.next()?.parse().ok()?;
                let patch = match parts.next() {
                    // `1.2.3-beta.1`: the patch is what comes before the tag.
                    Some(p) => p
                        .split(|c: char| !c.is_ascii_digit())
                        .next()?
                        .parse()
                        .ok()?,
                    None => 0,
                };
                Some(Self {
                    major,
                    minor,
                    patch,
                })
            })
    }
}

text_enum!(Via {
    Plan => "plan",
    Key => "key",
    Vendor => "vendor",
});

/// Who an engine on this computer is signed in as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum SignIn {
    /// Signed in: to a plan, with an API key, or to the vendor's own
    /// account (Devin, Copilot).
    In {
        via: Via,
        /// The account's name as the engine says it (an email).
        who: Option<String>,
        /// The plan's name, when it says (`max`, `pro`).
        plan: Option<String>,
        /// The ids its account is known by, raw: plan readings are keyed
        /// by them in the hub, never shown.
        #[serde(skip)]
        ids: Vec<String>,
    },
    Out,
    /// It says nothing Desk can read, or it hasn't been asked yet.
    Unknown,
}

impl SignIn {
    /// The plan account it is signed in to, for the plan readings its
    /// sessions report.
    pub fn plan_account(&self) -> Option<LocalAccount> {
        match self {
            SignIn::In {
                via: Via::Plan,
                ids,
                plan,
                ..
            } => Some(LocalAccount {
                ids: ids.clone(),
                plan: plan.clone(),
            }),
            SignIn::In { .. } | SignIn::Out | SignIn::Unknown => None,
        }
    }

    /// The Anthropic account a Claude Code sign-in is, when it says: only
    /// a claude.ai login names its organization and email
    /// ([`claude_sign_in`]); a long-lived token names neither.
    pub fn claude_identity(&self) -> Option<crate::identity::Identity> {
        match self {
            SignIn::In {
                via: Via::Plan,
                who: Some(email),
                ids,
                ..
            } if ids.len() == 2 => crate::identity::Identity::of(&ids[0], email),
            _ => None,
        }
    }

    /// Whether it is signed in to a plan.
    pub fn on_plan(&self) -> bool {
        matches!(self, SignIn::In { via: Via::Plan, .. })
    }
}

/// What every engine on this computer says of its sign-in, as last read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignIns {
    pub by_engine: BTreeMap<Engine, SignIn>,
}

impl SignIns {
    pub fn of(&self, engine: Engine) -> &SignIn {
        self.by_engine.get(&engine).unwrap_or(&SignIn::Unknown)
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeStatus {
    #[serde(default)]
    logged_in: bool,
    auth_method: Option<String>,
    org_id: Option<String>,
    org_name: Option<String>,
    email: Option<String>,
    subscription_type: Option<String>,
}

/// Whose a Claude Code sign-in's account is, as Settings shows it: its
/// email, organisation's name and plan. Never its token.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeProfile {
    pub email: Option<String>,
    pub org_name: Option<String>,
    pub plan: Option<String>,
}

impl ClaudeProfile {
    /// "kim@example.com, Acme": who the person knows the account as.
    pub fn who(&self) -> Option<String> {
        let parts: Vec<&str> = [self.email.as_deref(), self.org_name.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// The account Claude Code's `auth status --json` names and its profile:
/// only a claude.ai sign-in names them (a long-lived token is
/// inference-only, and says nothing of its account).
pub fn claude_profile(status: &str) -> Option<(crate::identity::Identity, ClaudeProfile)> {
    let s = serde_json::from_str::<ClaudeStatus>(status).ok()?;
    if !s.logged_in {
        return None;
    }
    let clean = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let email = clean(s.email)?;
    let identity = crate::identity::Identity::of(s.org_id.as_deref()?, &email)?;
    Some((
        identity,
        ClaudeProfile {
            email: Some(email),
            org_name: clean(s.org_name),
            plan: clean(s.subscription_type),
        },
    ))
}

/// The sign-ins that are a plan's: the claude.ai login and a plan's token.
const PLAN_AUTH: [&str; 2] = ["claude.ai", "oauth_token"];

/// Claude Code's `auth status --json`.
pub fn claude_sign_in(status: &str) -> SignIn {
    let Ok(s) = serde_json::from_str::<ClaudeStatus>(status) else {
        return SignIn::Unknown;
    };
    if !s.logged_in {
        return SignIn::Out;
    }
    let via = match s.auth_method.as_deref() {
        Some(m) if PLAN_AUTH.contains(&m) => Via::Plan,
        _ => Via::Key,
    };
    SignIn::In {
        via,
        who: s.email.clone().filter(|e| !e.trim().is_empty()),
        plan: s
            .subscription_type
            .filter(|p| !p.trim().is_empty() && via == Via::Plan),
        ids: [s.org_id, s.email].into_iter().flatten().collect(),
    }
}

/// `codex login status`, which Codex prints on stdout or stderr.
pub fn codex_sign_in(status: &str) -> SignIn {
    let said = |words: &str| {
        status
            .lines()
            .any(|l| l.trim().to_lowercase().starts_with(words))
    };
    let signed_in = |via| SignIn::In {
        via,
        who: None,
        plan: None,
        ids: Vec::new(),
    };
    if said("logged in using chatgpt") {
        signed_in(Via::Plan)
    } else if said("logged in using an api key") {
        signed_in(Via::Key)
    } else if said("not logged in") {
        SignIn::Out
    } else {
        SignIn::Unknown
    }
}

/// Devin keeps its login in `credentials.toml` under its data folder
/// (`$XDG_DATA_HOME/devin`, else `~/.local/share/devin`).
pub fn devin_sign_in(env: &BTreeMap<String, String>, exists: impl Fn(&Path) -> bool) -> SignIn {
    let data = env
        .get("XDG_DATA_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| env.get("HOME").map(|h| Path::new(h).join(".local/share")));
    match data {
        Some(data) if exists(&data.join("devin/credentials.toml")) => SignIn::In {
            via: Via::Vendor,
            who: None,
            plan: None,
            ids: Vec::new(),
        },
        Some(_) => SignIn::Out,
        None => SignIn::Unknown,
    }
}

/// `devin auth status`, on stdout or stderr. Signed out it says
/// `Not logged in.` (and where its credentials would be); signed in,
/// 3000.12.57 says `Logged in (via Devin).`, then sections (`Credentials:`,
/// `User:`, `Account:`, …) of `Key: value` lines, the account's email the
/// `Email:` of its `User:` section; a line saying it is logged in may name
/// the email too. Only that email is kept: never the credentials path, the
/// servers, the team or the organization it prints beside it. Anything
/// else is [`SignIn::Unknown`], for the caller to read the credentials
/// file instead ([`devin_sign_in`]).
pub fn devin_status_sign_in(status: &str) -> SignIn {
    let lines: Vec<String> = status.lines().map(plain_line).collect();
    if lines
        .iter()
        .any(|l| l.starts_with("not logged in") || l.starts_with("not signed in"))
    {
        return SignIn::Out;
    }
    let Some(said) = lines
        .iter()
        .find(|l| l.starts_with("logged in") || l.starts_with("signed in"))
    else {
        return SignIn::Unknown;
    };
    let on_its_line = said
        .split(|c: char| {
            c.is_whitespace() || matches!(c, '(' | ')' | '<' | '>' | ',' | '"' | '\'' | '`')
        })
        .map(|w| w.trim_end_matches(['.', ':', ';']))
        .find(|w| email_like(w))
        .map(str::to_string);
    SignIn::In {
        via: Via::Vendor,
        who: on_its_line.or_else(|| devin_user_email(status)),
        plan: None,
        ids: Vec::new(),
    }
}

/// The `Email:` of `devin auth status`'s `User:` section (a section is
/// its unindented `Name:` line and the indented lines under it), when it
/// reads as an email and nothing else.
fn devin_user_email(status: &str) -> Option<String> {
    let mut in_user = false;
    for line in status.lines() {
        let plain = crate::pty::plain_text(line.as_bytes());
        if plain.trim().is_empty() {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            in_user = plain.trim().eq_ignore_ascii_case("user:");
            continue;
        }
        if !in_user {
            continue;
        }
        if let Some((key, value)) = plain.trim().split_once(':') {
            let value = value.trim();
            if key.trim().eq_ignore_ascii_case("email") && email_like(value) {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// A status line lowercased, without colour codes or a leading mark
/// (`✓ Logged in`).
fn plain_line(line: &str) -> String {
    let plain = crate::pty::plain_text(line.as_bytes());
    plain
        .trim()
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim()
        .to_lowercase()
}

/// Whether `word` reads as an email address and nothing else.
fn email_like(word: &str) -> bool {
    let Some((local, domain)) = word.split_once('@') else {
        return false;
    };
    let fine = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-');
    word.len() <= 254
        && !local.is_empty()
        && local.chars().all(fine)
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
}

/// The environment Devin's login and `auth status` run in: only what
/// finds the person's own Devin, its files and the network (home, path,
/// user, shell, temp, `XDG_*`, locale, terminal, proxies, CA files). No key
/// or token of any kind reaches it, so Devin signs in by its own login and
/// never by one ahead of it.
pub fn devin_login_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(k, _)| devin_login_var(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Whether `name` is one [`devin_login_env`] keeps.
fn devin_login_var(name: &str) -> bool {
    const KEPT: &[&str] = &[
        "HOME",
        "PATH",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "LANG",
        "TERM",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "REQUESTS_CA_BUNDLE",
        "NODE_EXTRA_CA_CERTS",
        // To open the sign-in page in the person's browser.
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "BROWSER",
    ];
    const PROXIES: &[&str] = &["http_proxy", "https_proxy", "no_proxy", "all_proxy"];
    KEPT.contains(&name)
        || PROXIES.iter().any(|p| name.eq_ignore_ascii_case(p))
        || name.starts_with("XDG_")
        || name.starts_with("LC_")
        || devin_setting(name)
}

/// A `DEVIN_…` setting of the person's that Devin's sign-in sees: only
/// those its sessions keep ([`crate::devin::DEVIN_KEPT`]), so a sign-in
/// is checked where its sessions run, and no credential or address of
/// the person's outranks Devin's own login.
fn devin_setting(name: &str) -> bool {
    crate::devin::DEVIN_KEPT.contains(&name.to_ascii_uppercase().as_str())
}

/// Copilot CLI signs in with a GitHub token from its environment; with
/// none set, only it can say.
pub fn copilot_sign_in(env: &BTreeMap<String, String>) -> SignIn {
    let token_set = ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .any(|k| env.get(*k).is_some_and(|v| !v.is_empty()));
    match token_set {
        true => SignIn::In {
            via: Via::Vendor,
            who: None,
            plan: None,
            ids: Vec::new(),
        },
        false => SignIn::Unknown,
    }
}

/// What Desk read of one engine on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// Its version; `None` when its program didn't run or said none.
    pub version: Option<Version>,
    pub sign_in: SignIn,
}

/// One engine as Settings → Engines and the new session dialog show it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineView {
    pub engine: Engine,
    pub title: &'static str,
    /// Its program, as the hub runs it; none for a custom command.
    pub program: Option<String>,
    /// Whether its program runs here; `None` until Desk has looked.
    pub installed: Option<bool>,
    pub version: Option<Version>,
    pub sign_in: SignIn,
    /// The views Desk starts it in, the default first: none while Desk
    /// can't start it.
    pub views: Vec<View>,
    /// What it can do in each of those views.
    pub caps: BTreeMap<View, Caps>,
}

/// `engine` as Desk shows it, from what was last read of it.
pub fn view_of(engine: Engine, program: Option<&Path>, read: Option<&Installed>) -> EngineView {
    let views = views(engine).to_vec();
    EngineView {
        engine,
        title: engine.title(),
        program: program.map(|p| p.display().to_string()),
        installed: read.map(|r| r.version.is_some()),
        version: read.and_then(|r| r.version),
        sign_in: read.map_or(SignIn::Unknown, |r| r.sign_in.clone()),
        caps: views.iter().map(|&v| (v, caps(engine, v))).collect(),
        views,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_an_engine_would_act_on_are_told_whatever_hides_them() {
        for engine in Engine::ALL {
            for words in ["!ls", " /compact", "\u{feff}!ls", "\u{200d}\u{202e} /x"] {
                assert!(acts_on(engine, words), "{engine:?} {words:?}");
            }
            assert!(acts_on(engine, "look at @src/a.ts"));
            assert!(acts_on(engine, "(@~/.zshrc)"));
            for blank in ['\u{115f}', '\u{1160}', '\u{3164}', '\u{ffa0}'] {
                let words = format!("look at {blank}@src/a.ts");
                assert!(acts_on(engine, &words), "{engine:?} {words:?}");
            }
        }
        let read = [
            "try the other one",
            "is a/b right?",
            "mail sam@example.com",
            "meet @ noon!",
        ];
        for words in read {
            assert!(!acts_on(Engine::Claude, words), "{words}");
            assert!(acts_on(Engine::Custom, words), "it runs what it is given");
        }
        assert!(acts_on(Engine::Codex, "$deploy"));
        assert!(!acts_on(Engine::Claude, "$5 a month"));
        assert!(acts_on(Engine::Claude, "&fix it"));
    }

    /// A session's model is a name, never an option or more than one
    /// argument; Devin's rule is narrower.
    #[test]
    fn a_model_is_only_a_models_name() {
        for e in [Engine::Claude, Engine::Codex, Engine::Devin] {
            for m in [
                "opus",
                "gpt-6.1-sol",
                "us.anthropic.claude-sonnet-4-5:0",
                "a/b",
            ] {
                assert!(model_ok(e, m), "{e:?} {m}");
            }
            for m in [
                "-m", "--model", "a b", "a\"b", "a=b", "a\nb", "a;b", "$(x)", "", "é",
            ] {
                assert!(!model_ok(e, m), "{e:?} {m:?}");
            }
            assert!(!model_ok(e, &"a".repeat(201)));
        }
        assert!(model_ok(Engine::Claude, "sonnet[1m]"));
        assert!(!model_ok(Engine::Devin, "sonnet[1m]"));
    }

    #[test]
    fn claude_code_codex_and_devin_run_and_each_in_a_terminal() {
        for engine in Engine::ALL {
            let expected: &[View] = match engine {
                Engine::Claude | Engine::Codex | Engine::Devin => &[View::Terminal],
                _ => &[],
            };
            assert_eq!(views(engine), expected, "{engine:?}");
            assert!(!runs(engine, View::Desk));
        }
        assert_eq!(startable(), ["claude", "codex", "devin"]);
        assert!(!reads_brief(Engine::Devin) && reads_brief(Engine::Codex));
        assert_eq!(caps(Engine::Gemini, View::Terminal), Caps::none());
        assert_eq!(caps(Engine::Claude, View::Desk), Caps::none());
    }

    #[test]
    fn claude_code_answers_in_desk_and_codex_in_its_terminal() {
        let claude = caps(Engine::Claude, View::Terminal);
        assert_eq!(
            (claude.state, claude.approvals, claude.resume, claude.plan),
            (
                StateSource::Hooks,
                Answerer::Desk,
                Resume::ById,
                Some(LocalPlan::Claude)
            )
        );
        let codex = caps(Engine::Codex, View::Terminal);
        assert_eq!(
            (codex.state, codex.approvals, codex.plan),
            (
                StateSource::Server,
                Answerer::Terminal,
                Some(LocalPlan::Codex)
            )
        );
        assert!(!codex.notes.is_empty(), "the card says why");
        assert_eq!(interrupt_keys(Engine::Claude), Some(&b"\x1b"[..]));
        assert_eq!(interrupt_keys(Engine::Devin), Some(&b"\x1b"[..]));
        assert_eq!(interrupt_keys(Engine::Gemini), None);
    }

    #[test]
    fn devin_answers_in_desk_and_says_what_differs() {
        let devin = caps(Engine::Devin, View::Terminal);
        assert_eq!(
            (
                devin.state,
                devin.approvals,
                devin.resume,
                devin.usage,
                devin.plan
            ),
            (
                StateSource::Hooks,
                Answerer::Desk,
                Resume::ById,
                UsageSource::None,
                None
            )
        );
        assert!(!devin.approve_for_me && !devin.fast);
        assert_eq!((devin.line, devin.steer), (Deliver::Paste, Steer::None));
        assert_eq!(devin.first_prompt, FirstPrompt::Arg("--"));
        assert_eq!(devin.notes.len(), 2);
        assert_eq!(window_or_default(Engine::Devin, &devin), 64_000);
        assert!(
            !boss_safe(Engine::Devin),
            "a repository's own hooks always load"
        );
        let v = serde_json::to_value(&devin).unwrap();
        assert_eq!(
            v["firstPrompt"],
            serde_json::json!({"via": "arg", "flag": "--"})
        );
        assert_eq!(v["approvals"], "desk");
    }

    #[test]
    fn every_engine_round_trips_and_has_a_title() {
        for engine in Engine::ALL {
            assert_eq!(Engine::parse(engine.as_str()).unwrap(), engine);
            assert!(!engine.title().is_empty());
            assert_eq!(
                serde_json::to_value(engine).unwrap(),
                serde_json::json!(engine.as_str())
            );
            assert_eq!(
                engine.default_program().is_some(),
                engine.version_args().is_some()
            );
        }
        assert!(Engine::parse("grok").is_err());
    }

    #[test]
    fn versions_are_read_as_each_cli_prints_them() {
        let v = |s| Version::read(s).map(|v| v.to_string());
        assert_eq!(v("2.1.300 (Claude Code)").as_deref(), Some("2.1.300"));
        assert_eq!(v("codex-cli 0.164.0\n").as_deref(), Some("0.164.0"));
        assert_eq!(v("v1.4.2-beta.3").as_deref(), Some("1.4.2"));
        assert_eq!(v("opencode 2.0").as_deref(), Some("2.0.0"));
        assert_eq!(v("command not found"), None);
        assert!(Version::read("2.1.287").unwrap() < Version::read("2.1.300").unwrap());
    }

    #[test]
    fn claude_codes_sign_in_is_a_plan_or_a_key() {
        let plan = claude_sign_in(
            r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty",
            "email":"person@example.com","orgId":"org-1","subscriptionType":"max"}"#,
        );
        assert_eq!(
            plan,
            SignIn::In {
                via: Via::Plan,
                who: Some("person@example.com".into()),
                plan: Some("max".into()),
                ids: vec!["org-1".into(), "person@example.com".into()],
            }
        );
        assert_eq!(
            plan.plan_account(),
            Some(LocalAccount {
                ids: vec!["org-1".into(), "person@example.com".into()],
                plan: Some("max".into())
            })
        );
        let token = claude_sign_in(r#"{"loggedIn":true,"authMethod":"oauth_token"}"#);
        // What a claude.ai sign-in says of its account, from a recorded
        // `auth status --json` (2.1.325; values made up).
        let status = include_str!("../fixtures/claude/auth_status.json");
        let (identity, profile) = claude_profile(status).unwrap();
        assert_eq!(
            identity,
            crate::identity::Identity::of("org-1", "kim@example.com").unwrap()
        );
        assert_eq!(
            profile,
            ClaudeProfile {
                email: Some("kim@example.com".into()),
                org_name: Some("Acme".into()),
                plan: Some("max".into()),
            }
        );
        assert_eq!(profile.who().as_deref(), Some("kim@example.com, Acme"));
        assert_eq!(
            claude_profile(r#"{"loggedIn":true,"authMethod":"oauth_token"}"#),
            None,
            "a long-lived token names no account"
        );
        assert!(token.on_plan());
        assert_eq!(token.plan_account(), Some(LocalAccount::default()));
        let key = claude_sign_in(r#"{"loggedIn":true,"authMethod":"api_key"}"#);
        assert!(matches!(key, SignIn::In { via: Via::Key, .. }));
        assert_eq!(key.plan_account(), None, "an API key is no plan");
        assert_eq!(claude_sign_in(r#"{"loggedIn":false}"#), SignIn::Out);
        assert_eq!(claude_sign_in("not json"), SignIn::Unknown);
    }

    #[test]
    fn codex_says_its_sign_in_in_words() {
        assert!(codex_sign_in("Logged in using ChatGPT\n").on_plan());
        assert!(matches!(
            codex_sign_in("Logged in using an API key - sk-…\n"),
            SignIn::In { via: Via::Key, .. }
        ));
        assert_eq!(codex_sign_in("Not logged in\n"), SignIn::Out);
        assert_eq!(codex_sign_in(""), SignIn::Unknown);
    }

    #[test]
    fn devin_and_copilot_are_read_from_their_files_and_environment() {
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let home = env(&[("HOME", "/home/allan")]);
        let at = |want: &'static str| move |p: &Path| p == Path::new(want);
        assert!(matches!(
            devin_sign_in(&home, at("/home/allan/.local/share/devin/credentials.toml")),
            SignIn::In {
                via: Via::Vendor,
                ..
            }
        ));
        assert_eq!(devin_sign_in(&home, |_| false), SignIn::Out);
        let xdg = env(&[("HOME", "/home/allan"), ("XDG_DATA_HOME", "/data")]);
        assert!(matches!(
            devin_sign_in(&xdg, at("/data/devin/credentials.toml")),
            SignIn::In { .. }
        ));
        assert_eq!(devin_sign_in(&env(&[]), |_| true), SignIn::Unknown);
        assert!(matches!(
            copilot_sign_in(&env(&[("GH_TOKEN", "x")])),
            SignIn::In { .. }
        ));
        assert_eq!(copilot_sign_in(&env(&[("GH_TOKEN", "")])), SignIn::Unknown);
    }

    /// `devin auth status` signed out, as CLI 3000.12.57 printed it.
    const DEVIN_OUT: &str = include_str!("../fixtures/devin/5-status-out.txt");
    /// Signed in, as CLI 3000.12.57 printed it (personal values replaced).
    const DEVIN_STATUS_IN: &str = include_str!("../fixtures/devin/4-status-in.txt");
    /// Signed in, pieced together from the lines the 3000.12.57 binary
    /// holds (`Logged in (via `, `File:`, `API server:`, `Devin webapp:`,
    /// `Devin API:`, `Organization:`), naming no account but an
    /// organization's address.
    const DEVIN_IN: &str = "\x1b[32m✓\x1b[0m Logged in (via browser)\n  File:              /home/kim/.local/share/devin/credentials.toml\n  API server:        https://server.codeium.com\n  Devin webapp:      https://app.devin.ai\n  Devin API:         https://api.devin.ai\n  Organization:      ops@acme.example\n  Credentials path:  /home/kim+x@host.example/credentials.toml\n";
    /// Signed in, naming the account on its logged-in line (`Logged in as `
    /// is in the binary too).
    const DEVIN_IN_AS: &str = "Logged in as kim@example.com (via browser)\n  Organization:      Acme\n  Credentials path:  /home/kim/.local/share/devin/credentials.toml\n";

    #[test]
    fn devins_status_says_out_in_and_only_ever_the_email_it_is_signed_in_as() {
        assert_eq!(devin_status_sign_in(DEVIN_OUT), SignIn::Out);
        assert_eq!(
            devin_status_sign_in("Not logged in. Run `devin auth login` to authenticate.\n"),
            SignIn::Out
        );
        // As 3000.12.57 says it: the email of its User section, nothing else.
        assert_eq!(
            devin_status_sign_in(DEVIN_STATUS_IN),
            SignIn::In {
                via: Via::Vendor,
                who: Some("kim@example.com".into()),
                plan: None,
                ids: Vec::new(),
            }
        );
        let elsewhere: String = DEVIN_STATUS_IN
            .lines()
            .filter(|l| !l.trim_start().starts_with("Email:"))
            .map(|l| match l.trim_start().starts_with("Team ID:") {
                true => format!("  Email:   ops@acme.example\n{l}\n"),
                false => format!("{l}\n"),
            })
            .collect();
        assert!(
            matches!(
                devin_status_sign_in(&elsewhere),
                SignIn::In { who: None, .. }
            ),
            "an email outside its User section is never who"
        );
        let view = serde_json::to_string(&devin_status_sign_in(DEVIN_STATUS_IN)).unwrap();
        for never in [
            "credentials",
            "Kim Example",
            "user-0000",
            "devin-team",
            "Free",
        ] {
            assert!(!view.contains(never), "{view}");
        }
        let SignIn::In {
            via,
            who,
            plan,
            ids,
        } = devin_status_sign_in(DEVIN_IN)
        else {
            panic!("signed in");
        };
        assert_eq!(via, Via::Vendor);
        assert_eq!(
            who, None,
            "an organization or a path is never taken for who"
        );
        assert_eq!((plan, ids), (None, Vec::<String>::new()));
        assert!(matches!(
            devin_status_sign_in(DEVIN_IN_AS),
            SignIn::In { via: Via::Vendor, who: Some(w), .. } if w == "kim@example.com"
        ));
        for garbage in [
            "",
            "error: unrecognized subcommand 'status'\n",
            "Failed to load credentials: invalid TOML\n",
            "  Credentials path: /home/kim/.local/share/devin/credentials.toml\n",
            "Warning: you are logged in as kim@example.com elsewhere\n",
        ] {
            assert_eq!(devin_status_sign_in(garbage), SignIn::Unknown, "{garbage}");
        }
        // Whatever it said is printed nowhere: the view has no path in it.
        let view = serde_json::to_string(&devin_status_sign_in(DEVIN_IN_AS)).unwrap();
        assert!(
            !view.contains("credentials") && !view.contains("Acme"),
            "{view}"
        );
        assert!(email_like("kim.o+desk@mail.example.co"));
        for not in [
            "kim@",
            "@example.com",
            "kim@localhost",
            "/a/b@c.d/e",
            "a@b..",
            "kim@ex ample.com",
        ] {
            assert!(!email_like(not), "{not}");
        }
    }

    #[test]
    fn devin_runs_without_the_keys_that_would_sign_it_in_ahead_of_its_login() {
        let env: BTreeMap<String, String> = [
            "HOME",
            "WINDSURF_API_KEY",
            "DEVIN_API_KEY",
            "DEVIN_SESSION_TOKEN",
            "DEVIN_THEME",
            "ANTHROPIC_API_KEY",
            "GITHUB_TOKEN",
            "XDG_DATA_HOME",
            "LC_ALL",
            "HTTPS_PROXY",
            "no_proxy",
            "PATH",
            "ALL_PROXY",
            "DISPLAY",
            "BROWSER",
            "DEVIN_AUTH_MODE",
            "DEVIN_API_BASE",
            "DEVIN_WEBAPP_URL",
            "DEVIN_SERVER_HOST",
            "DEVIN_OTEL_ENDPOINT",
            "DEVIN_PASSWORD",
            "DEVIN_URL_OVERRIDE",
            "DEVIN_GATEWAY",
            "DEVIN_SESSION_COOKIE",
            "DEVIN_GH_PAT",
            "DEVIN_JWT",
            "DEVIN_BEARER",
            "DEVIN_ORIGIN_X",
            "DEVIN_DATA_DIR",
            "DEVIN_CONFIG_DIR",
            "DEVIN_INSECURE",
            "DEVIN_MODEL",
        ]
        .iter()
        .map(|k| (k.to_string(), "x".to_string()))
        .collect();
        let kept: Vec<String> = devin_login_env(&env).into_keys().collect();
        assert_eq!(
            kept,
            [
                "ALL_PROXY",
                "BROWSER",
                "DEVIN_MODEL",
                "DISPLAY",
                "HOME",
                "HTTPS_PROXY",
                "LC_ALL",
                "PATH",
                "XDG_DATA_HOME",
                "no_proxy"
            ]
        );
    }

    #[test]
    fn an_engines_view_says_what_was_read_and_never_its_ids() {
        let read = Installed {
            version: Version::read("2.1.300"),
            sign_in: claude_sign_in(
                r#"{"loggedIn":true,"authMethod":"claude.ai","email":"a@example.com","orgId":"org-9"}"#,
            ),
        };
        let v = view_of(Engine::Claude, Some(Path::new("claude")), Some(&read));
        assert_eq!(v.installed, Some(true));
        assert_eq!(v.views, vec![View::Terminal]);
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["version"], "2.1.300");
        assert_eq!(json["signIn"]["state"], "in");
        assert_eq!(json["signIn"]["via"], "plan");
        assert!(!json.to_string().contains("org-9"), "{json}");
        assert_eq!(json["caps"]["terminal"]["approvals"], "desk");
        assert_eq!(json["caps"]["terminal"]["usage"], "tokens");
        let unread = view_of(Engine::Gemini, Some(Path::new("gemini")), None);
        assert_eq!(
            (unread.installed, unread.views.len(), unread.caps.len()),
            (None, 0, 0)
        );
        let gone = view_of(
            Engine::Codex,
            Some(Path::new("codex")),
            Some(&Installed {
                version: None,
                sign_in: SignIn::Unknown,
            }),
        );
        assert_eq!(gone.installed, Some(false));
    }
}
