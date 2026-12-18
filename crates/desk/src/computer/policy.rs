//! What an agent may do on this computer: one pure function, [`verdict`],
//! that both callers use. The local hub's dispatch gate calls it for its
//! own agents; Desk's backend calls it for a remote agent's `computer.*`.
//!
//! The rules, checked in order:
//! 1. Access is stopped: refuse.
//! 2. A path is in the withheld set: refuse.
//! 3. The call is outside the agent's level: refuse, in a plain sentence
//!    naming the level and Settings.
//! 4. A connector that is off, or read only and given a write: refuse.
//! 5. The call is on the always-asks list (it can't be undone, can't be
//!    read as simple commands, sends to people or changes the books): ask,
//!    offering Allow once and Deny. An agent at Full access that asks never
//!    skips this.
//! 6. Anything at Full access; a read, a change inside the own folder, or a
//!    contained command at a lower level: run.
//! 7. A grant or a session allowance covers it: run.
//! 8. The agent works on its own: the check reviews it (not reached while
//!    Full access runs everything past rule 5; kept for AC11).
//! 9. Otherwise: ask, offering Allow once, for this session, always in the
//!    folder, and Deny.
//! 10. What the person lets it do on its own may turn that ask into a run
//!     ([`super::on_its_own::lift`]).
//!
//! A call with no effect here (`memory.*`, `web.*`, …) runs before any of
//! them. The kill switch stops what touches this computer, not connectors.
//!
//! Paths are canonical by the time they reach here: the caller resolves
//! them, finds the folder a grant would cover, and drops grants that have
//! expired. Nothing here reads the clock, and the filesystem only to tell
//! whether a write outside the own folder would replace a file there.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workforce_core::computer::{
    Ability, Access, Always, Asking, Books, By, Choice, ComputerAccess, Effect, Refusal, Refused,
    Verdict, Why,
};

use super::asks::{self, Asks, Place};
use super::boss::fold;

/// What a namespace's tools touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespace {
    /// Files, commands and sessions on this computer.
    Computer,
    /// A connected service, through its adapter.
    Connector,
}

/// Every namespace whose tools the verdict decides. Every other namespace
/// (`memory`, `web`, `artifact`, `messaging`, `knowledge`, …) touches
/// nothing here and never asks.
pub const NAMESPACES: &[(&str, Namespace)] = &[
    ("filesystem", Namespace::Computer),
    ("code", Namespace::Computer),
    ("exec", Namespace::Computer),
    ("desk", Namespace::Computer),
    ("coding", Namespace::Computer),
    ("claude_code", Namespace::Computer),
    ("wasm_skill", Namespace::Computer),
    ("attachments", Namespace::Computer),
    // Every built-in adapter's `tool_prefix`.
    ("github", Namespace::Connector),
    ("google", Namespace::Connector),
    ("linear", Namespace::Connector),
    ("jira", Namespace::Connector),
    ("datadog", Namespace::Connector),
    ("cloudflare", Namespace::Connector),
    ("grafana", Namespace::Connector),
    ("bank", Namespace::Connector),
    ("metabase", Namespace::Connector),
    ("xero", Namespace::Connector),
    ("spotify", Namespace::Connector),
    ("freeagent", Namespace::Connector),
    ("postmark", Namespace::Connector),
    ("sendgrid", Namespace::Connector),
    ("hubspot", Namespace::Connector),
    ("notion", Namespace::Connector),
    ("browser", Namespace::Connector),
    ("obscura", Namespace::Connector),
    ("email", Namespace::Connector),
    ("slack", Namespace::Connector),
    // An agent setting a connection up itself (`connections.*`): keeping a
    // key it made, turning a connection on.
    ("connections", Namespace::Connector),
];

/// The namespace `tool` (`filesystem.read`) is in, if the verdict decides it.
pub fn namespace(tool: &str) -> Option<Namespace> {
    let prefix = tool.split_once('.').map_or(tool, |(p, _)| p);
    NAMESPACES
        .iter()
        .find(|(name, _)| *name == prefix)
        .map(|(_, ns)| *ns)
}

/// Why a connector tool's write is on the always-asks list, if it is: it
/// sends to other people, or it changes the person's books.
pub fn always_asks(tool: &str) -> Option<Why> {
    let books = || {
        let (connector, _) = tool.split_once('.')?;
        Books::of(connector).filter(|_| !workforce_common::connector_binding::is_read(tool))
    };
    sends_to_people(tool)
        .then_some(Why::SendsToPeople)
        .or_else(|| books().map(Why::ChangesTheBooks))
}

