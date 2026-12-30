//! The person's accounts per engine: several subscription logins (a "Work"
//! and a "Personal" Claude, say), one of them the default, and which one
//! each session runs on.
//!
//! An account's sign-in is a long-lived token (`claude setup-token`). It is
//! kept in the secret store Desk chose for its own secrets ([`Keys`]): the
//! keychain, or a private file inside WSL and for development runs. Never in
//! Postgres, events, logs, the hub's vault, the session's record or any
//! process's environment. It reaches one place only: the session's own CLI,
//! on a descriptor ([`crate::token_pipe`]). A token given to Claude Code
//! that way ranks above its keychain login, as `CLAUDE_CODE_OAUTH_TOKEN` does
//! (<https://code.claude.com/docs/en/authentication#authentication-precedence>).
//! Transcripts stay in the shared `~/.claude`, so `--resume` works under
//! any account.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workforce_common::model_limit::{
    self, claude_report_fields, keep_hold, ClaudeReport, ExtraUsage, ExtraUsageRead, ModelHold,
};
use workforce_common::usage;

use crate::engine::Engine;
use crate::runs_on::RunsOn;

/// What `claude setup-token` runs with so that it shows its sign-in page's
/// whole address: Claude Code 2.1.330 shows a shortened one otherwise.
pub const CLAUDE_FULL_LINK: (&str, &str) = ("CLAUDE_CODE_FULL_SIGN_IN_LINK", "1");
/// The variable Claude Code reads a `setup-token` token from.
pub const CLAUDE_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// What Claude Code ranks above [`CLAUDE_TOKEN_ENV`]: taken out of a
/// session's environment when it runs on an account, so the account is the
/// one it uses.
pub const OUTRANKS_CLAUDE_TOKEN: [&str; 2] = ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"];
/// The longest name an account may have.
const MAX_NAME: usize = 40;
/// The most accounts an engine may have.
pub const MAX_PER_ENGINE: usize = 8;

/// An account's sign-in. No `Serialize`, and its `Debug` says nothing of it.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountToken(String);

impl std::fmt::Debug for AccountToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccountToken(…)")
    }
}

impl AccountToken {
    /// A token as pasted or read: one line of printable characters, no
    /// spaces, of a token's length.
    pub fn new(token: &str) -> Result<Self, String> {
        let t = token.trim();
        if t.len() < 20 || t.len() > 4096 {
            return Err("that isn't a sign-in token: paste the whole token".into());
        }
        if !t.chars().all(|c| c.is_ascii_graphic()) {
            return Err("that isn't a sign-in token: it has spaces or other characters".into());
        }
        Ok(Self(t.to_string()))
    }

    /// The token itself, for the one environment it goes into.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// Where accounts' tokens are kept: one item per account.
pub trait Keys: Send + Sync {
    fn get(&self, account: Uuid) -> Result<Option<AccountToken>>;
    fn set(&self, account: Uuid, token: &AccountToken) -> Result<()>;
    fn delete(&self, account: Uuid) -> Result<()>;
    /// Whether `account`'s item is there, without reading its secret where
    /// the store can tell.
    fn has(&self, account: Uuid) -> Result<bool> {
        self.get(account).map(|t| t.is_some())
    }
    /// What the person calls the store ("the keychain").
    fn name(&self) -> &'static str;
}

impl std::fmt::Debug for dyn Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Keys({})", self.name())
    }
}

/// An account's item in the store. The hub writes and reads only these,
/// never Desk Helper's or the app's, so each item has one writer.
pub fn item_name(account: Uuid) -> String {
    format!("engine-account-{}", account.simple())
}

/// Tokens in a private file (mode 0600), one key per account.
pub struct FileKeys {
    path: PathBuf,
    lock: parking_lot::Mutex<()>,
}

impl FileKeys {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: parking_lot::Mutex::new(()),
        }
    }

    fn read(&self) -> Result<std::collections::BTreeMap<String, String>> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => {
                serde_json::from_str(&s).with_context(|| format!("reading {}", self.path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    fn write(&self, items: &std::collections::BTreeMap<String, String>) -> Result<()> {
        write_private(&self.path, &serde_json::to_string(items)?)
    }
}

impl Keys for FileKeys {
    fn get(&self, account: Uuid) -> Result<Option<AccountToken>> {
        let _held = self.lock.lock();
        Ok(self
            .read()?
            .remove(&item_name(account))
            .and_then(|t| AccountToken::new(&t).ok()))
    }

    fn set(&self, account: Uuid, token: &AccountToken) -> Result<()> {
        let _held = self.lock.lock();
        let mut items = self.read()?;
        items.insert(item_name(account), token.expose().to_string());
        self.write(&items)
    }

    fn delete(&self, account: Uuid) -> Result<()> {
        let _held = self.lock.lock();
        let mut items = self.read()?;
        if items.remove(&item_name(account)).is_some() {
            self.write(&items)?;
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "Desk's private file"
    }
}

/// Writes `contents` to a file only the user can read, atomically.
fn write_private(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path
        .parent()
        .ok_or_else(|| eyre::eyre!("{} has no folder", path.display()))?;
    std::fs::create_dir_all(dir)?;
    // Made 0600 and new from its first byte, under a name no one can guess
    // or have made first.
    let tmp = dir.join(format!(".accounts-{}.tmp", Uuid::new_v4().simple()));
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    open.mode(0o600);
    let mut f = open
        .open(&tmp)
        .with_context(|| format!("making {}", tmp.display()))?;
    let written = f
        .write_all(contents.as_bytes())
        .and_then(|()| f.sync_all())
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.with_context(|| format!("writing {}", path.display()))
}

/// Tokens in the keychain, each its own item under Desk's service. Only the
/// hub writes these items (one writer per item, as with Desk's own bundles),
/// so its signed binary is on each one's access list; a binary that isn't
/// (an unsigned development build) would be asked, which is why development
/// runs keep them in a private file instead.
#[cfg(target_os = "macos")]
pub struct SystemKeys {
    service: String,
}

#[cfg(target_os = "macos")]
impl SystemKeys {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn entry(&self, account: Uuid) -> Result<keyring::Entry> {
        Ok(keyring::Entry::new(&self.service, &item_name(account))?)
    }
}

#[cfg(target_os = "macos")]
impl Keys for SystemKeys {
    fn get(&self, account: Uuid) -> Result<Option<AccountToken>> {
        match self.entry(account)?.get_password() {
            Ok(t) => Ok(AccountToken::new(&t).ok()),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e).context("reading an account's sign-in from the keychain"),
        }
    }

    fn set(&self, account: Uuid, token: &AccountToken) -> Result<()> {
        self.entry(account)?
            .set_password(token.expose())
            .context("saving an account's sign-in to the keychain")
    }

    fn delete(&self, account: Uuid) -> Result<()> {
        match self.entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e).context("removing an account's sign-in from the keychain"),
        }
    }

    /// `security find-generic-password` without `-w` reads only the item's
    /// attributes, which the keychain gives without asking.
    fn has(&self, account: Uuid) -> Result<bool> {
        let status = std::process::Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                &self.service,
                "-a",
                &item_name(account),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("asking the keychain for an account's sign-in")?;
        Ok(status.success())
    }

    fn name(&self) -> &'static str {
        "the keychain"
    }
}

/// Tokens held in memory: for tests, never the keychain.
#[derive(Default)]
pub struct MemoryKeys(parking_lot::Mutex<std::collections::HashMap<Uuid, AccountToken>>);

impl Keys for MemoryKeys {
    fn get(&self, account: Uuid) -> Result<Option<AccountToken>> {
        Ok(self.0.lock().get(&account).cloned())
    }
    fn set(&self, account: Uuid, token: &AccountToken) -> Result<()> {
        self.0.lock().insert(account, token.clone());
        Ok(())
    }
    fn delete(&self, account: Uuid) -> Result<()> {
        self.0.lock().remove(&account);
        Ok(())
    }
    fn name(&self) -> &'static str {
        "memory"
    }
}

/// How an engine's accounts sign in, when it has several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountsVia {
    /// A long-lived token per account, from the engine's own command
    /// (`claude setup-token`), given to each session in its environment.
    Token,
    /// The engine runs on its one sign-in on this computer.
    None,
}

/// One of the person's accounts, as kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: Uuid,
    pub engine: Engine,
    pub name: String,
    pub is_default: bool,
    pub created_at: DateTime<Utc>,
}

/// An account as Desk shows it: never its token.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    pub id: Uuid,
    pub engine: Engine,
    pub name: String,
    pub is_default: bool,
    /// Whether its sign-in is still in the store.
    pub signed_in: bool,
    /// The key its plan readings have on the Floor's plan cards.
    pub plan_key: Option<String>,
    /// Which Anthropic account it is, when known ([`crate::identity`]).
    pub identity: Option<IdentityView>,
    /// The provider turned its account away (its organisation turned
    /// Claude Code off, it is on hold): until it is signed in again or
    /// re-checked.
    pub refused: Option<RefusedView>,
    /// What this hub knows of its plan: Desk passes it to the person's
    /// other computers' hubs, which have the same account.
    pub standing: Option<Standing>,
    /// The sessions running on it now.
    pub sessions: Vec<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// Which Anthropic account a Desk account is, as Settings shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityView {
    /// Its identity's key: a hash, never its organization or email. What
    /// the person's other computers match the account by.
    pub key: String,
    pub email: Option<String>,
    /// The person said so, or its usage matched this computer's sign-in.
    pub linked_by: crate::identity::LinkedBy,
    /// This computer's own Claude Code is signed in to it.
    pub this_computer: bool,
    /// Its organisation's name, as Claude Code last said it.
    pub org_name: Option<String>,
    /// Its plan (`max`, `pro`), as Claude Code last said it.
    pub plan: Option<String>,
}

/// An account the provider turned away, as the hub's own call found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub reason: String,
    pub recheck_at: DateTime<Utc>,
    /// When it was found: one refusal, one need.
    pub at: DateTime<Utc>,
}

/// Why the provider turned an account away, as Settings shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusedView {
    /// In plain words: "its organisation has turned off Claude Code access".
    pub reason: String,
    /// When a call tries it again.
    pub recheck_at: DateTime<Utc>,
}

/// What is wrong with an account's sign-in in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SignInProblem {
    /// It is no longer there: the account is to be added again.
    Gone,
    /// It couldn't be read just now (a locked keychain, a refused prompt).
    Unreadable,
    /// The account was removed, but its sign-in couldn't be deleted.
    NotRemoved,
}

/// An account's sign-in problem, as Desk shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProblemView {
    pub account: Uuid,
    pub name: String,
    pub problem: SignInProblem,
}

/// A session's account, as its view names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRef {
    pub id: Uuid,
    pub name: String,
}

/// What the person asks for to add an account. Its `Debug` leaves out the
/// token.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAccount {
    pub engine: Engine,
    pub name: String,
    /// A token the person pasted: none to sign in through the engine's own
    /// command instead.
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub make_default: bool,
    /// The person signs in from another computer than the hub's (Desk on
    /// their Mac, for a machine's hub): the page that comes back to the
    /// hub's computer by itself is caught rather than opened here, and
    /// given to Desk in [`SignInView::direct`].
    #[serde(default)]
    pub remote: bool,
}

impl std::fmt::Debug for NewAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewAccount")
            .field("engine", &self.engine)
            .field("name", &self.name)
            .field("token", &self.token.as_ref().map(|_| "…"))
            .field("make_default", &self.make_default)
            .field("remote", &self.remote)
            .finish()
    }
}

/// What the person asks for to sign an account in again: a pasted token,
/// or none to sign in through the engine's own command; `remote` as for
/// [`NewAccount`]. Its `Debug` leaves out the token.
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignInAgain {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub remote: bool,
}

impl std::fmt::Debug for SignInAgain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignInAgain")
            .field("token", &self.token.as_ref().map(|_| "…"))
            .field("remote", &self.remote)
            .finish()
    }
}

/// A change to an account.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPatch {
    pub name: Option<String>,
    /// `true` makes it the default; `false` makes none the default (sessions
    /// then start on the CLI's own sign-in).
    pub is_default: Option<bool>,
}

/// An account's name, trimmed, or why it can't be one.
pub fn check_name(name: &str, taken: impl IntoIterator<Item = String>) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("an account needs a name, like Work or Personal".into());
    }
    if name.chars().count() > MAX_NAME {
        return Err(format!(
            "an account's name is at most {MAX_NAME} characters"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("an account's name is one line of text".into());
    }
    if taken.into_iter().any(|t| t.eq_ignore_ascii_case(name)) {
        return Err(format!("there is already an account called {name}"));
    }
    Ok(name.to_string())
}

/// The account a new session of `engine` runs on when the person names
/// none: the default, else the CLI's own sign-in (`None`), which a
/// computer whose CLI isn't signed in swaps for its first account that is.
pub fn default_of(accounts: &[Account], engine: Engine) -> Option<Uuid> {
    accounts
        .iter()
        .find(|a| a.engine == engine && a.is_default)
        .map(|a| a.id)
}

/// What a session's switch to another account does, by what it is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SwitchWhen {
    /// It isn't running: its next start uses the new account.
    NextStart,
    /// It is idle or done: restarted on the new account now.
    Now,
    /// It is working: restarted once its turn ends.
    AfterTurn,
    /// Its last turn stopped on the old account's limit: restarted now, and
    /// the turn is offered again as "Continue".
    NowWithContinue,
}

/// When a session switches account, from its state and how its last turn
/// ended.
pub fn switch_when(state: crate::model::SessionState, live: bool, hit_limit: bool) -> SwitchWhen {
    use crate::model::SessionState as S;
    if !live {
        return SwitchWhen::NextStart;
    }
    match state {
        S::Working | S::Blocked | S::Starting => SwitchWhen::AfterTurn,
        S::Done | S::Idle | S::Asking | S::Interrupted if hit_limit => SwitchWhen::NowWithContinue,
        S::Done | S::Idle | S::Asking | S::Interrupted => SwitchWhen::Now,
        S::Stopped | S::Closed => SwitchWhen::NextStart,
    }
}

/// The prompt a session stopped on its limit is offered to carry on with.
pub const CONTINUE: &str = "Continue";

/// What `claude auth status --json` says when a token works: signed in, by
/// the token. Anything else (another credential outranking it, the token
/// refused) is said in plain words.
pub fn claude_token_works(status: &str) -> Result<(), String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Status {
        #[serde(default)]
        logged_in: bool,
        auth_method: Option<String>,
    }
    let s: Status = serde_json::from_str(status.trim())
        .map_err(|_| "Claude Code didn't say whether the token works".to_string())?;
    match (s.logged_in, s.auth_method.as_deref()) {
        (true, Some("oauth_token")) => Ok(()),
        (true, Some(_)) => Err(
            "Claude Code signs in with something that comes before an account's token here \
             (an API key or apiKeyHelper in your settings): remove it to use accounts"
                .into(),
        ),
        _ => Err("Claude Code didn't accept that token".into()),
    }
}

/// What a `claude setup-token` run shows, read from its screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupSaid {
    /// The sign-in page it opens in the browser: only ever a claude.ai or
    /// anthropic.com page.
    pub url: Option<String>,
    /// It waits for the code the browser shows, when it didn't redirect.
    pub asks_code: bool,
    /// The token it printed, once its row is drawn whole: checked before it
    /// is kept, never trusted on its shape.
    pub token: Option<AccountToken>,
    /// It said it failed. What the person reads is a fixed sentence
    /// ([`SETUP_FAILED`]), never the screen's text.
    pub failed: bool,
}

/// What the person reads when `claude setup-token` says it failed.
pub const SETUP_FAILED: &str =
    "Claude Code's sign-in didn't finish: start it again, or paste a token instead";
/// What they read when no token could be read before it ended.
pub const SETUP_UNREAD: &str = "Desk couldn't read the token from Claude Code: paste it instead";

/// The prefix Claude Code's long-lived tokens have had. Only narrows where
/// to look; [`claude_token_works`] decides.
const TOKEN_PREFIX: &str = "sk-ant-o";

/// A sign-in page Desk opens: on exactly this host, at exactly one of these
/// paths, with a query only when `query` says so.
pub struct SignInPage {
    pub host: &'static str,
    pub paths: &'static [&'static str],
    pub query: bool,
}

/// The paths Claude Code's sign-in page is at (`claude setup-token` 2.1.318
/// shows `https://claude.com/cai/oauth/authorize?…`; earlier ones
/// `https://claude.ai/oauth/authorize?…`).
const CLAUDE_PATHS: &[&str] = &["/oauth/authorize", "/cai/oauth/authorize"];

/// Claude's sign-in pages: nothing else on its domains (a page someone
/// published there) is ever taken for one.
pub const CLAUDE_PAGES: &[SignInPage] = &[
    SignInPage {
        host: "claude.ai",
        paths: CLAUDE_PATHS,
        query: true,
    },
    SignInPage {
        host: "claude.com",
        paths: CLAUDE_PATHS,
        query: true,
    },
    SignInPage {
        host: "platform.claude.com",
        paths: CLAUDE_PATHS,
        query: true,
    },
];

/// `said` as one of `pages`, read as a browser reads it (so `\\`, `@` and
/// escapes can't move its host or path): https, no user, password, port or
/// fragment, on exactly its host and path. None for anything else.
pub fn page_on(said: &str, pages: &[SignInPage]) -> Option<url::Url> {
    if said.len() > 4096 || said.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let page = url::Url::parse(said).ok()?;
    if page.scheme() != "https"
        || !page.username().is_empty()
        || page.password().is_some()
        || page.port().is_some()
        || page.fragment().is_some()
    {
        return None;
    }
    let Some(url::Host::Domain(host)) = page.host() else {
        return None;
    };
    let host = host.to_ascii_lowercase();
    pages
        .iter()
        .any(|p| {
            host == p.host && p.paths.contains(&page.path()) && (p.query || page.query().is_none())
        })
        .then_some(page)
}

/// Whether `url` is Claude's own sign-in page.
fn sign_in_host(url: &str) -> bool {
    page_on(url, CLAUDE_PAGES).is_some()
}

/// What Claude Code draws below its token once the token's row is done.
const TOKEN_DRAWN: &str = "Store this token securely";

/// Reads a `claude setup-token` screen, as a terminal shows it
/// ([`crate::vt::Term::text`]).
///
/// Claude Code (2.1.330) draws its screen a cell at a time, over what was
/// there before, and one frame can arrive in several reads: a row is taken
/// only once what is drawn after it is there. Desk's own sign-in reads the
/// same screens this way too (the workforce-desk repository's
/// `src-tauri/src/logins/scan.rs`); this is stricter with the token
/// ([`token_drawn`]), and is to stay so.
pub fn setup_said(screen: &str) -> SetupSaid {
    let rows: Vec<&str> = screen.lines().collect();
    // The last row with anything on it may still be being drawn.
    let last = rows.iter().rposition(|r| !r.trim().is_empty()).unwrap_or(0);
    let url = rows[..last]
        .iter()
        .flat_map(|r| r.split(|c: char| c.is_whitespace() || matches!(c, '│' | '"' | '\'')))
        .map(|w| w.trim_matches(|c: char| matches!(c, '(' | ')' | '<' | '>' | ',' | '.')))
        .find(|w| sign_in_host(w))
        .map(str::to_string);
    let mut said = SetupSaid {
        url,
        token: token_drawn(&rows),
        ..SetupSaid::default()
    };
    for row in rows {
        let lower = row.to_lowercase();
        if lower.contains("paste code") {
            said.asks_code = true;
        }
        if (lower.contains("error") || lower.contains("failed")) && !lower.contains("if prompted") {
            said.failed = true;
        }
    }
    said
}

/// The token on `rows`: alone on the row above [`TOKEN_DRAWN`], below the
/// line that says it is the token. Without [`TOKEN_DRAWN`] there is none,
/// even once Claude Code has ended: it may have ended partway through it.
/// Neither is one with anything else on its row: a rest of what the row
/// showed before, or the end of a token broken over two rows.
fn token_drawn(rows: &[&str]) -> Option<AccountToken> {
    let below = rows.iter().rposition(|r| r.contains(TOKEN_DRAWN))?;
    let at = rows[..below].iter().rposition(|r| !r.trim().is_empty())?;
    if !rows[..at]
        .iter()
        .any(|r| r.to_lowercase().contains("oauth token"))
    {
        return None;
    }
    let token = rows[at].trim();
    let whole = token.starts_with(TOKEN_PREFIX)
        && token.len() >= 40
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    whole.then(|| AccountToken::new(token).ok()).flatten()
}

/// One side of a switch: an account, or (`id: None`) the CLI's own sign-in
/// on this computer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Side {
    pub id: Option<Uuid>,
    pub name: String,
}

/// What the person calls the CLI's own sign-in.
pub const OWN_SIGN_IN: &str = "this computer's sign-in";

impl Side {
    pub fn of(accounts: &[Account], id: Option<Uuid>) -> Self {
        Self {
            id,
            name: id
                .and_then(|id| accounts.iter().find(|a| a.id == id))
                .map_or_else(|| OWN_SIGN_IN.to_string(), |a| a.name.clone()),
        }
    }
}

/// What Desk last read of one account's plan: its windows, and when one of
/// its sessions last stopped on its limit. Kept across restarts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Standing {
    pub windows: Vec<crate::usage::LimitWindow>,
    pub read_at: Option<DateTime<Utc>>,
    pub hit_at: Option<DateTime<Utc>>,
    /// When the limit it last stopped on resets, as Claude Code said
    /// ([`crate::limit`]).
    pub hit_until: Option<DateTime<Utc>>,
    /// The length of the window it stopped on, in minutes, when said.
    pub hit_window: Option<u32>,
    /// The last stop a call of the hub's own found with no reset said, and
    /// when the hub tries again.
    pub hub_stop: Option<HubStop>,
    /// The last call of the hub's own refused for no limit of the plan (a
    /// passing throttle), and when the hub tries again. Never a stop: it says
    /// nothing of the plan's limit or of its reset.
    pub passed_over: Option<HubStop>,
    /// When a session was last started on the account. A reading taken
    /// before it can't alone say the account is full now.
    pub started_at: Option<DateTime<Utc>>,
    /// When the account was last signed in (again): a stop or a reading
    /// from before it was another sign-in's, perhaps another account's.
    pub signed_in_at: Option<DateTime<Utc>>,
    /// When this computer's Claude Code was last signed in (again) as the
    /// account: a refusal for one model from before it is over. The plan's
    /// own stop isn't, as it may be the same plan.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_holds_from: Option<DateTime<Utc>>,
    /// When a call on the account last succeeded (a session's turn, the
    /// hub's own call): a stop from before it is over.
    pub ok_at: Option<DateTime<Utc>>,
    /// The models it was refused for alone: it serves the others.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub model_holds: Vec<ModelHold>,
    /// Whether a call past its limits is charged, as last read here. Never
    /// taken from another computer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_usage: Option<ExtraUsageRead>,
}

/// A call of the hub's own refused at `at`, no reset said: the hub's next
/// call tries the account at `again_at`, which says nothing of when the
/// plan's limit ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStop {
    pub at: DateTime<Utc>,
    pub again_at: DateTime<Utc>,
}

/// The longest window that is the plan's own: the weekly one. A longer one
/// (monthly extra usage, credits) is pay-as-you-go, never the plan's.
const PLAN_WINDOW_MAX: u32 = 10_080;

/// Whether `w` is one of the plan's own windows.
pub fn plans_own(w: &crate::usage::LimitWindow) -> bool {
    w.minutes <= PLAN_WINDOW_MAX
}

/// An account at its plan's limit: when that ends, and which window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full {
    pub until: Option<DateTime<Utc>>,
    /// The window's length in minutes, when known.
    pub minutes: Option<u32>,
}

impl Full {
    /// "its 5-hour limit", "its weekly limit", "its usage limit".
    pub fn window_name(&self) -> &'static str {
        match self.minutes {
            Some(300) => "5-hour limit",
            Some(10_080) => "weekly limit",
            _ => "usage limit",
        }
    }
}

/// Whether Desk may move a session stopped on one model to a login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByItself {
    /// By itself: a turn there is refused, never charged.
    Moves,
    /// Only as the person says: a turn there may be charged.
    Asks,
    /// Not at all: the login has no room for that model.
    No,
}

impl Standing {
    /// The one rule for moving a session stopped on `family` here: Desk does
    /// so by itself only where the latest report, no older than a reading
    /// stands, says extra usage is off. Where it is on, or not known, a turn
    /// may be charged, and the person decides.
    pub fn by_itself(&self, family: &str, now: DateTime<Utc>) -> ByItself {
        if self.held(now).is_some() || self.model_bars(now).any(|h| h.model == family) {
            return ByItself::No;
        }
        match self.extra_usage(now) {
            ExtraUsage::Off => ByItself::Moves,
            ExtraUsage::On | ExtraUsage::Unknown => ByItself::Asks,
        }
    }
}

impl Standing {
    /// `self` with what `other` knows that is newer: a later stop on the
    /// limit (with its reset), a later reading (with its windows).
    pub fn merged(mut self, other: &Standing) -> Standing {
        if other.hit_at > self.hit_at {
            self.hit_at = other.hit_at;
            self.hit_until = other.hit_until;
            self.hit_window = other.hit_window;
            self.hub_stop = other.hub_stop;
        }
        if other.read_at > self.read_at && !other.windows.is_empty() {
            self.read_at = other.read_at;
            self.windows = other.windows.clone();
        }
        if other.extra_usage.map(|e| e.at) > self.extra_usage.map(|e| e.at) {
            self.extra_usage = other.extra_usage;
        }
        self.take_holds(other);
        self
    }

    /// The last start, sign-in, success and refusal that was no limit of the
    /// plan that `other` knows, where later, and the models it is held for.
    fn take_holds(&mut self, other: &Standing) {
        self.started_at = self.started_at.max(other.started_at);
        self.signed_in_at = self.signed_in_at.max(other.signed_in_at);
        self.model_holds_from = self.model_holds_from.max(other.model_holds_from);
        self.ok_at = self.ok_at.max(other.ok_at);
        if other.passed_over.map(|p| p.at) > self.passed_over.map(|p| p.at) {
            self.passed_over = other.passed_over;
        }
        // Against the holds' own times, so what is kept doesn't hang on when
        // it is asked: one that has ended is told by `live`.
        for hold in &other.model_holds {
            keep_hold(&mut self.model_holds, hold.clone(), hold.at);
        }
    }

    /// Whether `hold` was heard since the last sign-in.
    fn heard_since_sign_in(&self, hold: &ModelHold) -> bool {
        let since = self.signed_in_at.max(self.model_holds_from);
        since.is_none_or(|s| hold.at >= s)
    }

    /// The models the account is held for at `now`, refused since its last
    /// sign-in. A call on another model that served ends none.
    pub fn held_models(&self, now: DateTime<Utc>) -> Vec<ModelHold> {
        self.model_holds
            .iter()
            .filter(|h| h.live(now) && self.heard_since_sign_in(h))
            .cloned()
            .collect()
    }

    /// The holds that keep what runs on their model off the account `now`,
    /// each until its reset has passed by [`usage::RESET_GRACE`]. One ends
    /// sooner only by a new sign-in, a report of room for that model, or the
    /// person's choice to try it: a call on another that served, and room in
    /// the plan's own windows, say nothing of it.
    pub fn model_bars(&self, now: DateTime<Utc>) -> impl Iterator<Item = &ModelHold> {
        self.model_holds
            .iter()
            .filter(move |h| h.bars(now - usage::RESET_GRACE) && self.heard_since_sign_in(h))
    }

    /// The hold that keeps what runs on `runs` off the account `now`, the
    /// last to end: any whose model it isn't known to be other than.
    pub fn model_bar(&self, runs: RunsOn, now: DateTime<Utc>) -> Option<&ModelHold> {
        self.model_bars(now)
            .filter(|h| !runs.on_another(&h.model))
            .max_by_key(|h| h.bars_until())
    }

    /// "held for Fable until Tue 09:00 and for Opus": the models it is held
    /// for `now`, each reset that was said as `when` writes it.
    pub fn held_said(
        &self,
        now: DateTime<Utc>,
        when: impl Fn(DateTime<Utc>) -> String,
    ) -> Option<String> {
        let held: Vec<String> = self
            .model_bars(now)
            .map(|h| {
                let until = match h.said {
                    true => format!(" until {}", when(h.until)),
                    false => String::new(),
                };
                format!("for {}{until}", model_limit::family_name(&h.model))
            })
            .collect();
        (!held.is_empty()).then(|| format!("held {}", held.join(" and ")))
    }

    /// Keeps what a report read at `at` said of extra usage, where later.
    /// Whether it did.
    pub fn read_extra_usage(&mut self, state: ExtraUsage, at: DateTime<Utc>) -> bool {
        let newer = self.extra_usage.is_none_or(|kept| at > kept.at);
        if newer {
            self.extra_usage = Some(ExtraUsageRead { state, at });
        }
        newer
    }

    /// Whether a call past the account's limits is charged, as known at
    /// `now`: unknown when last read too long ago, or before its last
    /// sign-in.
    pub fn extra_usage(&self, now: DateTime<Utc>) -> ExtraUsage {
        self.extra_usage
            .filter(|read| self.signed_in_at.is_none_or(|s| read.at >= s))
            .map_or(ExtraUsage::Unknown, |read| read.as_of(now))
    }

    /// Since when a stop on the limit no longer counts: the last sign-in, or
    /// the last call that succeeded, whichever is later.
    pub fn cleared_at(&self) -> Option<DateTime<Utc>> {
        self.signed_in_at.max(self.ok_at)
    }

    /// Whether a refusal at `at` says anything of the account now: only
    /// one newer than its last sign-in and its last success does. An old
    /// transcript line, or a stop told back from before, never does.
    pub fn counts(&self, at: DateTime<Utc>) -> bool {
        self.cleared_at().is_none_or(|cleared| at > cleared)
    }

    /// When the hub's own calls try the account again, while it is full only
    /// by a stop of theirs that said no reset.
    pub fn hub_tries_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let stop = self.hub_stop.filter(|s| self.hit_at == Some(s.at))?;
        let by_it = self.hit_until.is_none()
            && self.full_by(now).is_some_and(|full| full.minutes.is_none());
        by_it.then_some(stop.again_at)
    }

    /// Until when the account is passed over for a refusal that was no limit
    /// of the plan, with no sign-in or success since.
    pub fn passed_over_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.passed_over
            .filter(|p| p.again_at > now && self.counts(p.at))
            .map(|p| p.again_at)
    }

    /// The last stop on the limit, while it still counts ([`Self::counts`]).
    pub fn live_hit(&self) -> Option<DateTime<Utc>> {
        self.hit_at.filter(|at| self.counts(*at))
    }
}

/// The model Desk's own checks and reads of a login run on: its family's own
/// name.
pub const PROBE_MODEL: &str = "haiku";