/// Whether a connector tool sends to other people.
fn sends_to_people(tool: &str) -> bool {
    match tool.split_once('.') {
        Some(("slack", name)) => {
            name.contains("post") || name == "send" || name.starts_with("send_")
        }
        Some(("email", name)) => matches!(name, "send" | "forward"),
        // `google.gmail.send`, `google.gmail.draft_send`, `google.chat.dm_send`.
        Some(("google", name)) => name
            .rsplit('.')
            .next()
            .is_some_and(|n| n == "send" || n.ends_with("_send") || n == "forward"),
        Some(("postmark" | "sendgrid", name)) => name.starts_with("email_send"),
        _ => false,
    }
}

/// An agent's `[skills]` binding, where it has one: only `enabled`
/// connectors reach it, and `read_only` ones take no writes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Connectors {
    pub enabled: Vec<String>,
    pub read_only: Vec<String>,
}

/// Where the agent stands in a browser (`browser.*`): reading is free at
/// every level; what changes a page asks first below unbound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Browsing {
    /// Changing a page asks first, unless a session allowance for the site
    /// or Full access that never asks covers it. Every agent but an
    /// overseer, and an overseer at Act or Act fully short of unbound.
    #[default]
    Asks,
    /// An overseer at Watch or Suggest: it only suggests what to do on a
    /// page, so changing one is refused.
    Suggests,
    /// An unbound overseer (Act fully, anywhere, every switch on): it acts
    /// on pages freely, recorded, until a page it reads turns hostile.
    Unbound,
}

/// The agent's browser, as the gate found it for this call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Browser {
    pub browsing: Browsing,
    /// A page its browser read scanned as hostile: it is back to asking,
    /// once each time, whatever its standing or allowances.
    pub hostile: bool,
}

/// Whether `connector` is what a browser call is kept under: a site in the
/// person's Chrome (`chrome:<origin>`, `chrome-visit:<origin>`), or
/// `chrome` itself.
pub fn is_browser_key(connector: &str) -> bool {
    connector == "chrome"
        || connector
            .strip_prefix("chrome")
            .is_some_and(|rest| rest.starts_with(':') || rest.starts_with("-visit:"))
}

/// The site a browser key names (`chrome-visit:https://x` → `https://x`);
/// `None` for `chrome` itself, or anything else.
pub fn browser_origin(connector: &str) -> Option<&str> {
    connector
        .strip_prefix("chrome:")
        .or_else(|| connector.strip_prefix("chrome-visit:"))
        .filter(|o| !o.is_empty())
}

/// What a browser call is kept under: the site it acts on in the person's
/// Chrome (`chrome:https://shop.example`), so "Allow for this session"
/// holds for that site alone; a page with no origin of its own (blank) is
/// `chrome`, which no site's allowance covers.
pub fn browser_site(origin: Option<&str>) -> String {
    match origin.filter(|o| !o.is_empty()) {
        Some(o) => format!("chrome:{o}"),
        None => "chrome".to_string(),
    }
}

/// Everything the verdict knows about the agent.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentPolicy {
    /// `local`, or the remote workspace a `computer.*` call came from.
    pub hub: String,
    pub agent: String,
    /// What the person calls it ("Allan").
    pub name: String,
    pub access: ComputerAccess,
    /// Its workspace and project work trees, canonical.
    pub own: Vec<PathBuf>,
    /// The folders the person gave it to work in (`[computer] works_in`),
    /// canonical: inside its folder for reading and changing at every level,
    /// and for commands and sessions where its level runs them; a delete or
    /// a command that can't be undone there still asks, and nothing Desk
    /// withholds is carved out for them.
    pub works_in: Vec<PathBuf>,
    /// What no agent reaches at any level: Desk's data (other agents'
    /// folders and their config files with it), the keychains. The own
    /// folder is carved out of it: it may lie inside Desk's data.
    pub withheld: Vec<PathBuf>,
    /// Its own config files and folders, inside its own folder: never
    /// changed at any level. Reading them stays open, as before.
    pub config: Vec<PathBuf>,
    /// Scratch space (`/tmp`, `$TMPDIR`), canonical: deleting in it is like
    /// deleting in the own folder.
    pub scratch: Vec<PathBuf>,
    pub home: PathBuf,
    /// Whether this computer can contain a command to the level (AC5).
    pub contained: bool,
    /// `None` keeps today's behaviour: every connector is on.
    pub connectors: Option<Connectors>,
    /// Its browser: how far it acts on pages.
    pub browser: Browser,
    /// What the person lets it do on its own: levels and overrides, read
    /// with its grants.
    pub on_its_own: super::on_its_own::OnItsOwn,
    /// Whether this computer has a Trash a command's delete may go to
    /// instead ([`has_trash`]).
    pub trash: bool,
}

/// Whether the computer whose home is `home` has a Trash: macOS and
/// Windows always; elsewhere where the desktop keeps one.
pub fn has_trash(home: &Path) -> bool {
    cfg!(any(target_os = "macos", target_os = "windows"))
        || std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("Trash")
            .is_dir()
}

/// The job or workflow run a call is made in, for a grant held by one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOf {
    pub kind: String,
    pub id: String,
}

/// One call, as the gate computed it.
#[derive(Debug, Clone, PartialEq)]
pub struct CallFacts {
    pub tool: String,
    pub effect: Effect,
    /// Whose turn it is.
    pub person: Option<String>,
    pub session_id: Option<String>,
    pub run: Option<RunOf>,
    /// The folder an "always" answer would cover: the git work tree holding
    /// the target, or its parent; `None` when the caller found none.
    pub folder: Option<PathBuf>,
    /// Whether the turn is one the person or the agent's own jobs started,
    /// the only ones its levels apply to.
    pub own_work: bool,
    /// Whether the turn's agent acts on its own (`[sentinel] asks =
    /// "dangerous"`): on its own work, every kind is on its own anywhere,
    /// and only what [`Why::kept_on_its_own`] names still asks.
    pub acts_on_its_own: bool,
}

/// A standing grant, or a session allowance when `session_id` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: Uuid,
    pub hub: String,
    pub agent: String,
    pub person: String,
    pub ability: Ability,
    pub folder: Option<PathBuf>,
    pub connector: Option<String>,
    pub session_id: Option<String>,
    pub run: Option<RunOf>,
}