/// How near a reading's reset must be to the one a stop said to be the same
/// window, not yet begun again.
const SAME_RESET: chrono::Duration = chrono::Duration::minutes(10);

/// How long a stop on the limit counts when no window says when it resets.
const HIT_FOR: chrono::Duration = chrono::Duration::hours(5);

impl Standing {
    /// Whether the account is at its limit `now`, and when that ends (`None`
    /// inside: not said).
    pub fn full(&self, now: DateTime<Utc>) -> Option<Option<DateTime<Utc>>> {
        self.full_by(now).map(|f| f.until)
    }

    /// How far into its fullest plan window (5-hour or weekly) it was as
    /// last read, in percent, for a window not yet reset: none read.
    pub fn plan_used(&self, now: DateTime<Utc>) -> Option<f64> {
        self.windows
            .iter()
            .filter(|w| w.minutes <= PLAN_WINDOW_MAX && w.resets_at.is_none_or(|r| r > now))
            .map(|w| w.used_percent)
            .reduce(f64::max)
    }

    /// The plan window the readings show at 100% and not yet reset,
    /// whatever started or served since its last sign-in: what a stop on
    /// extra usage, spent only once one is full, is checked against.
    pub fn plan_window_full(&self, now: DateTime<Utc>) -> Option<Full> {
        let since_sign_in = match (self.read_at, self.signed_in_at) {
            (Some(read), Some(signed_in)) => read >= signed_in,
            _ => true,
        };
        self.windows
            .iter()
            .filter(|_| since_sign_in)
            .filter(|w| {
                w.minutes <= PLAN_WINDOW_MAX
                    && w.used_percent >= 100.0
                    && w.resets_at.is_some_and(|r| r > now)
            })
            .max_by_key(|w| w.resets_at)
            .map(|w| Full {
                until: w.resets_at,
                minutes: Some(w.minutes),
            })
    }

    /// Whether the last reading since its last sign-in shows room in every
    /// plan window it says: any at all when it was read at `turn` or later,
    /// the turn asked about; an older one only well below full.
    pub fn plan_has_room(&self, turn: Option<DateTime<Utc>>) -> bool {
        let Some(read) = self.read_at else {
            return false;
        };
        let below = match turn.is_some_and(|turn| read >= turn) {
            true => 100.0,
            false => usage::NEARLY_FULL,
        };
        let mut windows = self.windows.iter().filter(|w| plans_own(w)).peekable();
        self.signed_in_at.is_none_or(|signed_in| read >= signed_in)
            && windows.peek().is_some()
            && windows.all(|w| w.used_percent < below)
    }

    /// [`Self::full`], with the window it is full on. Only the plan's own
    /// windows (5-hour, weekly) count: a longer one is extra usage, and a
    /// model's own weekly stop holds that model alone, so it fills nothing.
    pub fn full_by(&self, now: DateTime<Utc>) -> Option<Full> {
        // A reading taken before the last session started here can't say
        // alone that the account is full now.
        let fresh = match (self.read_at, self.started_at) {
            (Some(read), Some(started)) => read >= started,
            _ => true,
        } && match (self.read_at, self.cleared_at()) {
            // Read before the account was signed in again (another sign-in's)
            // or before a call on it succeeded: it has room since.
            (Some(read), Some(cleared)) => read > cleared,
            _ => true,
        };
        let full_window = self
            .windows
            .iter()
            .filter(|w| {
                fresh
                    && w.minutes <= PLAN_WINDOW_MAX
                    && w.used_percent >= 100.0
                    && w.resets_at.is_none_or(|r| r > now)
            })
            .max_by_key(|w| w.resets_at);
        if let Some(w) = full_window {
            return Some(Full {
                until: w.resets_at,
                minutes: Some(w.minutes),
            });
        }
        // Claude Code said when: full until then, unless a reading of this
        // account since shows that window begun again with room.
        // A stop from before the last sign-in or success is over.
        let hit_at = self.live_hit();
        if let (Some(hit), Some(until)) = (hit_at, self.hit_until) {
            let read_since = self.read_at.is_some_and(|r| r > hit);
            let plan: Vec<_> = self
                .windows
                .iter()
                .filter(|w| w.minutes <= PLAN_WINDOW_MAX)
                .collect();
            let began_again = read_since
                && match self.hit_window {
                    Some(minutes) => plan.iter().any(|w| {
                        w.minutes == minutes
                            && w.used_percent < 100.0
                            && w.resets_at.is_some_and(|r| r > until)
                    }),
                    // Which window wasn't said (the hub's own call found it):
                    // a reading since with room in every plan window, none
                    // of them still resetting when the stop said, has begun
                    // the one it stopped on again.
                    None => {
                        !plan.is_empty()
                            && plan.iter().all(|w| {
                                w.used_percent < 100.0
                                    && w.resets_at.is_none_or(|r| (r - until).abs() > SAME_RESET)
                            })
                    }
                };
            return (until > now && !began_again).then_some(Full {
                until: Some(until),
                minutes: self.hit_window,
            });
        }
        let hit = hit_at.filter(|at| now - *at < HIT_FOR)?;
        // A reading after the stop that shows room: it has reset.
        if self.read_at.is_some_and(|r| r > hit) && !self.windows.is_empty() {
            return None;
        }
        Some(Full {
            until: self
                .windows
                .iter()
                .filter(|w| w.minutes <= PLAN_WINDOW_MAX)
                .filter_map(|w| w.resets_at)
                .filter(|r| *r > now)
                .min(),
            minutes: None,
        })
    }
}

impl Standing {
    /// The plan limit the account may still be at `now`, so that a call on
    /// it could be charged as extra usage: a window last read at 100%, or a
    /// stop, until its reset has passed by [`usage::RESET_GRACE`] (the latest
    /// it could be, when none was said). Unlike [`Self::full_by`], a call
    /// that served, or a session started, since ends neither: extra usage
    /// may have paid for it. A later reading with room does. An account
    /// passed over for a refusal of another kind is held until it is tried
    /// again. One held for a single model isn't at its limit: whether a
    /// session may go there is asked of that session ([`Self::model_bar`]).
    /// But held for the model Desk's own checks run on, it isn't called.
    pub fn at_limit(&self, now: DateTime<Utc>) -> Option<Full> {
        let since_sign_in = |at: &DateTime<Utc>| self.signed_in_at.is_none_or(|s| *at >= s);
        let latest = |from: DateTime<Utc>, minutes: u32| {
            from + chrono::Duration::minutes(i64::from(minutes))
        };
        let windows: Vec<_> = self
            .windows
            .iter()
            .filter(|w| {
                w.minutes <= PLAN_WINDOW_MAX && self.read_at.as_ref().is_none_or(since_sign_in)
            })
            .map(|w| crate::usage::LimitWindow {
                resets_at: w
                    .resets_at
                    .or_else(|| self.read_at.map(|read| latest(read, w.minutes))),
                ..*w
            })
            .collect();
        // Served, and read with room in every plan window, since the stop.
        let room_since = |hit: DateTime<Utc>| {
            self.ok_at.is_some_and(|ok| ok > hit)
                && self.read_at.is_some_and(|read| read > hit)
                && !windows.is_empty()
                && windows.iter().all(|w| w.used_percent < 100.0)
        };
        let hit_at = self
            .hit_at
            .filter(|hit| since_sign_in(hit) && !room_since(*hit));
        let unchecked = self
            .model_bars(now)
            .find(|h| h.model == PROBE_MODEL)
            .map(|h| Full {
                until: h.said.then_some(h.until),
                minutes: None,
            });
        let known = Standing {
            read_at: self.read_at,
            hit_at,
            hit_until: self.hit_until.or_else(|| {
                hit_at.map(|hit| latest(hit, self.hit_window.unwrap_or(PLAN_WINDOW_MAX)))
            }),
            hit_window: self.hit_window,
            windows,
            ..Default::default()
        };
        let Some(full) = known.full_by(now - usage::RESET_GRACE) else {
            return unchecked.or_else(|| {
                self.passed_over_until(now).map(|until| Full {
                    until: Some(until),
                    minutes: None,
                })
            });
        };
        // Only a reset that was said is told, never the latest it could be.
        let said = |until: &DateTime<Utc>| {
            self.hit_until == Some(*until)
                || self.windows.iter().any(|w| w.resets_at == Some(*until))
        };
        Some(Full {
            until: full.until.filter(said),
            ..full
        })
    }

    /// The limit that keeps sessions from being moved to the account `now`:
    /// full ([`Self::full_by`]), or maybe still at its limit
    /// ([`Self::at_limit`]), so that Desk never offers a move it refuses.
    pub fn held(&self, now: DateTime<Utc>) -> Option<Full> {
        self.full_by(now).or_else(|| self.at_limit(now))
    }
}

/// How often Desk looks for logins whose plans it should read itself.
pub const READ_LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

impl Standing {
    /// When anything was last heard of the account: a reading, or a call on
    /// it that succeeded.
    pub fn heard_at(&self) -> Option<DateTime<Utc>> {
        self.read_at.max(self.ok_at)
    }

    /// Why Desk reads the account's plan itself `now`, if it does, its last
    /// read that answered at `answered` ([`usage::read_due`]): nothing heard
    /// or read before its last sign-in counts, a call that served says
    /// nothing of its windows, and a stop counts while the account is full
    /// by it, and once its reset has passed.
    pub fn read_due(
        &self,
        answered: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<usage::ReadDue> {
        let stopped = self
            .live_hit()
            .map(|hit| self.hit_until.unwrap_or(hit + HIT_FOR))
            .filter(|until| *until <= now || self.full_by(now).is_some());
        let windows: Vec<usage::Window> = self.windows.iter().map(usage::Window::from).collect();
        let since_sign_in = |at: Option<DateTime<Utc>>| {
            at.max(answered)
                .filter(|at| self.signed_in_at.is_none_or(|signed_in| *at >= signed_in))
        };
        let heard = usage::Heard {
            any: since_sign_in(self.heard_at()),
            read: since_sign_in(self.read_at),
        };
        usage::read_due(heard, &windows, stopped, now)
    }
}

/// "5-hour 12%, weekly 40%": each plan window as last read, in order.
pub fn windows_said(windows: &[crate::usage::LimitWindow]) -> String {
    windows
        .iter()
        .filter(|w| w.minutes <= PLAN_WINDOW_MAX)
        .map(|w| {
            let name = match w.minutes {
                300 => "5-hour".to_string(),
                PLAN_WINDOW_MAX => "weekly".to_string(),
                m if m % 1440 == 0 => format!("{}-day", m / 1440),
                m if m % 60 == 0 => format!("{}-hour", m / 60),
                m => format!("{m}-minute"),
            };
            format!("{name} {}%", w.used_percent.round())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One account's standing as another of the person's computers knew it:
/// by its name (the same on each, as Desk copies them) and, when known,
/// its identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StandingElsewhere {
    pub engine: Engine,
    pub name: String,
    #[serde(default)]
    pub identity: Option<String>,
    pub standing: Standing,
}

impl Standing {
    /// What another computer's clock said, as this one reads it: its own
    /// times (when it read, when it stopped) shifted by `skew` (this clock
    /// less the sender's); the resets, the server's, as they are. `None`
    /// when its times can't be
    /// right (later than now, by more than a moment); a reset is never more
    /// than a week after the stop.
    pub fn as_seen(&self, skew: chrono::Duration, now: DateTime<Utc>) -> Option<Standing> {
        // Only the sender's own times: resets are the server's, on its clock.
        let shift = |t: Option<DateTime<Utc>>| t.map(|t| t + skew);
        let mut s = self.clone();
        s.read_at = shift(s.read_at);
        s.hit_at = shift(s.hit_at);
        let refused = |stop: Option<HubStop>| {
            stop.map(|stop| HubStop {
                at: stop.at + skew,
                again_at: stop.again_at + skew,
            })
        };
        s.hub_stop = refused(s.hub_stop);
        s.passed_over = refused(s.passed_over);
        s.started_at = shift(s.started_at);
        s.signed_in_at = shift(s.signed_in_at);
        s.model_holds_from = shift(s.model_holds_from);
        s.ok_at = shift(s.ok_at);
        // What is charged there is read here, or isn't known.
        s.extra_usage = None;
        let soon = now + chrono::Duration::minutes(2);
        for hold in &mut s.model_holds {
            hold.at += skew;
            hold.over_at = shift(hold.over_at);
            if !hold.said {
                hold.until += skew;
            }
            hold.until = hold.until.min(hold.at + model_limit::CREDITS_HOLD);
        }
        s.model_holds.retain(|h| {
            h.bars_until() > now && h.at <= soon && h.over_at.is_none_or(|over| over <= soon)
        });
        // A start in the future can only be a wrong clock: not kept.
        s.started_at = s.started_at.filter(|t| *t <= soon);
        s.passed_over = s.passed_over.filter(|p| p.at <= soon);
        // Never later than now here: a sign-in or success "from the future"
        // would hide a refusal heard here since.
        s.signed_in_at = s.signed_in_at.filter(|t| *t <= soon).map(|t| t.min(now));
        s.model_holds_from = s
            .model_holds_from
            .filter(|t| *t <= soon)
            .map(|t| t.min(now));
        s.ok_at = s.ok_at.filter(|t| *t <= soon).map(|t| t.min(now));
        if s.read_at.is_some_and(|t| t > soon) || s.hit_at.is_some_and(|t| t > soon) {
            return None;
        }
        if let (Some(hit), Some(until)) = (s.hit_at, s.hit_until) {
            s.hit_until = Some(until.min(hit + chrono::Duration::days(7)));
        }
        Some(s)
    }

    /// What another computer knew, taken where it is newer: a later stop
    /// on the limit, a later reading. Whether anything changed.
    pub fn learn(&mut self, other: &Standing) -> bool {
        let before = self.clone();
        if other.hit_at > self.hit_at {
            self.hit_at = other.hit_at;
            self.hit_until = other.hit_until;
            self.hit_window = other.hit_window;
            self.hub_stop = other.hub_stop;
        }
        if other.read_at > self.read_at && !other.windows.is_empty() {
            self.read_at = other.read_at;
            self.windows = other.windows.clone();
        }
        self.take_holds(other);
        *self != before
    }

    /// Whether the account is known to have room again since it was last
    /// full: the reset Claude Code said has passed, or a reading of this
    /// same account since the stop shows room. A stop that only aged out,
    /// with nothing read since, is not.
    pub fn reset_confirmed(&self, now: DateTime<Utc>) -> bool {
        if self.full(now).is_some() {
            return false;
        }
        match (self.live_hit(), self.hit_until) {
            // Not full by then: the time passed, or a reading of it showed
            // its window begun again.
            (Some(_), Some(_)) => true,
            (Some(hit), None) => self.read_at.is_some_and(|r| r > hit) && !self.windows.is_empty(),
            // Only readings said it was full, and they say it isn't now.
            (None, _) => true,
        }
    }
}

/// A Floor need about the person's accounts.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AccountNeed {
    /// `from` hit its limit while sessions run on it, and `to` has room:
    /// "Work hit its weekly limit — switch 7 sessions to Personal?"
    #[serde(rename_all = "camelCase")]
    Limit {
        id: String,
        engine: Engine,
        from: Side,
        to: Side,
        sessions: Vec<Uuid>,
        resets_at: Option<DateTime<Utc>>,
    },
    /// Every account is at its limit: when each resets. Nothing switches.
    #[serde(rename_all = "camelCase")]
    AllFull {
        id: String,
        engine: Engine,
        resets: Vec<(Side, Option<DateTime<Utc>>)>,
    },
    /// An account's sign-in can't be used: gone, unreadable, or left
    /// behind when the account was removed. Nothing switches to it.
    #[serde(rename_all = "camelCase")]
    SignIn {
        id: String,
        engine: Engine,
        account: Side,
        problem: SignInProblem,
    },
    /// `account`, which sessions were moved off, has room again: "Work has
    /// reset — switch back?"
    #[serde(rename_all = "camelCase")]
    Reset {
        id: String,
        engine: Engine,
        account: Side,
        from: Side,
        sessions: Vec<Uuid>,
    },
    /// A session in a terminal of the person's own sits on a full plan:
    /// Desk can't move it. "Run /login there, or start it in Desk."
    #[serde(rename_all = "camelCase")]
    InTerminal {
        id: String,
        engine: Engine,
        session: Uuid,
        name: String,
        account: Side,
        resets_at: Option<DateTime<Utc>>,
    },
    /// The provider turned `account` away (`reason`): its organisation
    /// turned Claude Code off, or it is on hold. Desk uses `using` meanwhile,
    /// when another account can serve. Told once per refusal.
    #[serde(rename_all = "camelCase")]
    Refused {
        id: String,
        engine: Engine,
        account: Side,
        /// "kim@example.com, Acme", when known.
        who: Option<String>,
        reason: String,
        using: Option<Side>,
    },
    /// Which of the person's accounts this computer's Claude Code is
    /// signed in to isn't known, and a switch depends on it: asked, never
    /// guessed.
    #[serde(rename_all = "camelCase")]
    WhichSignIn {
        id: String,
        engine: Engine,
        /// Who Claude Code says it is signed in as.
        email: Option<String>,
    },
}

impl AccountNeed {
    pub fn id(&self) -> &str {
        match self {
            AccountNeed::Limit { id, .. }
            | AccountNeed::AllFull { id, .. }
            | AccountNeed::SignIn { id, .. }
            | AccountNeed::Reset { id, .. }
            | AccountNeed::InTerminal { id, .. }
            | AccountNeed::Refused { id, .. }
            | AccountNeed::WhichSignIn { id, .. } => id,
        }
    }
}

/// Sessions were moved off `from` onto `to` because `from` was full. Kept
/// once per pair, across restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MovedOff {
    pub engine: Engine,
    pub from: Option<Uuid>,
    pub to: Option<Uuid>,
}

pub fn side_key(id: Option<Uuid>) -> String {
    id.map_or_else(|| "own".to_string(), |id| id.simple().to_string())
}

/// How far into a plan window a login is, in percent, past which a move
/// takes it last: the plan-usage guard's threshold, where background work
/// on a login is paused. A login past it is still better than none.
pub const HEADROOM_GUARD: f64 = usage::NEARLY_FULL;

/// Of the logins with room (`room`, in the order a switch takes them), the
/// one a move takes: the first under [`HEADROOM_GUARD`] in every plan
/// window as last read (`used`; none read counts as under), else the first.
pub fn with_headroom(
    room: &[Option<Uuid>],
    used: &std::collections::HashMap<Option<Uuid>, f64>,
) -> Option<Option<Uuid>> {
    room.iter()
        .find(|side| used.get(side).is_none_or(|u| *u < HEADROOM_GUARD))
        .or(room.first())
        .copied()
}

/// What a one-word probe of a login said ([`claude_probe_said`]): whether
/// it serves a call now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// It answered.
    Serves,
    /// It is at its plan's limit.
    Full,
    /// The provider refused the account itself, in plain words.
    Refused(&'static str),
    /// It didn't answer, and why.
    Failed(String),
}

/// What `claude -p --output-format json` printed for a probe: its result's
/// words decide, a limit or a refusal of the account named as such, any
/// other error a failure, and an answer that it serves.
pub fn claude_probe_said(out: &str) -> Probe {
    let (is_error, words) = probe_result(out);
    if crate::limit::says_plan_limit(&words) || crate::limit::says_extra_usage(&words) {
        return Probe::Full;
    }
    if let Some(why) = usage::claude_account_refusal(&words) {
        return Probe::Refused(why);
    }
    match (is_error, words.trim()) {
        (false, w) if !w.is_empty() => Probe::Serves,
        (_, "") => Probe::Failed(NO_ANSWER.into()),
        (_, w) => Probe::Failed(w.chars().take(200).collect()),
    }
}

/// Whether a probe was refused because extra usage is spent.
pub fn claude_probe_out_of_credit(out: &str) -> bool {
    crate::limit::says_extra_usage(&probe_result(out).1)
}

/// What a probe that ended without a word is said to have done.
pub const NO_ANSWER: &str = "Claude Code didn't answer";

/// Whether a probe's result is an error, and its words.
fn probe_result(out: &str) -> (bool, String) {
    #[derive(Deserialize)]
    struct Said {
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        result: Option<String>,
    }
    let said: Option<Said> = out
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str(l.trim()).ok())
        .or_else(|| serde_json::from_str(out.trim()).ok());
    match said {
        Some(s) => (s.is_error, s.result.unwrap_or_default()),
        None => (true, out.trim().to_string()),
    }
}