/// One thing a call changes, for the grant that would cover it.
enum Change<'a> {
    Path(Ability, &'a Path),
    Connector(&'a str),
    /// Nothing a grant can name.
    Unnamed,
}

/// What a write or a move's destination replaces outside the own folder,
/// the folders it works in and scratch: files there already. `None` when it
/// replaces none.
fn replaced(p: &AgentPolicy, effect: &Effect, paths: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let targets: Vec<&PathBuf> = match effect {
        Effect::Write { .. } => paths.iter().collect(),
        Effect::Move { to, .. } => vec![to],
        _ => return None,
    };
    let over: Vec<PathBuf> = targets
        .into_iter()
        .filter(|t| !p.overwritable(t) && std::fs::symlink_metadata(t).is_ok())
        .cloned()
        .collect();
    (!over.is_empty()).then_some(over)
}

fn refuse(rule: Refused, sentence: String) -> Verdict {
    Verdict::Refuse {
        refusal: Refusal { rule, sentence },
    }
}

fn ask(choices: Vec<Choice>, why: Why) -> Verdict {
    Verdict::Ask { choices, why }
}

/// `path` as the person reads it: under their home, with `~`.
pub fn shown(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Whether `path` lies under `root`, compared as a case-insensitive disk
/// (APFS) compares names ([`fold`]).
pub(super) fn under(path: &Path, root: &Path) -> bool {
    fold(path).starts_with(fold(root))
}

impl AgentPolicy {
    /// Inside its own folder: its workspace and work trees.
    fn in_own(&self, path: &Path) -> bool {
        self.own.iter().any(|root| under(path, root))
    }

    /// Inside its own folder or a folder it works in: where it reads,
    /// changes and runs at every level.
    pub(super) fn inside(&self, path: &Path) -> bool {
        self.in_own(path) || self.works_in.iter().any(|root| under(path, root))
    }

    /// Inside scratch space; never a scratch root itself.
    fn in_scratch(&self, path: &Path) -> bool {
        self.scratch
            .iter()
            .any(|t| under(path, t) && fold(path) != fold(t))
    }

    /// Inside the own folder or scratch space, for a delete. A folder it
    /// works in is the person's own work: deleting there asks.
    fn deletable(&self, path: &Path) -> bool {
        self.in_own(path) || self.in_scratch(path)
    }

    /// Where writing over a file loses nothing the person keeps elsewhere:
    /// its own folder, a folder it works in (a change there is its work),
    /// scratch.
    fn overwritable(&self, path: &Path) -> bool {
        self.inside(path) || self.in_scratch(path)
    }

    /// Whether `path`, outside its own folder, is what the person keeps in
    /// their home: keys, sign-ins, what starts with a shell or a login.
    pub(super) fn kept(&self, path: &Path) -> bool {
        !self.in_own(path) && workforce_core::home_secrets::kept_in_home(path, &self.home)
    }

    /// Whether `path` is kept from the agent; `change` when the call would
    /// change it. Only its own folder is carved out of the withheld set.
    fn withheld(&self, path: &Path, change: bool) -> bool {
        (change && self.config.iter().any(|c| under(path, c)))
            || (self.withheld.iter().any(|w| under(path, w)) && !self.in_own(path))
    }

    pub(super) fn shown(&self, path: &Path) -> String {
        shown(path, &self.home)
    }

    fn level(&self) -> &'static str {
        self.access.access.label()
    }

    fn connector(&self, id: &str) -> (bool, bool) {
        match &self.connectors {
            None => (true, false),
            // Xero isn't bound by connection: no `[skills]` turns it off.
            Some(_) if Books::of(id) == Some(Books::Xero) => (true, false),
            Some(c) => (
                c.enabled.iter().any(|e| e == id),
                c.read_only.iter().any(|e| e == id),
            ),
        }
    }

    /// Whether `folder` may be offered as an "always" scope: never home, the
    /// root, a volume root, or anything above home.
    pub(super) fn offerable(&self, folder: &Path) -> bool {
        let depth = folder
            .components()
            .filter(|c| matches!(c, std::path::Component::Normal(_)))
            .count();
        let volume_root = folder.starts_with("/Volumes") && depth <= 2;
        depth > 0 && !volume_root && !self.home.starts_with(folder) && !self.withheld(folder, true)
    }
}

/// Every path a call names, for the withheld check.
pub(super) fn paths(effect: &Effect) -> Vec<&Path> {
    match effect {
        Effect::Read { paths }
        | Effect::Write { paths }
        | Effect::Delete { paths }
        | Effect::Trash { paths } => paths.iter().map(PathBuf::as_path).collect(),
        Effect::Move { from, to } => from
            .iter()
            .map(PathBuf::as_path)
            .chain([to.as_path()])
            .collect(),
        Effect::Exec { cwd, .. } | Effect::Session { cwd } => {
            cwd.iter().map(PathBuf::as_path).collect()
        }
        Effect::None | Effect::Connector { .. } | Effect::Unknown => vec![],
    }
}

/// What a call changes, each as a grant would name it; empty for a read.
fn changes(effect: &Effect) -> Vec<Change<'_>> {
    fn each(ability: Ability, paths: &[PathBuf]) -> Vec<Change<'_>> {
        paths
            .iter()
            .map(|p| Change::Path(ability, p.as_path()))
            .collect()
    }
    match effect {
        Effect::Write { paths } => each(Ability::Write, paths),
        Effect::Delete { paths } | Effect::Trash { paths } => each(Ability::Delete, paths),
        Effect::Move { from, to } => {
            let mut out = each(Ability::Delete, from);
            out.push(Change::Path(Ability::Write, to));
            out
        }
        Effect::Exec { cwd, .. } => vec![cwd
            .as_deref()
            .map_or(Change::Unnamed, |c| Change::Path(Ability::Run, c))],
        Effect::Session { cwd } => vec![cwd
            .as_deref()
            .map_or(Change::Unnamed, |c| Change::Path(Ability::Session, c))],
        Effect::Connector {
            connector,
            write: true,
        } => vec![Change::Connector(connector)],
        Effect::Unknown => vec![Change::Unnamed],
        Effect::None | Effect::Read { .. } | Effect::Connector { write: false, .. } => vec![],
    }
}