/// The plan's limits a probe said, from the last `rate_limit_event` of its
/// stream, in the shape Desk's plugin reports them: none from a CLI that
/// said none.
pub fn claude_probe_limits(out: &str) -> Option<serde_json::Value> {
    out.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
        .find_map(|event| usage::claude_event_limits(&event))
}

/// What a probe's reports said beyond how full the plan is, and the names of
/// the fields they came with.
pub fn claude_probe_report(out: &str) -> (ClaudeReport, Vec<String>) {
    let mut report = ClaudeReport::default();
    let mut fields = std::collections::BTreeSet::new();
    for line in out.lines() {
        if let Ok(event) = serde_json::from_str::<serde_json::Value>(line.trim()) {
            report.hear(&event);
            fields.extend(claude_report_fields(&event));
        }
    }
    (report, fields.into_iter().collect())
}

/// The account needs, from what Desk read of each account's plan.
/// `on` is the running sessions on each side; `own_signed_in` whether the
/// CLI's own sign-in is a plan this computer runs on (a side, from and to);
/// `own_takes` whether a move may go to it now (its last check answered).
pub fn needs(
    engine: Engine,
    accounts: &[Account],
    standing: &std::collections::HashMap<Option<Uuid>, Standing>,
    on: &std::collections::HashMap<Option<Uuid>, Vec<Uuid>>,
    moved_off: &[MovedOff],
    own_signed_in: bool,
    own_takes: bool,
    usable: &std::collections::HashSet<Uuid>,
    used: &std::collections::HashMap<Option<Uuid>, f64>,
    now: DateTime<Utc>,
) -> Vec<AccountNeed> {
    // Only an account whose sign-in reads can be moved to.
    let takes = |id: &Option<Uuid>| id.map_or(own_takes, |id| usable.contains(&id));
    let mut sides: Vec<Option<Uuid>> = accounts
        .iter()
        .filter(|a| a.engine == engine)
        .map(|a| Some(a.id))
        .collect();
    // The default first, as a switch picks it.
    sides.sort_by_key(|id| !accounts.iter().any(|a| Some(a.id) == *id && a.is_default));
    if own_signed_in {
        sides.push(None);
    }
    if sides.len() < 2 {
        return Vec::new();
    }
    let full = |id: &Option<Uuid>| standing.get(id).and_then(|s| s.full(now));
    let held = |id: &Option<Uuid>| standing.get(id).and_then(|s| s.held(now));
    let mut out = Vec::new();
    for from in &sides {
        let Some(resets_at) = full(from) else {
            continue;
        };
        let sessions = on.get(from).cloned().unwrap_or_default();
        if sessions.is_empty() {
            continue;
        }
        let room: Vec<Option<Uuid>> = sides
            .iter()
            .filter(|to| *to != from && held(to).is_none() && takes(to))
            .copied()
            .collect();
        match with_headroom(&room, used) {
            Some(to) => out.push(AccountNeed::Limit {
                id: format!("limit:{}:{}", side_key(*from), side_key(to)),
                engine,
                from: Side::of(accounts, *from),
                to: Side::of(accounts, to),
                sessions,
                resets_at,
            }),
            None => {
                if !out.iter().any(|n| matches!(n, AccountNeed::AllFull { .. })) {
                    out.push(AccountNeed::AllFull {
                        id: "all-full".into(),
                        engine,
                        resets: sides
                            .iter()
                            .map(|s| {
                                let until = match held(s) {
                                    Some(full) => full.until,
                                    // Room, but only for other models.
                                    None => standing.get(s).and_then(|s| {
                                        let said = s.model_bars(now).filter(|h| h.said);
                                        said.map(|h| h.until).max()
                                    }),
                                };
                                (Side::of(accounts, *s), until)
                            })
                            .collect(),
                    });
                }
            }
        }
    }
    for m in moved_off.iter().filter(|m| m.engine == engine) {
        // Only once it has truly reset: never on another account's room.
        let reset = standing.get(&m.from).is_none_or(|s| s.reset_confirmed(now));
        let back = reset && held(&m.from).is_none() && sides.contains(&m.from) && takes(&m.from);
        let sessions = on.get(&m.to).cloned().unwrap_or_default();
        let id = format!("reset:{}:{}", side_key(m.from), side_key(m.to));
        if back && !sessions.is_empty() && !out.iter().any(|n| n.id() == id) {
            out.push(AccountNeed::Reset {
                id,
                engine,
                account: Side::of(accounts, m.from),
                from: Side::of(accounts, m.to),
                sessions,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_takes_the_first_login_under_the_guard_else_the_first_with_room() {
        let (a, b, c) = (Some(Uuid::new_v4()), Some(Uuid::new_v4()), None);
        let used: std::collections::HashMap<Option<Uuid>, f64> =
            [(a, 91.0), (b, 40.0)].into_iter().collect();
        assert_eq!(with_headroom(&[a, b, c], &used), Some(b));
        // Never read: under it.
        assert_eq!(with_headroom(&[a, c], &used), Some(c));
        // Every one past it: still the first, better than none.
        let past: std::collections::HashMap<Option<Uuid>, f64> =
            [(a, 95.0), (b, 85.0)].into_iter().collect();
        assert_eq!(with_headroom(&[a, b], &past), Some(a));
        assert_eq!(with_headroom(&[], &past), None);
    }

    #[test]
    fn a_probes_stream_says_the_plans_limits_from_its_last_event() {
        let stream = [
            r#"{"type":"system","subtype":"init"}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{"five_hour":{"utilization":0.5,"resetsAt":1790676600}}}}"#,
            "not json",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{"five_hour":{"utilization":0.12,"resetsAt":1790676600}}}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"OK"}"#,
        ]
        .join("\n");
        let limits = claude_probe_limits(&stream).unwrap();
        assert_eq!(limits[0]["kind"], "five_hour");
        assert!((limits[0]["percentUsed"].as_f64().unwrap() - 12.0).abs() < 1e-9);
        assert_eq!(
            claude_probe_said(&stream),
            Probe::Serves,
            "its verdict as before"
        );
        assert_eq!(
            claude_probe_limits(r#"{"type":"result","result":"OK"}"#),
            None
        );
        assert_eq!(claude_probe_limits(""), None);
    }

    #[test]
    fn an_account_is_read_by_what_was_heard_of_it_and_while_a_stop_holds() {
        let now = Utc::now();
        let mins = chrono::Duration::minutes;
        let stale = now - usage::READ_EVERY;
        let full = Standing {
            read_at: Some(stale),
            windows: vec![crate::usage::LimitWindow {
                used_percent: 100.0,
                resets_at: Some(now + mins(60)),
                minutes: 300,
            }],
            ..Default::default()
        };
        assert!(
            Standing::default().read_due(None, now).is_some(),
            "nothing heard"
        );
        assert!(
            Standing {
                read_at: Some(now - mins(5)),
                signed_in_at: Some(now - mins(1)),
                ..Default::default()
            }
            .read_due(None, now)
            .is_some(),
            "nothing heard since it was signed in again"
        );
        assert_eq!(
            full.read_due(None, now),
            Some(usage::ReadDue::Full),
            "full, a quarter of an hour on"
        );
        assert!(
            Standing {
                ok_at: Some(now - mins(2)),
                ..full.clone()
            }
            .read_due(None, now)
            .is_none(),
            "a call served on it lately"
        );
        assert!(
            full.read_due(Some(now - mins(2)), now).is_none(),
            "a read of it answered lately, its windows unsaid"
        );
        let roomy = Standing {
            read_at: Some(now - usage::IDLE_READ_EVERY),
            ok_at: Some(now - mins(1)),
            windows: vec![crate::usage::LimitWindow {
                used_percent: 40.0,
                resets_at: Some(now + mins(60)),
                minutes: 300,
            }],
            ..Default::default()
        };
        assert_eq!(
            roomy.read_due(None, now),
            Some(usage::ReadDue::Idle),
            "room, unread for half an hour, however lately a call served"
        );
        assert!(
            Standing {
                read_at: Some(now - mins(20)),
                ..roomy.clone()
            }
            .read_due(None, now)
            .is_none(),
            "room, read lately"
        );
        assert!(
            roomy.read_due(Some(now - mins(2)), now).is_none(),
            "room, a read of it answered lately"
        );
        let stopped = Standing {
            read_at: Some(stale),
            hit_at: Some(now - mins(30)),
            hit_until: Some(now + mins(60)),
            ..Default::default()
        };
        assert!(stopped.read_due(None, now).is_some(), "full by its stop");
        let began_again = Standing {
            hit_window: Some(300),
            read_at: Some(now - mins(20)),
            windows: vec![crate::usage::LimitWindow {
                used_percent: 10.0,
                resets_at: Some(now + mins(200)),
                minutes: 300,
            }],
            ..stopped.clone()
        };
        assert!(began_again.full(now).is_none());
        assert!(
            began_again.read_due(None, now).is_none(),
            "a stop a reading since shows over holds nothing"
        );
        assert!(
            Standing {
                hit_until: Some(now - mins(3)),
                read_at: Some(now - mins(10)),
                ..stopped
            }
            .read_due(None, now)
            .is_some(),
            "the reset its stop said passed"
        );
    }

    #[test]
    fn a_login_may_be_at_its_limit_until_its_reset_or_a_reading_with_room_whatever_served_since() {
        let now = Utc::now();
        let mins = chrono::Duration::minutes;
        let window = |used_percent, minutes, resets_at| crate::usage::LimitWindow {
            used_percent,
            resets_at,
            minutes,
        };
        let spent = |resets_at| Standing {
            read_at: Some(now - mins(20)),
            windows: vec![
                window(100.0, 300, resets_at),
                window(40.0, 10_080, Some(now + mins(3_000))),
            ],
            ..Default::default()
        };
        let resets = now + mins(60);
        let served = Standing {
            ok_at: Some(now - mins(5)),
            started_at: Some(now - mins(6)),
            ..spent(Some(resets))
        };
        assert_eq!(
            served.full_by(now),
            None,
            "a call served: sessions go on it"
        );
        assert_eq!(
            served.at_limit(now),
            Some(Full {
                until: Some(resets),
                minutes: Some(300)
            }),
            "extra usage may have paid for the call that served"
        );
        assert!(
            spent(Some(now - chrono::Duration::seconds(30)))
                .at_limit(now)
                .is_some(),
            "its reset has only just passed"
        );
        assert_eq!(spent(Some(now - mins(2))).at_limit(now), None, "reset");
        assert_eq!(
            spent(None).at_limit(now),
            Some(Full {
                until: None,
                minutes: Some(300)
            }),
            "no reset said: none is told"
        );
        assert_eq!(
            spent(None).at_limit(now + mins(300)),
            None,
            "no reset said: over once its length has gone by"
        );
        assert_eq!(
            Standing {
                signed_in_at: Some(now - mins(1)),
                ..spent(Some(resets))
            }
            .at_limit(now),
            None,
            "another sign-in's reading"
        );
        let stopped = Standing {
            hit_at: Some(now - mins(400)),
            ok_at: Some(now - mins(5)),
            ..Default::default()
        };
        assert_eq!(
            stopped.at_limit(now),
            Some(Full {
                until: None,
                minutes: None
            }),
            "a stop that said neither its window nor its reset may be the week's"
        );
        let until = Standing {
            hit_until: Some(now + mins(3_000)),
            hit_window: Some(10_080),
            ..stopped
        };
        assert_eq!(
            until.at_limit(now).and_then(|f| f.until),
            Some(now + mins(3_000))
        );
        let room = Standing {
            read_at: Some(now - mins(5)),
            windows: vec![window(40.0, 10_080, Some(now + mins(3_000)))],
            ..until.clone()
        };
        assert_eq!(
            room.at_limit(now),
            None,
            "served, and read with room, since"
        );
        assert!(
            Standing {
                windows: vec![window(100.0, 10_080, Some(now + mins(3_000)))],
                ..room
            }
            .at_limit(now)
            .is_some(),
            "served, and read as spent, since"
        );
        assert_eq!(until.at_limit(now + mins(3_002)), None, "its reset passed");
        assert_eq!(Standing::default().at_limit(now), None, "nothing known");
    }

    #[test]
    fn a_stop_learnt_with_another_standing_keeps_the_window_it_was_on() {
        let now = Utc::now();
        let stop = Standing {
            hit_at: Some(now - chrono::Duration::hours(6)),
            hit_window: Some(300),
            ..Default::default()
        };
        assert_eq!(stop.at_limit(now), None, "its five hours have gone by");
        let merged = Standing::default().merged(&stop);
        assert_eq!(merged.hit_window, Some(300));
        assert_eq!(merged.at_limit(now), None);
    }

    #[test]
    fn no_move_is_offered_to_a_login_that_may_be_at_its_limit() {
        use std::collections::HashMap;
        let now = Utc::now();
        let account = |name: &str, is_default| Account {
            id: Uuid::new_v4(),
            engine: Engine::Claude,
            name: name.into(),
            is_default,
            created_at: now,
        };
        let (work, spare) = (account("Work", true), account("Spare", false));
        let usable: std::collections::HashSet<Uuid> = [work.id, spare.id].into();
        let stopped = |ago: chrono::Duration, until: Option<DateTime<Utc>>| Standing {
            hit_at: Some(now - ago),
            hit_until: until,
            ..Default::default()
        };
        let asked = |spare_stands: Standing, on: Option<Uuid>, moved_off: &[MovedOff]| {
            let mut standing = HashMap::from([(Some(spare.id), spare_stands)]);
            if on == Some(work.id) {
                let soon = now + chrono::Duration::hours(1);
                standing.insert(
                    Some(work.id),
                    stopped(chrono::Duration::hours(1), Some(soon)),
                );
            }
            needs(
                Engine::Claude,
                &[work.clone(), spare.clone()],
                &standing,
                &HashMap::from([(on, vec![Uuid::new_v4()])]),
                moved_off,
                false,
                true,
                &usable,
                &Default::default(),
                now,
            )
        };
        let hour = chrono::Duration::hours(1);
        let reset_ago = |secs| stopped(hour, Some(now - chrono::Duration::seconds(secs)));
        // Hour 6 of a stop that said no reset, and the minute after one said.
        for held in [stopped(hour * 6, None), reset_ago(30)] {
            assert_eq!(held.full_by(now), None);
            let n = asked(held, Some(work.id), &[]);
            assert!(matches!(&n[..], [AccountNeed::AllFull { .. }]), "{n:?}");
        }
        let n = asked(reset_ago(61), Some(work.id), &[]);
        assert!(
            matches!(&n[..], [AccountNeed::Limit { to, .. }] if to.id == Some(spare.id)),
            "{n:?}"
        );
        // Nor back to one, until that minute has gone by.
        let moved = [MovedOff {
            engine: Engine::Claude,
            from: Some(spare.id),
            to: None,
        }];
        assert!(asked(reset_ago(30), None, &moved).is_empty());
        let n = asked(reset_ago(61), None, &moved);
        assert!(matches!(&n[..], [AccountNeed::Reset { .. }]), "{n:?}");
    }

    #[test]
    fn a_plans_windows_are_said_in_plain_words_extra_usage_left_out() {
        let w = |used: f64, minutes: u32| crate::usage::LimitWindow {
            used_percent: used,
            resets_at: None,
            minutes,
        };
        assert_eq!(
            windows_said(&[w(12.4, 300), w(39.6, 10_080), w(80.0, 43_200)]),
            "5-hour 12%, weekly 40%"
        );
        assert_eq!(
            windows_said(&[w(5.0, 120), w(5.0, 1440)]),
            "2-hour 5%, 1-day 5%"
        );
        assert_eq!(windows_said(&[]), "");
    }

    #[test]
    fn a_probe_is_read_from_what_claude_code_printed() {
        let ok = r#"{"type":"result","subtype":"success","is_error":false,"result":"OK"}"#;
        assert_eq!(claude_probe_said(ok), Probe::Serves);
        let refused = r#"{"type":"result","subtype":"success","is_error":true,"result":"Your organization has disabled Claude subscription access for Claude Code · Use an Anthropic API key instead, or ask your admin to enable access"}"#;
        assert_eq!(
            claude_probe_said(refused),
            Probe::Refused("its organisation has turned off Claude Code access")
        );
        let full = r#"{"type":"result","is_error":true,"result":"You've hit your weekly limit · resets 4pm (Europe/London)"}"#;
        assert_eq!(claude_probe_said(full), Probe::Full);
        assert!(matches!(
            claude_probe_said(r#"{"type":"result","is_error":true,"result":"API Error: 500"}"#),
            Probe::Failed(_)
        ));
        assert_eq!(claude_probe_said(""), Probe::Failed(NO_ANSWER.into()));
        assert!(!claude_probe_out_of_credit(full));
        // Extra usage is spent only once the plan's own limit is reached.
        let spent = r#"{"type":"result","is_error":true,"result":"You're out of extra usage"}"#;
        assert_eq!(claude_probe_said(spent), Probe::Full);
        assert!(claude_probe_out_of_credit(spent));
        // Plain words, as an older CLI may print them.
        assert_eq!(
            claude_probe_said("Your account is on hold"),
            Probe::Refused("the account is on hold")
        );
    }

    #[test]
    fn only_a_claude_page_coming_back_to_a_localhost_callback_is_direct() {
        let page = |redirect: &str| {
            format!("https://claude.com/cai/oauth/authorize?code=true&client_id=c&response_type=code&redirect_uri={redirect}&scope=user%3Ainference&state=s")
        };
        let direct = direct_sign_in(&page("http%3A%2F%2Flocalhost%3A34503%2Fcallback")).unwrap();
        assert_eq!(direct.port, 34503);
        assert!(direct
            .url
            .starts_with("https://claude.com/cai/oauth/authorize?"));
        assert_eq!(
            direct_sign_in(&format!(
                "{}\n",
                page("http%3A%2F%2Flocalhost%3A34503%2Fcallback")
            ))
            .map(|d| d.port),
            Some(34503)
        );
        // The page with a code, another host, port or path, or a second
        // redirect, isn't one.
        assert_eq!(
            direct_sign_in(&page(
                "https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback"
            )),
            None
        );
        assert_eq!(
            direct_sign_in(&page("http%3A%2F%2Fevil.example%3A34503%2Fcallback")),
            None
        );
        assert_eq!(
            direct_sign_in(&page("http%3A%2F%2Flocalhost%3A80%2Fcallback")),
            None
        );
        assert_eq!(
            direct_sign_in(&page("http%3A%2F%2Flocalhost%3A99999%2Fcallback")),
            None
        );
        assert_eq!(
            direct_sign_in(&page("http%3A%2F%2Flocalhost%3A34503%2Fother")),
            None
        );
        assert_eq!(
            direct_sign_in(&page("http%3A%2F%2Flocalhost%3A%2B34503%2Fcallback")),
            None
        );
        assert_eq!(
            direct_sign_in(&format!(
                "{}&redirect_uri=http%3A%2F%2Flocalhost%3A1%2Fcallback",
                page("http%3A%2F%2Flocalhost%3A34503%2Fcallback")
            )),
            None
        );
        assert_eq!(direct_sign_in("https://evil.example/oauth/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A34503%2Fcallback"), None);
        assert_eq!(direct_sign_in("http://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A34503%2Fcallback"), None);
        assert_eq!(
            direct_sign_in(
                "https://claude.ai/a b?redirect_uri=http%3A%2F%2Flocalhost%3A34503%2Fcallback"
            ),
            None
        );
        // Read as a browser reads it: a `\` or `@` doesn't keep Claude's host.
        for bad in [
            "https://evil.example\\@claude.ai/?redirect_uri=http%3A%2F%2Flocalhost%3A34503%2Fcallback",
            "https://evil.example\\.claude.ai/?redirect_uri=http%3A%2F%2Flocalhost%3A34503%2Fcallback",
            "https://claude.ai:8443/?redirect_uri=http%3A%2F%2Flocalhost%3A34503%2Fcallback",
            "https://claude.ai/?redirect_uri=http%3A%2F%2Flocalhost%3A34503%2Fcallback%3Fx%3D1",
        ] {
            assert_eq!(direct_sign_in(bad), None, "{bad}");
        }
        assert!(!sign_in_host("https://evil.example\\@claude.ai/"));
        assert!(sign_in_host(
            "https://platform.claude.com/oauth/authorize?code=true"
        ));
        // A page someone published on Claude's own domains is never one.
        assert_eq!(
            direct_sign_in("https://claude.ai/public/artifacts/x?redirect_uri=http%3A%2F%2Flocalhost%3A34503%2Fcallback"),
            None
        );
        assert!(!sign_in_host(
            "https://platform.claude.com/oauth/code/callback"
        ));
    }
    use crate::model::SessionState as S;

    fn token() -> String {
        format!("{TOKEN_PREFIX}at01-{}", "Ab3_-".repeat(20))
    }

    #[test]
    fn a_token_is_never_shown_by_debug() {
        let t = AccountToken::new(&token()).unwrap();
        assert_eq!(format!("{t:?}"), "AccountToken(…)");
        assert!(!format!("{:?}", Some(&t)).contains("Ab3"));
        assert!(AccountToken::new("short").is_err());
        assert!(AccountToken::new("has a space in it but is long enough").is_err());
        assert_eq!(
            AccountToken::new(&format!("  {}\n", token()))
                .unwrap()
                .expose(),
            token()
        );
    }

    #[test]
    fn the_file_keeps_each_accounts_token_privately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts").join("keys.json");
        let keys = FileKeys::new(&path);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(keys.get(a).unwrap(), None);
        let t = AccountToken::new(&token()).unwrap();
        keys.set(a, &t).unwrap();
        keys.set(b, &AccountToken::new(&format!("{}x", token())).unwrap())
            .unwrap();
        assert_eq!(keys.get(a).unwrap(), Some(t));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        keys.delete(a).unwrap();
        assert_eq!(keys.get(a).unwrap(), None);
        assert!(keys.get(b).unwrap().is_some());
        keys.delete(a).unwrap();
    }

    #[test]
    fn names_are_one_short_line_and_each_once() {
        assert_eq!(check_name("  Work ", []).unwrap(), "Work");
        assert!(check_name(" ", []).is_err());
        assert!(check_name(&"x".repeat(41), []).is_err());
        assert!(check_name("a\nb", []).is_err());
        assert!(check_name("work", ["Work".to_string()]).is_err());
    }

    #[test]
    fn a_new_session_runs_on_the_default_or_the_clis_own_sign_in() {
        let account = |engine, is_default| Account {
            id: Uuid::new_v4(),
            engine,
            name: "x".into(),
            is_default,
            created_at: Utc::now(),
        };
        let work = account(Engine::Claude, true);
        let other = account(Engine::Claude, false);
        let codex = account(Engine::Codex, true);
        let all = vec![other.clone(), work.clone(), codex.clone()];
        assert_eq!(default_of(&all, Engine::Claude), Some(work.id));
        assert_eq!(default_of(&all, Engine::Codex), Some(codex.id));
        assert_eq!(default_of(&[other], Engine::Claude), None);
    }

    #[test]
    fn a_switch_waits_for_a_working_turn_and_continues_one_stopped_on_its_limit() {
        assert_eq!(switch_when(S::Idle, true, false), SwitchWhen::Now);
        assert_eq!(switch_when(S::Done, true, false), SwitchWhen::Now);
        assert_eq!(switch_when(S::Working, true, false), SwitchWhen::AfterTurn);
        assert_eq!(switch_when(S::Blocked, true, true), SwitchWhen::AfterTurn);
        assert_eq!(
            switch_when(S::Done, true, true),
            SwitchWhen::NowWithContinue
        );
        assert_eq!(switch_when(S::Idle, false, true), SwitchWhen::NextStart);
        assert_eq!(switch_when(S::Stopped, true, false), SwitchWhen::NextStart);
    }

    #[test]
    fn a_token_works_only_when_claude_code_signs_in_by_it() {
        assert!(claude_token_works(r#"{"loggedIn":true,"authMethod":"oauth_token"}"#).is_ok());
        let key = claude_token_works(r#"{"loggedIn":true,"authMethod":"api_key"}"#).unwrap_err();
        assert!(
            key.contains("apiKeyHelper") && !key.contains("api_key"),
            "{key}"
        );
        assert!(claude_token_works(r#"{"loggedIn":false}"#).is_err());
        assert!(claude_token_works("Not json").is_err());
    }

    #[test]
    fn a_setup_screen_gives_its_page_its_code_prompt_and_token() {
        let t = token();
        let screen = format!(
            "Opening browser to sign in…\n\
             Browser didn't open? Use the url below to sign in:\n\
             https://claude.ai/oauth/authorize?code=true&client_id=abc&state=xyz\n\
             Paste code here if prompted >\n\
             ✓ Long-lived authentication token created successfully!\n\
             Your OAuth token (valid for 1 year):\n\
             {t}\n\
             Store this token securely. Use this token by setting: export CLAUDE_CODE_OAUTH_TOKEN=<token>\n"
        );
        let said = setup_said(&screen);
        assert_eq!(
            said.url.as_deref(),
            Some("https://claude.ai/oauth/authorize?code=true&client_id=abc&state=xyz")
        );
        assert!(said.asks_code);
        assert_eq!(
            said.token.as_ref().map(AccountToken::expose),
            Some(t.as_str())
        );
        assert!(!said.failed);
        let failed = setup_said("OAuth error: Request failed with status code 400\n");
        assert!(failed.failed);
        assert_eq!(failed.token, None);
        let header = "Your OAuth token (valid for 1 year):";
        let token_on = |rows: &str| setup_said(&format!("{rows}\n{TOKEN_DRAWN}.")).token;
        assert!(token_on(&format!("{header}\n{t}")).is_some());
        assert_eq!(token_on(&format!("{header}\nsk-ant-oat01-short")), None);
        // Only below the line that says it is the token.
        assert_eq!(token_on(&t), None);
        assert_eq!(token_on(&format!("{t}\n{header}")), None);
        // Only alone on its row: more there is what the row showed before.
        for rest in ["/cd", " cd", "&state=s", "…"] {
            assert_eq!(token_on(&format!("{header}\n{t}{rest}")), None, "{rest}");
        }
        // Only once the row below it says it is done.
        assert_eq!(setup_said(&format!("{header}\n{t}\n")).token, None);
        assert_eq!(
            setup_said(&format!("{header}\n{t}\nStore this tok")).token,
            None
        );
        let url_on = |page: &str| setup_said(&format!("{page}\nPaste code here if prompted >")).url;
        // Only a claude.ai or anthropic.com page.
        for page in [
            "https://evil.example/oauth/authorize",
            "https://claude.ai.evil.example/oauth",
            "https://user@claude.ai/oauth",
            "http://claude.ai/oauth/authorize",
        ] {
            assert_eq!(url_on(page), None, "{page}");
        }
        // Only the sign-in page itself, never another page on its domains.
        for other in [
            "https://console.anthropic.com/oauth/code/callback",
            "https://claude.ai/public/artifacts/abc",
            "https://claude.com/cai/oauth/authorize/../../public/x",
            "https://platform.claude.com/oauth/code/callback",
            "https://www.claude.ai/oauth/authorize",
        ] {
            assert_eq!(url_on(other), None, "{other}");
        }
        for page in [
            "https://claude.com/cai/oauth/authorize?code=true",
            "https://platform.claude.com/oauth/authorize?code=true",
        ] {
            assert_eq!(url_on(page).as_deref(), Some(page));
            assert_eq!(setup_said(page).url, None, "its row may be partial");
        }
    }

    /// Words as Claude Code 2.1.330 draws them on a new row at column `col`:
    /// down a row, then each word at its own column, the blanks between them
    /// skipped, never written.
    fn row(col: usize, words: &str) -> String {
        let mut out = format!("\x1b[{col}G\x1b[B");
        let mut at = col;
        for w in words.split(' ') {
            out.push_str(&format!("\x1b[{at}G{w}"));
            at += w.chars().count() + 1;
        }
        out
    }

    /// A page longer than a token.
    fn long_page() -> String {
        format!(
            "https://claude.com/cai/oauth/authorize?code=true&client_id=abc&code_challenge={}&state=s",
            "x".repeat(200)
        )
    }

    /// Claude Code 2.1.330's screen while it waits for the browser.
    fn waiting(page: &str) -> String {
        [
            "\x1b[?25l\x1b[2mClaude Code\x1b[22m".to_string(),
            row(2, "This will guide you through long-lived (1-year) auth token setup for your Claude account."),
            row(2, "Browser didn't open? Use the URL below to sign in c to copy"),
            format!("\r\n\x1b]8;;{page}\x07\x1b[2m{page}\x1b[22m\x1b]8;;\x07"),
            row(2, "Paste code here if prompted >"),
        ]
        .concat()
    }

    /// What it draws over [`waiting`] once the token is made, the token's
    /// last run of `A`s as one repeated; and that token.
    fn token_frame() -> (String, String) {
        const RUN: usize = 40;
        let head = token();
        let frame = [
            "\x1b[3A\x1b[2G\x1b[J".to_string(),
            "\x1b[32m\u{2713}\x1b[39m\x1b[4GLong-lived\x1b[15Gauthentication\x1b[30Gtoken\x1b[36Gcreated\x1b[X".to_string(),
            row(2, "Your OAuth token (valid for 1 year):"),
            format!("\x1b[2G\x1b[B\x1b[33m{head}A\x1b[{}b\x1b[39m\x1b[K", RUN - 1),
            row(2, "Store this token securely. You won't be able to see it again."),
            row(2, "Use this token by setting: export CLAUDE_CODE_OAUTH_TOKEN=<token>"),
        ]
        .concat();
        (frame, format!("{head}{}", "A".repeat(RUN)))
    }

    /// Draws `frame` a byte at a time over `before`, reading the screen
    /// after each: the token and the page are each read whole or not at
    /// all, the token only once [`TOKEN_DRAWN`] shows. What is read at the
    /// end.
    fn drawn_in_pieces(
        cols: u16,
        before: &str,
        frame: &str,
        token: Option<&str>,
        page: Option<&str>,
    ) -> SetupSaid {
        let mut term = crate::vt::Term::new(cols, 24, 200);
        term.feed(before.as_bytes());
        for (at, byte) in frame.bytes().enumerate() {
            term.feed(&[byte]);
            let text = term.text();
            let said = setup_said(&text);
            if let Some(read) = &said.token {
                assert!(Some(read.expose()) == token, "cut after byte {at}");
                assert!(text.contains(TOKEN_DRAWN), "early, after byte {at}");
            }
            if let Some(read) = said.url.as_deref() {
                assert_eq!(Some(read), page, "after byte {at}");
            }
        }
        setup_said(&term.text())
    }

    #[test]
    fn a_screen_cut_anywhere_gives_the_page_and_the_token_whole_or_not_at_all() {
        let page = long_page();
        let said = drawn_in_pieces(1000, "", &waiting(&page), None, Some(&page));
        assert_eq!(said.url.as_deref(), Some(page.as_str()));
        assert!(said.asks_code && said.token.is_none());

        let (frame, t) = token_frame();
        let said = drawn_in_pieces(1000, &waiting(&page), &frame, Some(&t), Some(&page));
        assert_eq!(
            said.token.as_ref().map(AccountToken::expose),
            Some(t.as_str())
        );
    }

    #[test]
    fn a_token_drawn_over_the_page_is_never_read_with_the_pages_rest() {
        let (page, t) = (long_page(), token());
        let head = "\x1b[2A\x1b[2G\x1b[KYour OAuth token (valid for 1 year):\x1b[1G\x1b[B \x1b[33m";
        let done = "\x1b[39m\x1b[K\x1b[2G\x1b[B\x1b[2KStore this token securely.";
        // Partway, the page's end still follows it on its row.
        let mut term = crate::vt::Term::new(1000, 24, 200);
        term.feed(format!("{}{head}{}", waiting(&page), &t[..60]).as_bytes());
        assert!(term
            .text()
            .contains(&format!("{}{}", &t[..60], &page[61..])));
        let said = drawn_in_pieces(
            1000,
            &waiting(&page),
            &format!("{head}{t}{done}"),
            Some(&t),
            Some(&page),
        );
        assert_eq!(
            said.token.as_ref().map(AccountToken::expose),
            Some(t.as_str())
        );
    }

    #[test]
    fn a_wrapped_token_is_read_whole_and_one_broken_over_two_rows_not_at_all() {
        let t = token();
        let screen = |token: &str| {
            format!("Your OAuth token (valid for 1 year):\r\n\r\n{token}\r\n\r\nStore this token securely.\r\n")
        };
        // Wrapped by the terminal: still one row.
        let said = drawn_in_pieces(60, "", &screen(&t), Some(&t), None);
        assert_eq!(
            said.token.as_ref().map(AccountToken::expose),
            Some(t.as_str())
        );
        // Broken by the CLI itself, wherever it is.
        for at in [45, 58, t.len() - 1] {
            let broken = format!("{}\r\n{}", &t[..at], &t[at..]);
            assert_eq!(
                drawn_in_pieces(60, "", &screen(&broken), None, None).token,
                None
            );
        }
    }

    fn standing(windows: &[(f64, Option<i64>)], read_at: i64, hit_at: Option<i64>) -> Standing {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        Standing {
            windows: windows
                .iter()
                .map(|(used, reset)| crate::usage::LimitWindow {
                    used_percent: *used,
                    resets_at: reset.map(at),
                    minutes: 10_080,
                })
                .collect(),
            read_at: Some(at(read_at)),
            hit_at: hit_at.map(at),
            hit_until: None,
            hit_window: None,
            ..Default::default()
        }
    }

    #[test]
    fn another_clocks_times_are_shifted_but_the_servers_resets_never_are() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let mut s = standing(&[(20.0, Some(700))], 50, Some(10));
        s.hit_until = Some(at(600));
        let seen = s.as_seen(chrono::Duration::minutes(5), at(100)).unwrap();
        assert_eq!((seen.read_at, seen.hit_at), (Some(at(55)), Some(at(15))));
        assert_eq!(seen.hit_until, Some(at(600)));
        assert_eq!(seen.windows[0].resets_at, Some(at(700)));
        assert_eq!(
            s.as_seen(chrono::Duration::zero(), at(20)),
            None,
            "read in the future"
        );
    }

    #[test]
    fn a_reset_claude_code_said_holds_until_it_passes() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        // Stopped at minute 10 on the weekly window, resetting at 600 by
        // Claude Code's word: a later reading of that same window, not yet
        // begun again, doesn't end it; its time does.
        let mut s = standing(&[(99.0, Some(600))], 50, Some(10));
        s.hit_until = Some(at(600));
        s.hit_window = Some(10_080);
        assert_eq!(s.full(at(60)), Some(Some(at(600))));
        assert_eq!(s.full(at(599)), Some(Some(at(600))));
        assert_eq!(s.full(at(601)), None);
        // A reading of it since, its window begun again with room: reset.
        s.read_at = Some(at(70));
        s.windows[0].used_percent = 20.0;
        s.windows[0].resets_at = Some(at(20_000));
        assert_eq!(s.full(at(80)), None);
        // The other window begun again says nothing of this one.
        s.hit_window = Some(300);
        assert_eq!(s.full(at(80)), Some(Some(at(600))));
    }

    #[test]
    fn a_stop_on_an_unknown_window_ends_once_a_later_reading_shows_room() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        // The hub's own call found it full at minute 10, until 600, and
        // didn't say which window.
        let mut s = standing(&[(20.0, Some(20_000))], 5, Some(10));
        s.hit_until = Some(at(600));
        assert_eq!(s.full(at(60)), Some(Some(at(600))), "read before it");
        // Read since, that window still resetting when the stop said: the
        // same window, not yet begun again (a reading that lags).
        s.read_at = Some(at(50));
        s.windows = vec![
            crate::usage::LimitWindow {
                used_percent: 99.0,
                resets_at: Some(at(602)),
                minutes: 10_080,
            },
            crate::usage::LimitWindow {
                used_percent: 10.0,
                resets_at: Some(at(200)),
                minutes: 300,
            },
        ];
        assert_eq!(s.full(at(60)), Some(Some(at(600))));
        // Read since with room in every plan window, none resetting then:
        // begun again (the plan was reset early).
        s.windows[0].used_percent = 3.0;
        s.windows[0].resets_at = Some(at(10_600));
        assert_eq!(s.full(at(60)), None);
        assert!(s.reset_confirmed(at(60)));
        // One plan window full in that reading: full on it.
        s.windows[1].used_percent = 100.0;
        assert_eq!(s.full(at(60)), Some(Some(at(200))));
    }

    #[test]
    fn a_refusal_from_before_the_last_sign_in_or_success_locks_nothing() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let refused = || {
            let s = Standing {
                hit_at: Some(at(100)),
                hit_until: Some(at(10_000)),
                hit_window: Some(10_080),
                ..Default::default()
            };
            assert_eq!(s.full(at(200)), Some(Some(at(10_000))));
            s
        };
        // Signed in again since: over, and known to be.
        let mut s = refused();
        s.signed_in_at = Some(at(150));
        assert_eq!(s.full(at(200)), None);
        assert!(s.reset_confirmed(at(200)));
        // A call on it succeeded since: over.
        let mut s = refused();
        s.ok_at = Some(at(150));
        assert_eq!(s.full(at(200)), None);
        // A success before the refusal says nothing of it.
        s.ok_at = Some(at(50));
        assert_eq!(s.full(at(200)), Some(Some(at(10_000))));
        // A stop with no reset said, from before a sign-in: over too.
        let mut s = refused();
        s.hit_until = None;
        s.signed_in_at = Some(at(150));
        assert_eq!(s.full(at(200)), None);
        // A reading at 100% taken before the sign-in was another sign-in's.
        let mut s = standing(&[(100.0, Some(10_000))], 120, None);
        assert!(s.full(at(200)).is_some());
        s.signed_in_at = Some(at(150));
        assert_eq!(s.full(at(200)), None);
        // What another computer knew from before the sign-in brings no stop
        // back, its sign-in and success times are kept, and shifted.
        let mut here = Standing {
            signed_in_at: Some(at(150)),
            ..Default::default()
        };
        assert!(here.learn(&refused()));
        assert_eq!(here.full(at(200)), None);
        let merged = refused().merged(&here);
        assert_eq!(merged.full(at(200)), None);
        let mut there = refused();
        there.ok_at = Some(at(150));
        let seen = there
            .as_seen(chrono::Duration::minutes(5), at(300))
            .unwrap();
        assert_eq!(seen.ok_at, Some(at(155)));
    }

    #[test]
    fn an_account_is_full_until_its_window_resets_or_a_later_reading_has_room() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let full = standing(&[(100.0, Some(600))], 100, None);
        assert_eq!(full.full(at(200)), Some(Some(at(600))));
        assert_eq!(full.full(at(700)), None, "its window reset");
        let hit = standing(&[(80.0, Some(600))], 100, Some(150));
        assert_eq!(
            hit.full(at(200)),
            Some(Some(at(600))),
            "stopped on its limit"
        );
        let after = standing(&[(10.0, Some(900))], 300, Some(150));
        assert_eq!(after.full(at(310)), None, "read with room since");
        assert_eq!(standing(&[(40.0, None)], 100, None).full(at(200)), None);
    }

    /// A Claude plan as Desk reads it: the 5-hour window at 34%, the weekly
    /// well under, and (when `extra`) a monthly extra-usage window spent.
    fn plan_with(extra: Option<(f64, i64)>) -> Standing {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let w = |used, reset, minutes| crate::usage::LimitWindow {
            used_percent: used,
            resets_at: Some(at(reset)),
            minutes,
        };
        let mut windows = vec![w(34.0, 800, 300), w(41.0, 9_000, 10_080)];
        windows.extend(extra.map(|(used, reset)| w(used, reset, 43_200)));
        Standing {
            windows,
            read_at: Some(at(100)),
            ..Default::default()
        }
    }

    #[test]
    fn a_monthly_extra_usage_window_spent_never_fills_a_plan_with_room() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        // The session at 34%, the month's extra usage at 100% until 1 Dec.
        let s = plan_with(Some((100.0, 40_000)));
        assert_eq!(s.full(at(200)), None);
        assert_eq!(s.full_by(at(200)), None);
        // The 5-hour window itself at 100%: full, and it says which and when.
        let mut five = plan_with(None);
        five.windows[0].used_percent = 100.0;
        let full = five.full_by(at(200)).unwrap();
        assert_eq!((full.until, full.minutes), (Some(at(800)), Some(300)));
        assert_eq!(full.window_name(), "5-hour limit");
        let mut week = plan_with(None);
        week.windows[1].used_percent = 100.0;
        let full = week.full_by(at(200)).unwrap();
        assert_eq!((full.until, full.minutes), (Some(at(9_000)), Some(10_080)));
        assert_eq!(full.window_name(), "weekly limit");
    }

    #[test]
    fn a_start_in_the_future_or_on_another_clock_is_shifted_or_dropped() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let mut s = plan_with(None);
        s.started_at = Some(at(90));
        let seen = s.as_seen(chrono::Duration::minutes(5), at(200)).unwrap();
        assert_eq!(seen.started_at, Some(at(95)));
        s.started_at = Some(at(500));
        let seen = s.as_seen(chrono::Duration::zero(), at(200)).unwrap();
        assert_eq!(seen.started_at, None, "later than now: a wrong clock");
        // A stop of that computer's hub, no reset said, with its next try.
        let stopped = Standing {
            hit_at: Some(at(90)),
            hub_stop: Some(HubStop {
                at: at(90),
                again_at: at(105),
            }),
            ..Default::default()
        };
        let seen = stopped
            .as_seen(chrono::Duration::minutes(5), at(100))
            .unwrap();
        assert_eq!(seen.hub_tries_at(at(100)), Some(at(110)));
        // One it passed over, for what was no limit.
        let passed = Standing {
            passed_over: stopped.hub_stop,
            ..Default::default()
        };
        let seen = passed
            .as_seen(chrono::Duration::minutes(5), at(100))
            .unwrap();
        for known in [
            seen.clone(),
            Standing::default().merged(&seen),
            stopped.clone().merged(&seen),
        ] {
            assert_eq!(known.passed_over_until(at(100)), Some(at(110)));
        }
        assert_eq!(seen.full(at(100)), None, "no stop of the plan's");
        assert!(seen.at_limit(at(100)).is_some());
        assert_eq!(seen.at_limit(at(110)), None);
    }

    fn fable_hold(at: DateTime<Utc>, until: DateTime<Utc>) -> ModelHold {
        ModelHold {
            model: "fable".into(),
            window: Some(model_limit::INCLUDED_WINDOW.into()),
            until,
            said: true,
            at,
            over_at: None,
        }
    }

    #[test]
    fn an_account_held_for_one_model_has_room_for_what_is_known_to_run_another() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let opus = RunsOn::starting(Some("opus"));
        let fable = RunsOn::starting(Some("fable"));
        let unknown = RunsOn::default();
        let barred = |s: &Standing, m: i64| s.model_bar(fable, at(m)).is_some();
        let mut s = plan_with(None);
        s.model_holds = vec![fable_hold(at(110), at(5_000))];
        assert_eq!(s.full(at(200)), None, "nobody is moved off it");
        assert_eq!(s.held(at(200)), None, "and its plan has room");
        assert_eq!(s.model_bar(opus, at(200)), None);
        for runs in [fable, unknown] {
            assert!(s.model_bar(runs, at(200)).is_some(), "{runs:?}");
            assert!(s.model_bar(runs, at(5_002)).is_none(), "its reset passed");
        }
        assert_eq!(
            s.held_said(at(200), |u| u.format("%d %b").to_string()),
            Some("held for Fable until 04 Jan".into())
        );
        // An Opus call served, and room in the plan's windows, say nothing of
        // Fable's: the bar stays as long as the model is held.
        let mut served = s.clone();
        served.ok_at = Some(at(150));
        served.read_at = Some(at(151));
        assert!(served.plan_has_room(None));
        assert!(barred(&served, 200));
        assert_eq!(served.held_models(at(200)).len(), 1);
        // A report of room for Fable ends both.
        let room = [model_limit::ModelRoom {
            model: "fable",
            window: model_limit::INCLUDED_WINDOW.into(),
            own: true,
        }];
        assert!(model_limit::end_holds(
            &mut served.model_holds,
            &room,
            at(160)
        ));
        assert!(!barred(&served, 200));
        // A new sign-in ends both.
        s.signed_in_at = Some(at(160));
        assert!(!barred(&s, 200));
        assert!(s.held_models(at(200)).is_empty());
        // So does one of this computer's Claude Code, which leaves the plan's
        // stop, and a refusal from before it that is heard later says nothing.
        let mut own = plan_with(None);
        own.hit_at = Some(at(110));
        own.hit_until = Some(at(5_000));
        own.model_holds = vec![fable_hold(at(110), at(5_000))];
        own.model_holds_from = Some(at(160));
        assert!(!barred(&own, 200));
        assert!(own.held_models(at(200)).is_empty());
        assert!(own.full(at(200)).is_some());
        let late = Standing {
            model_holds: vec![fable_hold(at(159), at(5_000))],
            ..Default::default()
        };
        assert!(!barred(&own.clone().merged(&late), 200));
        let since = Standing {
            model_holds: vec![fable_hold(at(161), at(5_000))],
            ..Default::default()
        };
        assert!(barred(&own.merged(&since), 200));
        // Until a day no provider said: held, and no reset is told.
        let unsaid = Standing {
            model_holds: vec![ModelHold {
                window: None,
                said: false,
                ..fable_hold(at(110), at(5_000))
            }],
            ..Default::default()
        };
        assert_eq!(
            unsaid.held_said(at(200), |u| u.to_string()),
            Some("held for Fable".into())
        );
        // A window with no reset said: the hub tries the model again after
        // 15 minutes, and nothing is moved on for as long as it could last.
        let mut tried = Standing {
            model_holds: vec![ModelHold {
                said: false,
                ..fable_hold(at(110), at(125))
            }],
            ..Default::default()
        };
        assert!(tried.held_models(at(126)).is_empty(), "the hub may call it");
        assert!(barred(&tried, 126));
        let week = 7 * 24 * 60;
        assert!(barred(&tried, 109 + week));
        assert!(!barred(&tried, 112 + week));
        let seen = tried.as_seen(chrono::Duration::zero(), at(126)).unwrap();
        assert_eq!(seen.model_holds, tried.model_holds, "on another computer");
        tried.signed_in_at = Some(at(120));
        assert!(!barred(&tried, 126));
        // Held for the model Desk's own checks run on: not called.
        let probed = Standing {
            model_holds: vec![ModelHold {
                model: PROBE_MODEL.into(),
                ..fable_hold(at(110), at(5_000))
            }],
            ..Default::default()
        };
        assert!(probed.at_limit(at(200)).is_some());
    }

    #[test]
    fn another_computers_model_holds_are_learned_and_what_is_charged_there_never_is() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let five = chrono::Duration::minutes(5);
        let there = Standing {
            model_holds: vec![fable_hold(at(100), at(5_000))],
            extra_usage: Some(ExtraUsageRead {
                state: ExtraUsage::Off,
                at: at(100),
            }),
            ..Default::default()
        };
        let seen = there.as_seen(five, at(110)).unwrap();
        assert_eq!(
            seen.model_holds,
            [fable_hold(at(105), at(5_000))],
            "its time shifted, the server's reset not"
        );
        assert_eq!(seen.extra_usage, None);
        let mut here = Standing::default();
        assert!(here.learn(&seen));
        assert!(!here.learn(&seen), "told again");
        assert_eq!(here.held_models(at(120)).len(), 1);
        here.extra_usage = None;
        here.learn(&there);
        assert_eq!(here.extra_usage, None);
        // Read with room here since: its older copy doesn't bring it back.
        let room = [model_limit::ModelRoom {
            model: "fable",
            window: model_limit::INCLUDED_WINDOW.into(),
            own: true,
        }];
        assert!(model_limit::end_holds(
            &mut here.model_holds,
            &room,
            at(130)
        ));
        here.learn(&seen);
        assert!(here.held_models(at(140)).is_empty());
        let wrong_clock = there.as_seen(five, at(90)).unwrap();
        assert!(wrong_clock.model_holds.is_empty(), "from the future");
        let over = there.as_seen(five, at(5_000)).unwrap();
        assert!(over.model_holds.is_empty(), "its reset passed");
        // This computer's own sign-in, the same account: both are read here.
        let merged = Standing::default().merged(&there);
        assert_eq!(merged.extra_usage(at(110)), ExtraUsage::Off);
        assert_eq!(merged.held_models(at(110)).len(), 1);
    }

    #[test]
    fn extra_usage_is_unknown_when_read_long_ago_or_before_the_last_sign_in() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let mut s = Standing::default();
        assert_eq!(s.extra_usage(at(100)), ExtraUsage::Unknown, "never read");
        for state in [ExtraUsage::On, ExtraUsage::Unknown, ExtraUsage::Off] {
            let when = s
                .extra_usage
                .map_or(at(100), |e| e.at + chrono::Duration::minutes(1));
            assert!(s.read_extra_usage(state, when));
            assert_eq!(s.extra_usage(at(110)), state);
        }
        assert!(!s.read_extra_usage(ExtraUsage::On, at(101)), "an older one");
        assert_eq!(s.extra_usage(at(117)), ExtraUsage::Off);
        assert_eq!(s.extra_usage(at(118)), ExtraUsage::Unknown, "too old");
        s.signed_in_at = Some(at(103));
        assert_eq!(s.extra_usage(at(110)), ExtraUsage::Unknown);
    }

    #[test]
    fn a_session_stopped_on_a_model_moves_by_itself_only_where_nothing_can_be_charged() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let read = |state| Standing {
            extra_usage: Some(ExtraUsageRead { state, at: at(100) }),
            ..plan_with(None)
        };
        let goes = |s: &Standing, m: i64| s.by_itself("fable", at(m));
        let off = read(ExtraUsage::Off);
        assert_eq!(goes(&off, 101), ByItself::Moves);
        assert_eq!(goes(&off, 115), ByItself::Moves);
        assert_eq!(goes(&off, 116), ByItself::Asks, "read too long ago");
        assert_eq!(goes(&read(ExtraUsage::On), 101), ByItself::Asks);
        assert_eq!(goes(&read(ExtraUsage::Unknown), 101), ByItself::Asks);
        assert_eq!(goes(&plan_with(None), 101), ByItself::Asks, "never read");
        // Held for the same model, or at its plan's limit: not at all.
        let mut held = off.clone();
        held.model_holds = vec![fable_hold(at(50), at(5_000))];
        assert_eq!(goes(&held, 101), ByItself::No);
        assert_eq!(held.by_itself("opus", at(101)), ByItself::Moves);
        for state in [ExtraUsage::Off, ExtraUsage::On, ExtraUsage::Unknown] {
            // Stopped since the reading that showed room.
            let mut full = read(state);
            full.hit_at = Some(at(101));
            full.hit_until = Some(at(5_000));
            assert_eq!(goes(&full, 102), ByItself::No, "{state:?}");
            // Read at its limit.
            let mut spent = read(state);
            spent.windows[0].used_percent = 100.0;
            assert_eq!(goes(&spent, 102), ByItself::No, "{state:?}");
            // Stopped before a reading with room in every window: that stop
            // is over, and extra usage alone decides, as with none.
            let mut over = read(state);
            over.hit_at = Some(at(99));
            over.hit_until = Some(at(5_000));
            let moves = match state {
                ExtraUsage::Off => ByItself::Moves,
                ExtraUsage::On | ExtraUsage::Unknown => ByItself::Asks,
            };
            assert_eq!(goes(&over, 101), moves, "{state:?}");
        }
        // Another sign-in's reading says nothing of this one.
        let mut again = off;
        again.signed_in_at = Some(at(101));
        assert_eq!(goes(&again, 102), ByItself::Asks);
    }

    #[test]
    fn a_probes_reports_are_read_together() {
        let out = concat!(
            r#"{"type":"rate_limit_event","rate_limit_info":{"overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false,"unifiedWindows":{"seven_day_opus":{"utilization":0.2}}}}"#,
            "\nnot json\n",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
            "\n",
            r#"{"type":"result","result":"ok"}"#,
        );
        let (report, fields) = claude_probe_report(out);
        assert_eq!(report.extra, Some(ExtraUsage::Off));
        assert_eq!(report.room(Some("haiku"))[0].model, "opus");
        assert!(fields.contains(&"status".to_string()));
        assert!(fields.contains(&"unifiedWindows.seven_day_opus".to_string()));
        assert_eq!(claude_probe_report("nothing").0, ClaudeReport::default());
    }

    #[test]
    fn a_reading_older_than_the_last_start_does_not_fill_the_account_alone() {
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let mut s = plan_with(None);
        s.windows[0].used_percent = 100.0;
        assert!(s.full(at(200)).is_some());
        // A session started since the reading: the reading alone isn't it.
        s.started_at = Some(at(150));
        assert_eq!(s.full(at(200)), None);
        // A later reading that says full again is.
        s.read_at = Some(at(160));
        assert!(s.full(at(200)).is_some());
        // And a stop Claude Code said holds regardless.
        s.read_at = Some(at(100));
        s.hit_at = Some(at(170));
        s.hit_until = Some(at(800));
        assert_eq!(s.full(at(200)), Some(Some(at(800))));
    }

    #[test]
    fn a_full_login_moves_only_to_one_of_its_own_provider_and_first_to_one_with_headroom() {
        use std::collections::HashMap;
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let account = |name: &str, engine, is_default| Account {
            id: Uuid::new_v4(),
            engine,
            name: name.into(),
            is_default,
            created_at: at(0),
        };
        let apple = account("Alex Apple", Engine::Claude, true);
        let codex = account("Alex ChatGPT", Engine::Codex, false);
        let on = HashMap::from([(Some(apple.id), vec![Uuid::new_v4()])]);
        let full = HashMap::from([(Some(apple.id), standing(&[(100.0, Some(900))], 100, None))]);
        let usable: std::collections::HashSet<Uuid> = [apple.id, codex.id].into();
        // Another provider's login is never a move's.
        let n = needs(
            Engine::Claude,
            &[apple.clone(), codex.clone()],
            &full,
            &on,
            &[],
            false,
            true,
            &usable,
            &Default::default(),
            at(200),
        );
        assert!(
            n.iter().all(|n| !matches!(n, AccountNeed::Limit { .. })),
            "{n:?}"
        );
        // Of two of its own with room, the one under the guard, though the
        // other comes first.
        let busy = account("Alex Spare", Engine::Claude, false);
        let gmail = account("Alex Gmail", Engine::Claude, false);
        let usable: std::collections::HashSet<Uuid> = [apple.id, busy.id, gmail.id].into();
        let used = HashMap::from([(Some(busy.id), 92.0), (Some(gmail.id), 30.0)]);
        let n = needs(
            Engine::Claude,
            &[apple.clone(), busy.clone(), gmail.clone()],
            &full,
            &on,
            &[],
            false,
            true,
            &usable,
            &used,
            at(200),
        );
        let [AccountNeed::Limit { to, .. }] = &n[..] else {
            panic!("{n:?}");
        };
        assert_eq!(to.name, "Alex Gmail");
        // One left out of `usable` (turned away) is never moved to.
        let usable: std::collections::HashSet<Uuid> = [apple.id, busy.id].into();
        let n = needs(
            Engine::Claude,
            &[apple, busy, gmail],
            &full,
            &on,
            &[],
            false,
            true,
            &usable,
            &used,
            at(200),
        );
        let [AccountNeed::Limit { to, .. }] = &n[..] else {
            panic!("{n:?}");
        };
        assert_eq!(to.name, "Alex Spare");
    }

    #[test]
    fn a_login_past_its_reset_is_moved_to_and_one_still_full_on_another_window_is_not() {
        use std::collections::HashMap;
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let account = |name: &str, is_default| Account {
            id: Uuid::new_v4(),
            engine: Engine::Claude,
            name: name.into(),
            is_default,
            created_at: at(0),
        };
        let reading = |windows: &[(f64, i64, u32)]| Standing {
            windows: windows
                .iter()
                .map(|(used, reset, minutes)| crate::usage::LimitWindow {
                    used_percent: *used,
                    resets_at: Some(at(*reset)),
                    minutes: *minutes,
                })
                .collect(),
            read_at: Some(at(100)),
            ..Default::default()
        };
        let (work, spare, home) = (
            account("Work", true),
            account("Spare", false),
            account("Home", false),
        );
        let standing = HashMap::from([
            (Some(work.id), reading(&[(100.0, 900, 300)])),
            (
                Some(spare.id),
                reading(&[(100.0, 150, 300), (100.0, 9_000, 10_080)]),
            ),
            (
                Some(home.id),
                reading(&[(100.0, 150, 300), (60.0, 9_000, 10_080)]),
            ),
        ]);
        let now = at(200);
        assert_eq!(standing[&Some(home.id)].full(now), None, "reset since");
        assert_eq!(
            standing[&Some(home.id)].plan_used(now),
            Some(60.0),
            "the reset window counts for nothing"
        );
        assert_eq!(
            standing[&Some(spare.id)].full(now),
            Some(Some(at(9_000))),
            "its weekly window is still full"
        );
        let on = HashMap::from([(Some(work.id), vec![Uuid::new_v4()])]);
        let usable: std::collections::HashSet<Uuid> = [work.id, spare.id, home.id].into();
        let n = needs(
            Engine::Claude,
            &[work, spare, home],
            &standing,
            &on,
            &[],
            false,
            true,
            &usable,
            &Default::default(),
            now,
        );
        let [AccountNeed::Limit { to, .. }] = &n[..] else {
            panic!("{n:?}");
        };
        assert_eq!(to.name, "Home");
    }

    #[test]
    fn the_computers_own_sign_in_whose_check_didnt_answer_is_moved_off_but_never_to() {
        use std::collections::HashMap;
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let gmail = Account {
            id: Uuid::new_v4(),
            engine: Engine::Claude,
            name: "Alex Gmail".into(),
            is_default: true,
            created_at: at(0),
        };
        let usable: std::collections::HashSet<Uuid> = [gmail.id].into();
        let run = |from: Option<Uuid>, own_takes| {
            let on = HashMap::from([(from, vec![Uuid::new_v4()])]);
            let full = HashMap::from([(from, standing(&[(100.0, Some(900))], 100, None))]);
            needs(
                Engine::Claude,
                std::slice::from_ref(&gmail),
                &full,
                &on,
                &[],
                true,
                own_takes,
                &usable,
                &Default::default(),
                at(200),
            )
        };
        // At its limit, what runs on it still moves off, to the login.
        let n = run(None, false);
        let [AccountNeed::Limit { from, to, .. }] = &n[..] else {
            panic!("{n:?}");
        };
        assert_eq!((from.id, to.id), (None, Some(gmail.id)));
        // The login at its limit: never moved to the sign-in that didn't
        // answer, so none has room.
        let n = run(Some(gmail.id), false);
        assert!(
            n.iter().all(|n| !matches!(n, AccountNeed::Limit { .. })),
            "{n:?}"
        );
        assert!(
            n.iter().any(|n| matches!(n, AccountNeed::AllFull { .. })),
            "{n:?}"
        );
        // Once it answers, it is.
        let n = run(Some(gmail.id), true);
        let [AccountNeed::Limit { to, .. }] = &n[..] else {
            panic!("{n:?}");
        };
        assert_eq!(to.id, None);
    }

    #[test]
    fn a_full_account_asks_to_move_its_sessions_to_one_with_room_and_back_once_it_resets() {
        use std::collections::HashMap;
        let at = |m: i64| chrono::DateTime::from_timestamp(m * 60, 0).unwrap();
        let account = |name: &str, is_default| Account {
            id: Uuid::new_v4(),
            engine: Engine::Claude,
            name: name.into(),
            is_default,
            created_at: at(0),
        };
        let (work, personal) = (account("Work", true), account("Personal", false));
        let accounts = vec![personal.clone(), work.clone()];
        let all_usable: std::collections::HashSet<Uuid> = [work.id, personal.id].into();
        let sessions: Vec<Uuid> = (0..7).map(|_| Uuid::new_v4()).collect();
        let on = HashMap::from([(Some(work.id), sessions.clone())]);
        let full = HashMap::from([(Some(work.id), standing(&[(100.0, Some(900))], 100, None))]);
        let n = needs(
            Engine::Claude,
            &accounts,
            &full,
            &on,
            &[],
            false,
            true,
            &all_usable,
            &Default::default(),
            at(200),
        );
        assert_eq!(n.len(), 1);
        let AccountNeed::Limit {
            from,
            to,
            sessions: s,
            resets_at,
            ..
        } = &n[0]
        else {
            panic!("{n:?}");
        };
        assert_eq!(
            (from.name.as_str(), to.name.as_str(), s.len()),
            ("Work", "Personal", 7)
        );
        assert_eq!(*resets_at, Some(at(900)));
        // No sessions on it: nothing to ask.
        assert!(needs(
            Engine::Claude,
            &accounts,
            &full,
            &HashMap::new(),
            &[],
            false,
            true,
            &all_usable,
            &Default::default(),
            at(200)
        )
        .is_empty());
        // Both full: when each resets, and nothing to switch to.
        let both = HashMap::from([
            (Some(work.id), standing(&[(100.0, Some(900))], 100, None)),
            (
                Some(personal.id),
                standing(&[(100.0, Some(1200))], 100, None),
            ),
        ]);
        let n = needs(
            Engine::Claude,
            &accounts,
            &both,
            &on,
            &[],
            false,
            true,
            &all_usable,
            &Default::default(),
            at(200),
        );
        assert!(
            matches!(&n[..], [AccountNeed::AllFull { resets, .. }] if resets.len() == 2),
            "{n:?}"
        );
        // Moved to Personal, and Work has reset: asks to switch back.
        let moved = [MovedOff {
            engine: Engine::Claude,
            from: Some(work.id),
            to: Some(personal.id),
        }];
        let on_personal = HashMap::from([(Some(personal.id), sessions.clone())]);
        let n = needs(
            Engine::Claude,
            &accounts,
            &full,
            &on_personal,
            &moved,
            false,
            true,
            &all_usable,
            &Default::default(),
            at(1000),
        );
        assert!(
            matches!(&n[..], [AccountNeed::Reset { account, .. }] if account.name == "Work"),
            "{n:?}"
        );
        // The CLI's own sign-in counts as a side when it is a plan.
        let own = HashMap::from([(Some(work.id), sessions)]);
        let one = vec![work.clone()];
        assert!(needs(
            Engine::Claude,
            &one,
            &full,
            &own,
            &[],
            false,
            true,
            &all_usable,
            &Default::default(),
            at(200)
        )
        .is_empty());
        let n = needs(
            Engine::Claude,
            &one,
            &full,
            &own,
            &[],
            true,
            true,
            &all_usable,
            &Default::default(),
            at(200),
        );
        assert!(
            matches!(&n[..], [AccountNeed::Limit { to, .. }] if to.id.is_none()),
            "{n:?}"
        );
    }

    /// Run by hand before merging, on a computer with Claude Code and a
    /// `setup-token` token: Claude Code signs in by the token, over the
    /// keychain login. The token is never printed.
    #[tokio::test]
    #[ignore = "needs a real Claude Code and token: DESK_REAL_CLAUDE=<path> DESK_REAL_CLAUDE_TOKEN=<token>"]
    async fn real_claude_code_signs_in_by_an_accounts_token() {
        let (Ok(claude), Ok(token)) = (
            std::env::var("DESK_REAL_CLAUDE"),
            std::env::var("DESK_REAL_CLAUDE_TOKEN"),
        ) else {
            return;
        };
        let out = tokio::process::Command::new(claude)
            .args(["auth", "status", "--json"])
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env(CLAUDE_TOKEN_ENV, token)
            .output()
            .await
            .unwrap();
        claude_token_works(&String::from_utf8_lossy(&out.stdout)).unwrap();
    }

    /// Run by hand: `claude setup-token` shows its sign-in page where
    /// [`setup_said`] finds it. It opens the browser; nothing is signed in
    /// to, as it is ended once the page is read.
    #[tokio::test]
    #[ignore = "needs a real Claude Code and opens the browser: DESK_REAL_CLAUDE=<path>"]
    async fn real_setup_token_shows_its_sign_in_page() {
        let Ok(claude) = std::env::var("DESK_REAL_CLAUDE") else {
            return;
        };
        let env = std::env::vars()
            .filter(|(k, _)| !k.starts_with("CLAUDE"))
            .chain([
                ("TERM".to_string(), "xterm-256color".to_string()),
                (
                    CLAUDE_FULL_LINK.0.to_string(),
                    CLAUDE_FULL_LINK.1.to_string(),
                ),
            ])
            .collect();
        let spec = crate::pty::Spawn {
            program: claude.into(),
            args: vec!["setup-token".into()],
            cwd: std::env::temp_dir(),
            env,
        };
        let (pty, _exit) = crate::pty::Pty::spawn(&spec, 1000, 40, 200).unwrap();
        let mut said = SetupSaid::default();
        for _ in 0..600 {
            said = setup_said(&pty.text());
            if said.url.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        pty.kill();
        assert!(said.url.is_some(), "no sign-in page on:\n{}", pty.text());
    }
}