/// What lets this call run without asking, if anything: a standing grant
/// first, then a session allowance. Every change must be covered.
fn granted(p: &AgentPolicy, grants: &[Grant], call: &CallFacts) -> Option<By> {
    let changes = changes(&call.effect);
    if changes.is_empty() {
        return None;
    }
    let applies = |g: &&Grant| {
        g.hub == p.hub
            && g.agent == p.agent
            && call.person.as_deref() == Some(g.person.as_str())
            && g.run
                .as_ref()
                .is_none_or(|run| call.run.as_ref() == Some(run))
            && g.session_id
                .as_ref()
                .is_none_or(|s| call.session_id.as_ref() == Some(s))
    };
    let covers = |g: &Grant, change: &Change<'_>| match change {
        Change::Path(ability, path) => {
            g.ability == *ability && g.folder.as_deref().is_some_and(|f| path.starts_with(f))
        }
        Change::Connector(id) => {
            g.ability == Ability::ConnectorWrite && g.connector.as_deref() == Some(*id)
        }
        Change::Unnamed => false,
    };
    let mut by: Option<By> = None;
    for change in &changes {
        // A file change inside the own folder needs no grant (rule 6).
        if let Change::Path(Ability::Write | Ability::Delete, path) = change {
            if p.inside(path) && !p.access.ask_in_own_folder {
                continue;
            }
        }
        let mut found = grants.iter().filter(applies).filter(|g| covers(g, change));
        let standing = found.clone().find(|g| g.session_id.is_none());
        let pick = standing.or_else(|| found.next())?;
        let this = if pick.session_id.is_some() {
            By::Session(pick.id)
        } else {
            By::Grant(pick.id)
        };
        // A session allowance anywhere makes the whole call the session's.
        by = Some(match (by, this) {
            (Some(By::Session(id)), _) => By::Session(id),
            (_, this) => this,
        });
    }
    by
}

/// A delete of `targets`, outside the own folder: a standing grant to
/// delete in a folder holding every one lets it run; otherwise it asks,
/// offering "always allow deleting" in the call's folder where that holds
/// them all and may be offered. Never a session's allowance.
fn deleting(p: &AgentPolicy, grants: &[Grant], call: &CallFacts, targets: &[PathBuf]) -> Verdict {
    let applies = |g: &&Grant| {
        g.hub == p.hub
            && g.agent == p.agent
            && g.session_id.is_none()
            && g.ability == Ability::Delete
            && call.person.as_deref() == Some(g.person.as_str())
            && g.run
                .as_ref()
                .is_none_or(|run| call.run.as_ref() == Some(run))
    };
    if !targets.is_empty() {
        if let Some(g) = grants.iter().filter(applies).find(|g| {
            g.folder
                .as_deref()
                .is_some_and(|f| targets.iter().all(|t| t.starts_with(f)))
        }) {
            return Verdict::Run {
                by: By::Grant(g.id),
            };
        }
    }
    let mut choices = vec![Choice::AllowOnce];
    if let Some(folder) = call.folder.as_ref().filter(|f| {
        !targets.is_empty() && targets.iter().all(|t| t.starts_with(f)) && p.offerable(f)
    }) {
        choices.push(Choice::Always(Always::Folder(folder.clone())));
    }
    choices.push(Choice::Deny);
    ask(choices, Why::CantBeUndone)
}

/// A move of `targets` to the Trash, outside the own folder: a standing
/// grant to delete in a folder holding every one lets it run, as it would a
/// delete; otherwise it asks, Allow once or Deny.
fn trashing(p: &AgentPolicy, grants: &[Grant], call: &CallFacts, targets: &[PathBuf]) -> Verdict {
    match deleting(p, grants, call, targets) {
        run @ Verdict::Run { .. } => run,
        _ => ask(vec![Choice::AllowOnce, Choice::Deny], Why::ToTrash),
    }
}

/// What happens to `call`, given the kill switch, the agent's live grants
/// and what it does on its own. See the module for the rules.
pub fn verdict(p: &AgentPolicy, stopped: bool, grants: &[Grant], call: &CallFacts) -> Verdict {
    super::on_its_own::lift(p, call, asked(p, stopped, grants, call))
}

/// [`verdict`] before what the agent does on its own: rules 1 to 9.
fn asked(p: &AgentPolicy, stopped: bool, grants: &[Grant], call: &CallFacts) -> Verdict {
    let name = &p.name;
    let settings = "Settings → This computer";
    let access = p.access.access;
    let lower = access != Access::Full;

    // A call that touches nothing here.
    if call.effect == Effect::None {
        return Verdict::Run { by: By::Rule };
    }
    // A browser: its own rules, by where the agent stands.
    // (A browser opening a file reads it: the rules below decide that.)
    if call.tool.starts_with("browser.") && matches!(call.effect, Effect::Connector { .. }) {
        return browsing(p, grants, call);
    }
    // Widening what an agent's connections reach: setting one up, turning
    // one on, its own `[skills]` letting it reach more.
    if matches!(&call.effect, Effect::Connector { connector, .. }
        if connector == "connections" || connector.starts_with("connections:"))
    {
        return setting_up(p, call);
    }
    let connector = match &call.effect {
        Effect::Connector { connector, write } => Some((connector.as_str(), *write)),
        _ => None,
    };

    // 1. The kill switch.
    if stopped && connector.is_none() {
        return refuse(
            Refused::Stopped,
            format!(
                "Access to this computer is stopped, so nothing was read, changed or run. Allow it again in {settings}."
            ),
        );
    }

    // 2. The withheld set.
    let change = matches!(
        call.effect,
        Effect::Write { .. } | Effect::Delete { .. } | Effect::Trash { .. } | Effect::Move { .. }
    );
    if let Some(path) = paths(&call.effect)
        .into_iter()
        .find(|p_| p.withheld(p_, change))
    {
        return refuse(
            Refused::Withheld,
            format!(
                "{name} can't use {}: Desk keeps it from every agent.",
                p.shown(path)
            ),
        );
    }

    // 3. The level.
    let outside_level = |what: &str, path: Option<&Path>| {
        let target = path.map_or_else(String::new, |path| format!(" {}", p.shown(path)));
        refuse(
            Refused::OutsideLevel,
            format!(
                "{name} can only {what} its own folder at {}. To let it{}, change its access in {settings}.",
                p.level(),
                match what {
                    "read" => format!(" read{target}"),
                    _ => format!(" change{target}"),
                }
            ),
        )
    };
    match &call.effect {
        Effect::Read { paths } if access == Access::OwnFolder => {
            if let Some(path) = paths.iter().find(|path| !p.inside(path)) {
                return outside_level("read", Some(path));
            }
        }
        Effect::Write { .. }
        | Effect::Delete { .. }
        | Effect::Trash { .. }
        | Effect::Move { .. }
            if lower =>
        {
            if let Some(path) = paths(&call.effect).into_iter().find(|path| !p.inside(path)) {
                return outside_level("change", Some(path));
            }
        }
        Effect::Unknown if lower => {
            return refuse(
                Refused::OutsideLevel,
                format!(
                    "{name} can only change its own folder at {}, and this tool can't say what it changes. To let it, change its access in {settings}.",
                    p.level()
                ),
            );
        }
        Effect::Exec { cwd, .. } | Effect::Session { cwd } if lower => {
            let what = if matches!(call.effect, Effect::Exec { .. }) {
                "run commands"
            } else {
                "start sessions"
            };
            if !p.contained {
                return refuse(
                    Refused::OutsideLevel,
                    format!(
                        "{name} can't {what} at {} on this computer. Choose Full access in {settings} to let it.",
                        p.level()
                    ),
                );
            }
            let must_be_inside =
                access == Access::OwnFolder || matches!(call.effect, Effect::Session { .. });
            if must_be_inside && !cwd.as_deref().is_some_and(|c| p.inside(c)) {
                return refuse(
                    Refused::OutsideLevel,
                    format!(
                        "{name} can only {what} in its own folder at {}. To let it go further, change its access in {settings}.",
                        p.level()
                    ),
                );
            }
        }
        _ => {}
    }

    // 4. The connector's own switch.
    if let Some((id, write)) = connector {
        let (enabled, read_only) = p.connector(id);
        if !enabled {
            return refuse(
                Refused::ConnectorOff,
                format!("{id} is off for {name}. Turn it on in {name}'s Connectors."),
            );
        }
        if write && read_only {
            return refuse(
                Refused::ConnectorReadOnly,
                format!("{name} can only read {id}. To let it make changes, allow writes in {name}'s Connectors."),
            );
        }
    }

    // 5. The always-asks list, unless the agent at Full access asks never.
    let once = || vec![Choice::AllowOnce, Choice::Deny];
    let never = access == Access::Full && p.access.asks == Asking::Never;
    match &call.effect {
        _ if never => {}
        effect
            if matches!(
                effect,
                Effect::Write { .. }
                    | Effect::Delete { .. }
                    | Effect::Trash { .. }
                    | Effect::Move { .. }
            ) && paths(effect).into_iter().any(|path| p.kept(path)) =>
        {
            return ask(once(), Why::System);
        }
        Effect::Delete { paths } | Effect::Move { from: paths, .. }
            if paths.iter().any(|path| !p.deletable(path)) =>
        {
            let outside: Vec<PathBuf> = paths.iter().filter(|x| !p.deletable(x)).cloned().collect();
            return deleting(p, grants, call, &outside);
        }
        Effect::Trash { paths } if paths.iter().any(|path| !p.deletable(path)) => {
            let outside: Vec<PathBuf> = paths.iter().filter(|x| !p.deletable(x)).cloned().collect();
            return trashing(p, grants, call, &outside);
        }
        // Writing over a file outside the folder loses what was there; a
        // new file there loses nothing.
        Effect::Write { paths } | Effect::Move { to: _, from: paths }
            if replaced(p, &call.effect, paths).is_some() =>
        {
            let over = replaced(p, &call.effect, paths).unwrap_or_default();
            return deleting(p, grants, call, &over);
        }
        Effect::Exec { command, cwd } => {
            let place = Place::new(cwd.clone(), &p.own, &p.scratch, &p.home);
            if let Some(found) = asks::always_asks(command, &place) {
                return match found {
                    Asks::System => ask(once(), Why::System),
                    Asks::Unclear => ask(once(), Why::Unclear),
                    Asks::ForGood => ask(once(), Why::ForGood),
                    other => match other.replaced() {
                        Some(targets) => deleting(p, grants, call, &targets),
                        None => ask(once(), Why::CantBeUndone),
                    },
                };
            }
        }
        Effect::Connector { write: true, .. } => {
            if let Some(why) = always_asks(&call.tool) {
                return ask(once(), why);
            }
        }
        _ => {}
    }

    // 6. What the level allows as it is.
    // A change that names no path is not known to be inside.
    let inside = || {
        let paths = paths(&call.effect);
        !paths.is_empty() && paths.iter().all(|path| p.inside(path))
    };
    let changes_inside = || inside() && !p.access.ask_in_own_folder;
    let runs = match &call.effect {
        // Full access: whatever passed the always-asks list runs.
        _ if access == Access::Full => true,
        Effect::Read { .. } | Effect::Connector { write: false, .. } => true,
        Effect::Write { .. }
        | Effect::Delete { .. }
        | Effect::Trash { .. }
        | Effect::Move { .. } => changes_inside(),
        // Contained to the level (checked in 3).
        Effect::Exec { .. } | Effect::Session { .. } => lower,
        _ => false,
    };
    if runs {
        return Verdict::Run { by: By::Rule };
    }

    // 7. A grant or a session allowance.
    if let Some(by) = granted(p, grants, call) {
        return Verdict::Run { by };
    }

    // 8. Working on its own.
    if p.access.autonomous && access == Access::Full {
        return Verdict::Review;
    }

    // 9. Ask.
    let why = match &call.effect {
        Effect::Exec { .. } | Effect::Session { .. } => Why::Runs,
        Effect::Connector { .. } => Why::ConnectorWrite,
        Effect::Unknown => Why::Unknown,
        _ if inside() => Why::InOwnFolder,
        _ => Why::OutsideFolder,
    };
    let mut choices = vec![Choice::AllowOnce];
    if call.session_id.is_some() {
        choices.push(Choice::AllowSession);
    }
    let always = match (&call.effect, connector) {
        (_, Some((id, _))) => Some(Always::Connector(id.to_string())),
        (Effect::Unknown, _) => None,
        _ => call
            .folder
            .as_ref()
            .filter(|folder| {
                let targets = paths(&call.effect);
                !targets.is_empty()
                    && targets.iter().all(|t| t.starts_with(folder))
                    && p.offerable(folder)
            })
            .map(|folder| Always::Folder(folder.clone())),
    };
    if let Some(always) = always {
        choices.push(Choice::Always(always));
    }
    choices.push(Choice::Deny);
    ask(choices, why)
}