impl crate::store::DeskStore {
    /// Every account, oldest first.
    pub async fn accounts(&self) -> Result<Vec<Account>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT id, engine, name, is_default, created_at FROM engine_accounts \
                 ORDER BY created_at, name",
                &[],
            )
            .await?;
        rows.iter()
            .map(|row| {
                Ok(Account {
                    id: row.try_get("id")?,
                    engine: Engine::parse(row.try_get("engine")?)?,
                    name: row.try_get("name")?,
                    is_default: row.try_get("is_default")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect()
    }

    /// Saves `a`; as the default, the engine's other accounts stop being it.
    pub async fn put_account(&self, a: &Account) -> Result<()> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        if a.is_default {
            tx.execute(
                "UPDATE engine_accounts SET is_default = FALSE WHERE engine = $1 AND id <> $2",
                &[&a.engine.as_str(), &a.id],
            )
            .await?;
        }
        tx.execute(
            "INSERT INTO engine_accounts (id, engine, name, is_default, created_at) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (id) DO UPDATE SET name = $3, is_default = $4",
            &[
                &a.id,
                &a.engine.as_str(),
                &a.name,
                &a.is_default,
                &a.created_at,
            ],
        )
        .await?;
        tx.commit().await.context("saving an engine account")
    }

    /// Removes an account; the sessions on it move to `to` (the default, or
    /// none: the CLI's own sign-in) for their next start.
    pub async fn delete_account(&self, id: Uuid, to: Option<Uuid>) -> Result<()> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.execute(
            "UPDATE sessions SET account = $2 WHERE account = $1",
            &[&id, &to],
        )
        .await?;
        tx.execute("DELETE FROM engine_accounts WHERE id = $1", &[&id])
            .await?;
        tx.commit().await.context("removing an engine account")
    }
}