/// The grant that covers writes to exactly `connector` for this call, if
/// one does: a standing one first, then a session's.
fn site_granted(
    p: &AgentPolicy,
    grants: &[Grant],
    call: &CallFacts,
    connector: &str,
) -> Option<By> {
    let mut found = grants.iter().filter(|g| {
        g.hub == p.hub
            && g.agent == p.agent
            && call.person.as_deref() == Some(g.person.as_str())
            && g.ability == Ability::ConnectorWrite
            && g.connector.as_deref() == Some(connector)
            && g.run
                .as_ref()
                .is_none_or(|run| call.run.as_ref() == Some(run))
            && g.session_id
                .as_ref()
                .is_none_or(|s| call.session_id.as_ref() == Some(s))
    });
    let standing = found.clone().find(|g| g.session_id.is_none());
    standing
        .or_else(|| found.next())
        .map(|g| match g.session_id {
            Some(_) => By::Session(g.id),
            None => By::Grant(g.id),
        })
}

/// Allow once, for this session where there is one, or Deny.
fn once_or_session(call: &CallFacts, why: Why) -> Verdict {
    let mut choices = vec![Choice::AllowOnce];
    if call.session_id.is_some() {
        choices.push(Choice::AllowSession);
    }
    choices.push(Choice::Deny);
    ask(choices, why)
}