impl crate::store::DeskStore {
    /// Which identity each account is known as.
    pub async fn account_links(
        &self,
    ) -> Result<std::collections::HashMap<Uuid, crate::identity::Link>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT account, identity, email, linked_by, linked_at FROM engine_account_identities",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let by = crate::identity::LinkedBy::parse(row.get("linked_by"))?;
                Some((
                    row.get("account"),
                    crate::identity::Link {
                        identity: crate::identity::Identity {
                            key: row.get("identity"),
                            email: row.get("email"),
                        },
                        by,
                        at: row.get("linked_at"),
                    },
                ))
            })
            .collect())
    }

    /// Keeps `account` known as `link`, or (none) as no identity.
    ///
    /// One account per identity, decided here and not by the order writes
    /// arrive in (some are queued in the background): the person's link
    /// takes its identity over from any other account, in one transaction;
    /// one made by usage never takes it from another account, nor
    /// replaces the person's own link on this one.
    pub async fn put_account_link(
        &self,
        account: Uuid,
        link: Option<&crate::identity::Link>,
    ) -> Result<()> {
        let mut client = self.pool().get().await?;
        let Some(l) = link else {
            client
                .execute(
                    "DELETE FROM engine_account_identities WHERE account = $1",
                    &[&account],
                )
                .await
                .context("forgetting an account's identity")?;
            return Ok(());
        };
        let manual = l.by == crate::identity::LinkedBy::Manual;
        let tx = client
            .transaction()
            .await
            .context("keeping an account's identity")?;
        // Writes of one identity go one at a time.
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext($1))",
            &[&l.identity.key],
        )
        .await
        .context("keeping an account's identity")?;
        if manual {
            tx.execute(
                "DELETE FROM engine_account_identities WHERE identity = $1 AND account <> $2",
                &[&l.identity.key, &account],
            )
            .await
            .context("keeping an account's identity")?;
        } else {
            let held = tx
                .query_opt(
                    "SELECT 1 FROM engine_account_identities WHERE identity = $1 AND account <> $2",
                    &[&l.identity.key, &account],
                )
                .await
                .context("keeping an account's identity")?;
            if held.is_some() {
                return Ok(());
            }
        }
        let guard = if manual {
            ""
        } else {
            " WHERE engine_account_identities.linked_by <> 'manual'"
        };
        tx.execute(
            &format!(
                "INSERT INTO engine_account_identities (account, identity, email, linked_by, linked_at) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (account) DO UPDATE SET identity = $2, email = $3, linked_by = $4, linked_at = $5{guard}"
            ),
            &[&account, &l.identity.key, &l.identity.email, &l.by.as_str(), &l.at],
        )
        .await
        .context("keeping an account's identity")?;
        tx.commit().await.context("keeping an account's identity")?;
        Ok(())
    }
}

/// Where signing in to a new account through the engine's own command is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum SignInState {
    Starting,
    /// The sign-in page is open in the browser (or `url` is to be).
    Open {
        url: Option<String>,
    },
    /// The browser showed a code instead of coming back: it is to be typed.
    Code {
        url: Option<String>,
    },
    /// The account's token was read and is being checked.
    Checking,
    Done {
        account: Uuid,
    },
    Failed {
        why: String,
    },
}

impl SignInState {
    pub fn is_over(&self) -> bool {
        matches!(self, SignInState::Done { .. } | SignInState::Failed { .. })
    }
}

/// A sign-in as Desk shows it: never the screen it is read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignInView {
    pub id: Uuid,
    pub engine: Engine,
    pub name: String,
    #[serde(flatten)]
    pub state: SignInState,
    /// For a sign-in made from another computer: the page that comes back
    /// by itself, once `claude setup-token` has made it. Never announced or
    /// listed: only `GET /api/desk/accounts/sign-ins/{id}/direct` gives it,
    /// to the Desk that forwards its port.
    #[serde(skip)]
    pub direct: Option<Direct>,
    /// Whether [`SignInView::direct`] can be asked for now.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub direct_ready: bool,
}

/// The sign-in page `claude setup-token` would open in a browser on the
/// hub's computer: approved, it comes back to `http://localhost:{port}/callback`,
/// where the CLI listens, and the sign-in finishes with no code to type.
/// From another computer, its browser reaches that port only through a
/// forward to it (Desk's, for the length of the sign-in).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Direct {
    pub url: String,
    pub port: u16,
}

/// The lowest port a sign-in's page may come back to: never a system one.
const LOWEST_CALLBACK_PORT: u16 = 1024;

/// `said` as a page that comes back by itself: one line, a sign-in page on
/// Claude's own hosts, and one `redirect_uri` that is exactly
/// `http://localhost:{port}/callback` on an unprivileged port.
pub fn direct_sign_in(said: &str) -> Option<Direct> {
    let page = page_on(said.trim(), CLAUDE_PAGES)?;
    let mut redirects = page.query_pairs().filter(|(k, _)| k == "redirect_uri");
    let (_, redirect) = redirects.next()?;
    if redirects.next().is_some() {
        return None;
    }
    let back = url::Url::parse(&redirect).ok()?;
    let port = back.port()?;
    let exact = back.scheme() == "http"
        && back.host() == Some(url::Host::Domain("localhost"))
        && back.path() == "/callback"
        && back.query().is_none()
        && back.fragment().is_none()
        && back.username().is_empty()
        && back.password().is_none()
        && redirect == format!("http://localhost:{port}/callback");
    (exact && port >= LOWEST_CALLBACK_PORT).then(|| Direct {
        url: page.to_string(),
        port,
    })
}