/// The verdict on a call that widens what an agent's connections reach
/// (setting one up, turning one on, its own `[skills]` letting it reach
/// more): it runs for an unbound overseer, is refused for one that only
/// suggests, and otherwise asks each time, Allow once or Deny: never for
/// the session, never by Full access alone. After a hostile page it asks,
/// unbound included. One that changes nothing runs.
fn setting_up(p: &AgentPolicy, call: &CallFacts) -> Verdict {
    if !matches!(call.effect, Effect::Connector { write: true, .. }) {
        return Verdict::Run { by: By::Rule };
    }
    if p.browser.hostile {
        return ask(vec![Choice::AllowOnce, Choice::Deny], Why::HostilePage);
    }
    match p.browser.browsing {
        Browsing::Unbound => Verdict::Run { by: By::Rule },
        Browsing::Suggests => refuse(
            Refused::OutsideLevel,
            format!(
                "{} only suggests at its oversight level, so its connections weren't changed. Say what you would change, and the person does it in Settings → Connections.",
                p.name
            ),
        ),
        Browsing::Asks => ask(vec![Choice::AllowOnce, Choice::Deny], Why::ConnectorWrite),
    }
}

/// The verdict on a `browser.*` call. Reading (a snapshot, a screenshot, a
/// navigation) runs. Changing a page (a click, typing, a key, a script, an
/// upload) runs for an unbound overseer, is refused for one that only
/// suggests, and otherwise asks, unless Full access that never asks or a
/// session allowance for the site covers it. After a hostile page it asks
/// every time, offering Allow once only.
///
/// In the person's own Chrome (`chrome…`) it asks first, once a session,
/// before using it at all ("Desk wants to use your Chrome"), and before
/// opening each new site there; an overseer that only suggests doesn't use
/// it, and an unbound one asks nothing.
fn browsing(p: &AgentPolicy, grants: &[Grant], call: &CallFacts) -> Verdict {
    let (connector, write) = match &call.effect {
        Effect::Connector { connector, write } => (connector.as_str(), *write),
        _ => ("browser", true),
    };
    let theirs = connector == "chrome"
        || connector.starts_with("chrome:")
        || connector.starts_with("chrome-visit:");
    let hostile = p.browser.hostile;
    // After a hostile page, going anywhere new asks too: the page may be
    // sending it there. Allow once only, unbound included.
    if hostile && (write || workforce_core::computer::navigates(&call.tool)) {
        return ask(vec![Choice::AllowOnce, Choice::Deny], Why::HostilePage);
    }
    match p.browser.browsing {
        Browsing::Unbound => return Verdict::Run { by: By::Rule },
        Browsing::Suggests if theirs => {
            return refuse(
                Refused::OutsideLevel,
                format!(
                    "{} doesn't use the person's own Chrome at its oversight level. Use Desk's own browser to look, and say what you would do.",
                    p.name
                ),
            )
        }
        Browsing::Suggests if write => {
            return refuse(
                Refused::OutsideLevel,
                format!(
                    "{} only suggests what to do on a page at its oversight level, so nothing was clicked or typed. Say what you would do instead.",
                    p.name
                ),
            )
        }
        _ => {}
    }
    if theirs {
        if site_granted(p, grants, call, "chrome").is_none() {
            return once_or_session(call, Why::TheirChrome);
        }
        if connector.starts_with("chrome-visit:") {
            return match site_granted(p, grants, call, connector) {
                Some(by) => Verdict::Run { by },
                None => once_or_session(call, Why::NewSite),
            };
        }
    }
    if !write {
        return Verdict::Run { by: By::Rule };
    }
    if p.access.access == Access::Full && p.access.asks == Asking::Never {
        return Verdict::Run { by: By::Rule };
    }
    // An allowance for the session holds for one origin; a page with none
    // of its own (blank) shares none, not even "Use my Chrome".
    if connector.contains("://") {
        if let Some(by) = site_granted(p, grants, call, connector) {
            return Verdict::Run { by };
        }
    }
    match connector.contains("://") {
        true => once_or_session(call, Why::OnAPage),
        false => ask(vec![Choice::AllowOnce, Choice::Deny], Why::OnAPage),
    }
}
