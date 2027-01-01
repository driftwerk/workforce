//! Devin: the person's own interactive `devin` TUI, with per-session hooks
//! that report its state to the hub and ask Desk its permission checks,
//! the way Claude Code's do ([`crate::claude`]).
//!
//! Verified on CLI 3000.12.57 and docs.devin.ai (2026-11-14):
//! - its prompt follows `--`;
//! - `--config <path>` replaces the person's config, so Desk runs each
//!   session on a copy with its hooks appended ([`crate::devin_config`]);
//! - its hooks are Claude-format, `command` (and `prompt`) only, with no
//!   `http`; every payload carries `session_id`;
//! - a hook answers with `{"decision":"approve"|"block","reason"}`, and
//!   exit 2 blocks;
//! - matchers are regular expressions on its own tool names (`exec`,
//!   `edit`, `ask_user_question`).
//!
//! Its payloads, as a signed-in 3000.12.57 sent them (the hook capture,
//! 2026-11-16; [`tests::its_real_payloads_read_as_claude_codes`]):
//! - every one has `hook_event_name` and `session_id`, and every one after
//!   `UserPromptSubmit` its `prompt_id`; none has a `cwd`, a
//!   `transcript_path` or a `permission_mode`;
//! - a call's id is `tool_use_id`, the same at its `PreToolUse`,
//!   `PermissionRequest` and `PostToolUse` (seen for `write` and `edit`;
//!   no `exec` it sent asked, so an `exec`'s `PermissionRequest`, and its
//!   `workdir` there, are inferred from its `PreToolUse`);
//! - `exec` is `command` and `workdir` (absolute), `write` is `file_path`
//!   and `content`, `edit` is `file_path`, `old_string` and `new_string`
//!   (its paths absolute), `ask_user_question` is `questions` (Claude
//!   Code's shape, `multi_select` and `answers` beside it at its end);
//! - `Stop` has `last_assistant_message`, `SessionStart` its `source`
//!   (`startup`, `resume`);
//! - `{"decision":"approve"}` to a `PermissionRequest` runs the call at
//!   once; `{}` leaves Devin's own prompt to the person, as does a hook
//!   that fails (exit 1): it neither runs the call unasked nor hangs.
//!
//! Each hook is a `curl` of the session's hook URL. The URL, with its
//! token, is in a curl config file only this user can read, never on a
//! command line `ps` shows. What Devin sends is put in Claude Code's terms
//! ([`normalize`]), so everything after it is the same for both. What
//! Desk answers in Claude Code's terms is put back in Devin's ([`answer`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use eyre::Result;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::claude;
use crate::devin_config::{self, Person};
use crate::mode::Mode;
use crate::pty::Spawn;

/// What to run: a new conversation (Devin chooses its id, said at its
/// `SessionStart`), or one to resume.
pub enum Launch<'a> {
    New,
    Resume { session_id: &'a str },
}

pub struct DevinSpawn<'a> {
    pub program: &'a Path,
    pub cwd: &'a Path,
    pub launch: Launch<'a>,
    pub prompt: Option<&'a str>,
    /// The permission mode to start in; none, the person's own.
    pub mode: Option<Mode>,
    pub model: Option<&'a str>,
    /// The session's config ([`SessionFiles::config`]).
    pub config: &'a Path,
    pub env: &'a BTreeMap<String, String>,
}

/// `devin --config <file> [--permission-mode m] [-r id] [--model m] -- <prompt>`.
/// A session id or model that could read as an option, or as anything but
/// a name, is refused.
pub fn spawn(s: &DevinSpawn<'_>) -> Result<Spawn> {
    let mut args = vec!["--config".to_string(), s.config.display().to_string()];
    args.extend(s.mode.and_then(Mode::devin_args).unwrap_or_default());
    if let Launch::Resume { session_id } = s.launch {
        if !is_name(session_id, "-_") {
            eyre::bail!("a Devin session id Desk wouldn't pass on");
        }
        args.extend(["-r".to_string(), session_id.to_string()]);
    }
    if let Some(m) = s.model {
        if !model_ok(m) {
            eyre::bail!("a Devin model name Desk wouldn't pass on");
        }
        args.extend(["--model".to_string(), m.to_string()]);
    }
    // A bare word is a path for Devin to open: its prompt follows `--`,
    // and nothing in it is read as an option.
    if let Some(p) = s.prompt {
        args.extend(["--".to_string(), p.to_string()]);
    }
    let mut env = s.env.clone();
    scrub_env(&mut env);
    Ok(Spawn {
        program: s.program.to_path_buf(),
        args,
        cwd: s.cwd.to_path_buf(),
        env,
    })
}

/// Whether Devin is passed `model` as its `--model`: a plain name of
/// letters, digits and `-_.:/`, narrower than other engines' (no `[1m]`).
pub fn model_ok(model: &str) -> bool {
    is_name(model, "-_.:/")
}

/// Whether `s` is a plain name: letters, digits and `extra`, not starting
/// with `-`, at most 200 long.
fn is_name(s: &str, extra: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// Takes out of a Devin session's environment what would outrank the
/// person's own sign-in or point Devin elsewhere (every `DEVIN_`,
/// `WINDSURF_` and `CODEIUM_` setting but [`DEVIN_KEPT`]), what Desk gives
/// Claude Code only (Devin reads the person's Claude setup, and must not
/// pick up Desk's plugin or sign-in from it), and Desk's own tokens.
pub fn scrub_env(env: &mut BTreeMap<String, String>) {
    env.retain(|k, _| {
        let n = k.to_ascii_uppercase();
        let vendor = ["DEVIN_", "WINDSURF_", "CODEIUM_"]
            .iter()
            .any(|p| n.starts_with(p));
        (!vendor || DEVIN_KEPT.contains(&n.as_str())) && !NOT_FOR_DEVIN.contains(&n.as_str())
    });
}

/// The `DEVIN_` settings a session keeps: the person's choices, no
/// credential or address among them.
pub(crate) const DEVIN_KEPT: [&str; 2] = ["DEVIN_MODEL", "DEVIN_PERMISSION_MODE"];

/// What Desk sets for Claude Code sessions alone, and its own tokens.
const NOT_FOR_DEVIN: [&str; 7] = [
    "CLAUDE_CODE_PLUGIN_DIRS",
    claude::USAGE_URL,
    claude::HOOK_FILE,
    "CLAUDE_CODE_OAUTH_TOKEN",
    "DESK_HOOK_TOKEN",
    "DESK_HOOK_URL",
    "DESK_LINE_TOKEN",
];

/// A session's files in the hub's private run folder: each only this user
/// can read, written when it starts, removed when it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFiles {
    /// The config it runs on: the person's, with Desk's hooks.
    pub config: PathBuf,
    /// The person's config as it was copied, for what Devin saves to be
    /// written back against; none kept when theirs couldn't be read.
    pub base: PathBuf,
    /// The curl config its hooks post with: its hook URL and token.
    pub hook: PathBuf,
}

const CONFIG_SUFFIX: &str = ".devin.json";

impl SessionFiles {
    pub fn of(run_dir: &Path, id: Uuid) -> Self {
        let n = id.simple();
        Self {
            config: run_dir.join(format!("{n}{CONFIG_SUFFIX}")),
            base: run_dir.join(format!("{n}.devin-base.json")),
            hook: run_dir.join(format!("{n}.hook")),
        }
    }

    /// Writes them for a session whose hooks post to `hook_url`, on
    /// `person`'s config. `run_dir` is made the owner's alone first.
    pub fn write(
        &self,
        run_dir: &Path,
        hook_url: &str,
        approval_timeout_secs: u64,
        fail_closed: bool,
        person: &Person,
    ) -> Result<()> {
        crate::token_pipe::private_run_dir(run_dir)?;
        let wrote = (|| -> Result<()> {
            devin_config::write_private(&self.hook, curl_config(hook_url)?.as_bytes())?;
            let hooks = hooks(&self.hook, approval_timeout_secs, fail_closed)?;
            let config = devin_config::session_config(person, &hooks);
            devin_config::write_private(
                &self.config,
                serde_json::to_vec_pretty(&config)?.as_slice(),
            )?;
            match person.base() {
                Some(base) => devin_config::write_private(&self.base, base.to_string().as_bytes())?,
                None => remove(&self.base),
            }
            Ok(())
        })();
        if wrote.is_err() {
            // Half a session's files are none: the token goes with them.
            for f in [&self.hook, &self.config, &self.base] {
                remove(f);
            }
        }
        wrote
    }

    /// What Devin saved to the session's config is written back to the
    /// person's file at `person` (none without a home: nothing is), then
    /// the files go. They go even when writing back failed, said in the
    /// result: they hold the session's token.
    pub fn end(&self, person: Option<&Path>) -> Result<bool> {
        let wrote = match person {
            Some(p) => devin_config::write_back(&self.base, &self.config, p),
            None => Ok(false),
        };
        for f in [&self.hook, &self.config, &self.base] {
            remove(f);
        }
        wrote
    }
}

fn remove(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!(file = %path.display(), error = %e, "couldn't remove a Devin session's file")
        }
    }
}

/// The sessions whose files are in `run_dir`: at the hub's start, those
/// no longer running are ended ([`SessionFiles::end`]).
pub fn sessions_with_files(run_dir: &Path) -> Vec<Uuid> {
    let Ok(entries) = std::fs::read_dir(run_dir) else {
        return Vec::new();
    };
    let mut ids: Vec<Uuid> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name
                .strip_suffix(CONFIG_SUFFIX)
                .or_else(|| name.strip_suffix(".devin-base.json"))
                .or_else(|| name.strip_suffix(".hook"))?;
            Uuid::try_parse(stem).ok()
        })
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// One session `devin list --format json` lists: its id, and when it was
/// made, when it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub created: Option<chrono::DateTime<chrono::Utc>>,
}

/// What `devin list --format json` printed (in a folder: its sessions
/// there). 3000.12.57's is an array of entries with `id`, `state` and
/// `title` (and no time Desk could read, so [`made_after`] finds none
/// there; a session's id is its `SessionStart`'s); a time is looked for
/// under the names it is likely to have, should a later one say it.
/// None: not a list Desk can read, which includes one with an entry whose
/// id Desk can't find. Read as an empty list, it would say
/// a conversation Devin still has is gone.
pub fn listed(printed: &str) -> Option<Vec<Listed>> {
    let v: Value = serde_json::from_str(printed.trim()).ok()?;
    let entries = match &v {
        Value::Array(a) => a,
        Value::Object(o) => o.get("sessions").and_then(Value::as_array)?,
        _ => return None,
    };
    entries
        .iter()
        .map(|e| {
            let id = text_in(e, &["id", "session_id", "sessionId"])?.to_string();
            let created = [
                "created_at",
                "createdAt",
                "started_at",
                "startedAt",
                "created",
            ]
            .iter()
            .find_map(|k| e.get(*k))
            .and_then(time_of);
            Some(Listed { id, created })
        })
        .collect()
}

fn time_of(v: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    match v {
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.with_timezone(&chrono::Utc)),
        // Seconds, or milliseconds, since the epoch.
        Value::Number(n) => {
            let n = n.as_i64()?;
            let secs = if n > 100_000_000_000 { n / 1000 } else { n };
            chrono::DateTime::from_timestamp(secs, 0)
        }
        _ => None,
    }
}

/// The one session in `listed` made between `since` and `until` (a Desk
/// session's launch that never said its id, and its exit): none when none
/// or several were, as the person's own `devin` or another Desk session
/// there could otherwise be taken for it.
pub fn made_after(
    listed: &[Listed],
    since: chrono::DateTime<chrono::Utc>,
    until: chrono::DateTime<chrono::Utc>,
) -> Option<&str> {
    let mut after = listed
        .iter()
        .filter(|l| l.created.is_some_and(|c| c >= since && c <= until));
    match (after.next(), after.next()) {
        (Some(one), None) => Some(one.id.as_str()),
        _ => None,
    }
}

/// The curl config a session's hooks post with. curl reads it with `-K`,
/// so the token in its URL is never on a command line. It goes to the hub
/// straight, never through a proxy the environment names, and by plain
/// HTTP only (the hub's own address), so no redirect takes it elsewhere.
pub fn curl_config(hook_url: &str) -> Result<String> {
    Ok(format!(
        "{}header = \"Content-Type: application/json\"\n",
        curl_address(hook_url)?
    ))
}

/// The curl config that says where to post, and only that.
pub(crate) fn curl_address(url: &str) -> Result<String> {
    if !url.starts_with("http://") || url.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        eyre::bail!("a hook URL Desk wouldn't write");
    }
    Ok(format!(
        "url = \"{url}\"\nnoproxy = \"*\"\nproto = \"=http\"\n"
    ))
}

/// The header naming the event a hook posts for: what it is, should a
/// payload not say.
pub const EVENT_HEADER: &str = "X-Desk-Devin-Event";

/// Why a fail-closed hook refused a call: Desk was down, restarting, or
/// had no session to answer it for.
pub const NOT_ANSWERED: &str = "Desk didn't answer for this tool call, so it was refused.";

/// How long its plain hooks may take; Desk answers them at once.
const PLAIN_SECS: u64 = 10;

/// What one hook runs: a `curl` of the session's hook URL (from its
/// `.hook` file) with the payload on stdin, Desk's answer on stdout. With
/// `fail_closed` (a boss on another hub runs it), Desk not answering
/// refuses the call: exit 2, its reason on stderr. `-q` first: curl reads
/// no `~/.curlrc` of the person's.
pub fn hook_command(
    hook_file: &Path,
    event: &str,
    timeout: u64,
    fail_closed: bool,
) -> Result<String> {
    let quote = |s: &str| -> Result<String> {
        shlex::try_quote(s)
            .map(|q| q.into_owned())
            .map_err(|_| eyre::eyre!("a hook Desk couldn't quote"))
    };
    let file = quote(&hook_file.display().to_string())?;
    let header = quote(&format!("{EVENT_HEADER}: {event}"))?;
    let curl = quote(curl_program())?;
    let post = format!("{curl} -q -sf --max-time {timeout} -K {file} -H {header} --data-binary @-");
    Ok(match fail_closed {
        true => format!("{post} || {{ echo {} >&2; exit 2; }}", quote(NOT_ANSWERED)?),
        false => post,
    })
}

/// The `curl` hooks run: the system's own, by its path, never one a
/// folder early on the session's `PATH` puts first.
pub(crate) fn curl_program() -> &'static str {
    static CURL: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    CURL.get_or_init(|| {
        [
            "/usr/bin/curl",
            "/bin/curl",
            "/opt/homebrew/bin/curl",
            "/usr/local/bin/curl",
        ]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .unwrap_or_else(|| {
            tracing::warn!(
                "no curl where the system keeps it: sessions' hooks run the one on their PATH"
            );
            "curl"
        })
    })
}

/// The hooks Desk appends to a session's config, event by event.
///
/// One `PreToolUse` entry for every tool, with no matcher (Devin's
/// matchers are regular expressions; an entry for questions beside a
/// catch-all would fire both for a question), waiting as long as a
/// question's start may be held for its boss ([`claude::DIALOG_WAIT_SECS`]):
/// every other call Desk answers at once.
///
/// The `PermissionRequest` hook is always fail-closed by its own exit:
/// Desk not answering (down, restarting, no session) is exit 2, Devin's
/// documented block, with the reason on stderr, so Devin refuses the call
/// and never runs it without Desk asked. Desk always answers before curl
/// gives up (`{}` at the wait's end, which Devin asks in its terminal
/// about), and asking in the terminal is an answer too. Not by
/// `fail_closed: true`: only Devin's changelog names it, from 3000.11.205,
/// and an older Devin might refuse a config with a key it doesn't know.
pub fn hooks(
    hook_file: &Path,
    approval_timeout_secs: u64,
    fail_closed: bool,
) -> Result<Map<String, Value>> {
    let entry = |event: &str, timeout: u64, fail_closed: bool| -> Result<Value> {
        let refuses = fail_closed || event == "PermissionRequest";
        let mut hook = json!({
            "type": "command",
            "command": hook_command(hook_file, event, timeout, refuses)?,
            "timeout": timeout + 5,
        });
        if fail_closed {
            hook["fail_closed"] = Value::Bool(true);
        }
        Ok(json!([{ "hooks": [hook] }]))
    };
    let mut m = Map::new();
    for (event, timeout, closed) in [
        ("SessionStart", PLAIN_SECS, false),
        ("UserPromptSubmit", PLAIN_SECS, false),
        ("PreToolUse", claude::DIALOG_WAIT_SECS, fail_closed),
        ("PermissionRequest", approval_timeout_secs, false),
        ("PostToolUse", PLAIN_SECS, false),
        ("Stop", PLAIN_SECS, false),
        ("SessionEnd", PLAIN_SECS, false),
        // Answered at once, never holding the compaction up.
        ("PreCompact", 5, false),
    ] {
        m.insert(event.into(), entry(event, timeout, closed)?);
    }
    Ok(m)
}

/// Reads one of Devin's hooks: its payload put in Claude Code's terms
/// ([`normalize`]), then read as Claude Code's are. `event` is what its
/// [`EVENT_HEADER`] said, for a payload that doesn't.
#[cfg(test)]
pub fn parse_hook(body: &[u8], event: Option<&str>) -> Result<claude::Hook> {
    claude::parse_hook(&normalized(body, event)?)
}

/// A Devin hook's body put in Claude Code's terms ([`normalize`]): what
/// Claude Code's readers ([`claude::parse_hook`], [`crate::mode::of_hook`])
/// read.
pub fn normalized(body: &[u8], event: Option<&str>) -> Result<Vec<u8>> {
    let mut payload: Value = serde_json::from_slice(body)?;
    normalize(&mut payload, event);
    Ok(serde_json::to_vec(&payload)?)
}

/// Where Devin's own name and input for a tool call are kept, beside the
/// input put in Claude Code's terms: what a boss reads as Devin's words.
pub const RAW: &str = "devin";

/// A Devin call's `input` less what it says twice: Devin's own of a field
/// it has the same in Claude Code's terms.
pub fn said_once(input: &Value) -> std::borrow::Cow<'_, Value> {
    let Some(Value::Object(own)) = input.get(RAW).and_then(|raw| raw.get("input")) else {
        return std::borrow::Cow::Borrowed(input);
    };
    let own: Map<String, Value> = own
        .iter()
        .filter(|(name, value)| input.get(name.as_str()) != Some(*value))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut once = input.clone();
    match own.is_empty() {
        true => drop(
            once[RAW]
                .as_object_mut()
                .and_then(|raw| raw.remove("input")),
        ),
        false => once[RAW]["input"] = Value::Object(own),
    }
    std::borrow::Cow::Owned(once)
}

/// Puts a Devin hook payload in Claude Code's terms: its event named, its
/// tool by Claude Code's name with the input fields Desk reads, a failed
/// tool as `PostToolUseFailure`. Devin's own name and input are kept under
/// [`RAW`] in the input. A tool Desk doesn't know keeps its name.
pub fn normalize(payload: &mut Value, event: Option<&str>) {
    let Some(p) = payload.as_object_mut() else {
        return;
    };
    if !p.get("hook_event_name").is_some_and(Value::is_string) {
        if let Some(e) = event {
            p.insert("hook_event_name".into(), Value::String(e.into()));
        }
    }
    // The mode it says it runs in, by Claude Code's name.
    if let Some(mode) = p.get("permission_mode").and_then(Value::as_str) {
        let named = match mode {
            "normal" => Some(Mode::Default),
            "accept-edits" => Some(Mode::AcceptEdits),
            "smart" => Some(Mode::Auto),
            "dangerous" | "autonomous" => Some(Mode::BypassPermissions),
            _ => None,
        };
        match named {
            Some(m) => p.insert("permission_mode".into(), m.as_str().into()),
            None => p.remove("permission_mode"),
        };
    }
    if p.get("hook_event_name").and_then(Value::as_str) == Some("PostToolUse") {
        let response = p.get("tool_response");
        if response
            .and_then(|r| r.get("success"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            let error = response
                .and_then(|r| r.get("error"))
                .and_then(Value::as_str)
                .filter(|e| !e.trim().is_empty())
                .unwrap_or("it failed")
                .to_string();
            p.insert("hook_event_name".into(), "PostToolUseFailure".into());
            p.insert("error".into(), Value::String(error));
        }
    }
    let Some(name) = p
        .get("tool_name")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    let raw = p.get("tool_input").cloned().unwrap_or(Value::Null);
    let Some(read) = tool_of(&name, &raw) else {
        // Never one of Claude Code's names, which Desk would judge as that
        // tool on input it never read: Devin's own, marked as Devin's. An
        // MCP server's tool keeps its name, which says whose it is.
        if !name.starts_with("mcp__") {
            p.insert(
                "tool_name".into(),
                Value::String(format!("{UNKNOWN}{name}")),
            );
        }
        return;
    };
    let mut input = read.input;
    input.insert(RAW.into(), json!({ "tool": name, "input": raw }));
    p.insert("tool_name".into(), Value::String(read.tool.into()));
    p.insert("tool_input".into(), Value::Object(input));
    // A command runs in the `workdir` Devin gives it, never where any
    // `cwd` of its payload says (it sends none).
    if read.tool == "Bash" {
        match read.cwd {
            Some(dir) => p.insert("cwd".into(), Value::String(dir)),
            None => p.remove("cwd"),
        };
    }
}

/// What a tool Desk doesn't read is named by: Devin's name after it.
pub const UNKNOWN: &str = "devin.";

/// A field Desk reads of a tool's input: its name in Claude Code's terms,
/// the names Devin may give it, and whether the tool can't run without it.
type Field<'a> = (&'a str, &'a [&'a str], bool);

/// One of Devin's calls in Claude Code's terms.
struct Read {
    tool: &'static str,
    input: Map<String, Value>,
    /// Where a command runs: its `workdir`.
    cwd: Option<String>,
}

/// The one text `input` has under any of `keys`. `Err`: it has one that
/// isn't text, or two that differ, which Desk can't tell which Devin uses.
fn text_of<'a>(input: &'a Map<String, Value>, keys: &[&str]) -> Result<Option<&'a str>, ()> {
    let mut found: Option<&str> = None;
    for k in keys {
        match input.get(*k) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => match found {
                Some(f) if f != s => return Err(()),
                _ => found = Some(s),
            },
            Some(_) => return Err(()),
        }
    }
    Ok(found)
}

/// What Claude Code calls Devin's tool `name`, and the input fields Desk
/// reads, from Devin's `input`. Its documented names (docs.devin.ai,
/// lifecycle hooks). `exec`'s, `write`'s, `edit`'s and
/// `ask_user_question`'s fields are as 3000.12.57 sent them; the other
/// tools' weren't seen, so each field is looked for under the names it is
/// likely to have.
///
/// `exec` runs in its `workdir`, which must be absolute: one that isn't
/// (or isn't text) is Devin's own call, as Desk can't say where it runs.
///
/// None (the call keeps Devin's name, which Desk judges as a tool it
/// doesn't know, never as a safe one): a tool Desk doesn't know (an MCP
/// server's `mcp__s__t` among them); an input that isn't an object, lacks
/// what the tool can't run without, has a field Desk doesn't know (it
/// could name what Desk doesn't read), or says one field two ways; a tool
/// whose effect Desk can't read from its input (`write_to_process` types
/// into a command already running; a subagent runs tools of its own).
fn tool_of(name: &str, input: &Value) -> Option<Read> {
    let mut input = input.as_object()?.clone();
    // Where a command runs: absolute, or Desk can't place it.
    let cwd = match (name, input.remove("workdir")) {
        (_, None | Some(Value::Null)) => None,
        ("exec", Some(Value::String(dir))) if Path::new(&dir).is_absolute() => Some(dir),
        _ => return None,
    };
    let input = &input;
    const PATH: [&str; 4] = ["file_path", "path", "file", "filename"];
    // Each tool's fields: what Desk reads, and what it may carry beside.
    let (tool, fields, known): (&'static str, &[Field], &[&str]) = match name {
        "exec" => (
            "Bash",
            &[("command", &["command", "cmd"], true)],
            &[
                "shell_id",
                "timeout",
                "timeout_ms",
                "description",
                "run_in_background",
                "background",
            ],
        ),
        "edit" => (
            "Edit",
            &[
                ("file_path", &PATH, true),
                ("old_string", &["old_string", "old_str"], false),
                ("new_string", &["new_string", "new_str"], false),
            ],
            &["replace_all", "expected_replacements"],
        ),
        "write" => (
            "Write",
            &[("file_path", &PATH, true)],
            &["content", "contents", "text"],
        ),
        "apply_patch" => (
            "Edit",
            &[("patch", &["patch", "input", "diff", "content"], true)],
            &[],
        ),
        "notebook_edit" => (
            "NotebookEdit",
            &[(
                "notebook_path",
                &["notebook_path", "path", "file_path"],
                true,
            )],
            &[
                "cell_id",
                "cell_number",
                "new_source",
                "cell_type",
                "edit_mode",
            ],
        ),
        "read" => (
            "Read",
            &[("file_path", &PATH, true)],
            &["offset", "limit", "start_line", "end_line", "pages"],
        ),
        "notebook_read" => (
            "NotebookRead",
            &[(
                "notebook_path",
                &["notebook_path", "path", "file_path"],
                true,
            )],
            &[],
        ),
        "grep" | "glob" => (
            if name == "grep" { "Grep" } else { "Glob" },
            &[
                ("pattern", &["pattern", "query", "regex"], true),
                ("path", &["path", "dir", "directory"], false),
                ("glob", &["glob", "include"], false),
            ],
            &[
                "output_mode",
                "case_insensitive",
                "-i",
                "-n",
                "-A",
                "-B",
                "-C",
                "context",
                "head_limit",
                "limit",
                "type",
                "multiline",
            ],
        ),
        "webfetch" => (
            "WebFetch",
            &[("url", &["url"], true)],
            &["prompt", "format", "timeout"],
        ),
        "todo_write" => ("TodoWrite", &[], &["todos"]),
        "skill" => ("Skill", &[], &["skill", "name", "args"]),
        "ask_user_question" => {
            let q = questions_of(input)?;
            let mut out = Map::new();
            out.insert("questions".into(), q);
            return Some(Read {
                tool: claude::DIALOG_TOOL,
                input: out,
                cwd: None,
            });
        }
        "exit_plan_mode" => (
            claude::PLAN_TOOL,
            &[("plan", &["plan", "content", "text"], false)],
            &[],
        ),
        _ => return None,
    };
    let all: Vec<&str> = fields
        .iter()
        .flat_map(|(_, keys, _)| keys.iter().copied())
        .chain(known.iter().copied())
        .collect();
    if input.keys().any(|k| !all.contains(&k.as_str())) {
        return None;
    }
    let mut out = Map::new();
    for (field, keys, required) in fields {
        match text_of(input, keys).ok()? {
            Some(v) => {
                out.insert((*field).into(), Value::String(v.into()));
            }
            None if *required => return None,
            None => {}
        }
    }
    match name {
        // A search without a place searches where the session runs.
        "grep" | "glob" if !out.contains_key("path") => {
            out.insert("path".into(), Value::String(".".into()));
        }
        // Every file the patch touches, as Codex's changes name them.
        "apply_patch" => {
            let paths = patch_paths(out["patch"].as_str()?)?;
            out.insert("paths".into(), json!(paths));
        }
        _ => {}
    }
    Some(Read {
        tool,
        input: out,
        cwd,
    })
}

/// The files a patch in `*** Begin Patch` form names: each it adds,
/// updates, deletes or moves to. None: it names none, or has a line Desk
/// can't be sure of (a `***` line it doesn't know, a unified diff's file
/// header, a mark further along a line that isn't a file's own text, a
/// line split by anything but `\n` or `\r\n`, a mark behind a character
/// that shows as nothing), which could touch a file Desk didn't read; a
/// path with such a character or a control in it, which Devin may read
/// otherwise; or a delete of a folder by its name alone (`.`, `a/..`),
/// which Devin might delete whole.
pub fn patch_paths(patch: &str) -> Option<Vec<String>> {
    const DELETE: &str = "*** Delete File:";
    const MARKS: [&str; 4] = ["*** Add File:", "*** Update File:", DELETE, "*** Move to:"];
    const PLAIN: [&str; 3] = ["*** Begin Patch", "*** End Patch", "*** End of File"];
    // What another reader may split a line at that `lines` doesn't: its
    // marks could be on lines Desk never reads as such.
    let split = |(i, c): (usize, char)| match c {
        '\r' => patch.as_bytes().get(i + 1) != Some(&b'\n'),
        '\x0b' | '\x0c' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}' => true,
        _ => false,
    };
    if patch.char_indices().any(split) {
        return None;
    }
    // An editor's byte order mark, at the very start.
    let patch = patch.strip_prefix('\u{feff}').unwrap_or(patch);
    let mut paths: Vec<String> = Vec::new();
    for raw in patch.lines() {
        let line = raw.trim_start();
        // A mark behind what shows as nothing: which reader sees it isn't
        // known.
        if line.starts_with(invisible) {
            return None;
        }
        let line = line.trim_end();
        // A mark further along a line (`… *** Delete File: /x`): Devin's
        // reading of it isn't known. A line of a file's own text (`+`, `-`)
        // can say anything: with no other split, it is never a mark's.
        // (The first such `*** ` has every later one's mark after it.)
        let text = raw.starts_with(['+', '-']);
        let after_start = line.char_indices().nth(1).map_or("", |(i, _)| &line[i..]);
        if !text
            && after_start.find("*** ").is_some_and(|i| {
                let rest = &after_start[i..];
                rest.contains("File:") || MARKS.iter().any(|m| rest.contains(m))
            })
        {
            return None;
        }
        if let Some((mark, p)) = MARKS
            .iter()
            .find_map(|m| line.strip_prefix(m).map(|p| (*m, p)))
        {
            let p = p.trim().to_string();
            // A path with what shows as nothing, or a control, in it: Devin
            // may read it without them (`/etc/x`), Desk with (a file in the
            // folder).
            if p.is_empty()
                || p.chars().any(|c| c.is_control() || invisible(c))
                || (mark == DELETE && names_a_folder(&p))
            {
                return None;
            }
            if !paths.contains(&p) {
                paths.push(p);
            }
        } else if (line.starts_with("***") && !PLAIN.contains(&line))
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
        {
            return None;
        }
    }
    (!paths.is_empty()).then_some(paths)
}

/// Whether `c` shows as nothing: a format character (Unicode's `Cf`:
/// marks of direction, joiners, the soft hyphen, the byte order mark, the
/// invisible operators) or one Unicode says is ignored by default (the
/// variation selectors, the Hangul fillers, the tags).
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// Whether `path` names a folder by its spelling alone: it ends in `.` or
/// `..` or a `/`, or is nothing once its `.`s are taken out (`.`, `./`).
/// Which folders exist is the judging's to see ([`crate::charge`]).
fn names_a_folder(path: &str) -> bool {
    let p = std::path::Path::new(path);
    path.ends_with('/')
        || path.ends_with('\\')
        || matches!(
            p.components().next_back(),
            None | Some(
                std::path::Component::CurDir
                    | std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        )
        || path.ends_with("/.")
}

/// `ask_user_question`'s questions as Claude Code's `AskUserQuestion` has
/// them (`question`, `header`, `options[].label`, `multiSelect`): its own
/// shape isn't documented, so a lone question, options as plain words and
/// the like are read too.
/// The first of `keys` `v` has as text.
fn text_in<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

fn questions_of(input: &Map<String, Value>) -> Option<Value> {
    let one = |q: &Value| -> Option<Value> {
        let text = match q {
            Value::String(s) => Some(s.as_str()),
            q => text_in(q, &["question", "text", "prompt", "title"]),
        }?;
        let options: Vec<Value> = q
            .get("options")
            .or_else(|| q.get("choices"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|o| match o {
                Value::String(s) => Some(json!({ "label": s })),
                o => text_in(o, &["label", "text", "value", "title"]).map(|l| {
                    let mut opt = json!({ "label": l });
                    if let Some(d) = text_in(o, &["description"]) {
                        opt["description"] = json!(d);
                    }
                    opt
                }),
            })
            .collect();
        let mut out = json!({ "question": text, "options": options });
        if let Some(h) = text_in(q, &["header"]) {
            out["header"] = json!(h);
        }
        let multi = ["multiSelect", "multi_select", "multiple", "allow_multiple"]
            .iter()
            .find_map(|k| q.get(*k).and_then(Value::as_bool));
        out["multiSelect"] = json!(multi.unwrap_or(false));
        Some(out)
    };
    let questions: Vec<Value> = match input.get("questions").and_then(Value::as_array) {
        Some(qs) => qs.iter().filter_map(one).collect(),
        None => one(&Value::Object(input.clone())).into_iter().collect(),
    };
    (!questions.is_empty()).then_some(Value::Array(questions))
}

/// Desk's answer to a hook, made in Claude Code's terms, in Devin's: an
/// allow approves, a deny blocks with its reason, and words for the model
/// beside a result stay as they are (Devin reads `additionalContext`
/// there, and isn't said to beside a call that hasn't run: those are
/// dropped). No answer is none: Devin goes on as it would without Desk. An
/// ask (or a decision Desk doesn't make) is none too, its terminal asking,
/// except with `closed` (a session whose boss is on another hub, where
/// nobody is at its terminal, and Devin's own mode could run the call
/// unasked): there it blocks.
pub fn answer(claude_said: Value, closed: bool) -> Value {
    let none = || json!({});
    let undecided = || match closed {
        true => json!({ "decision": "block", "reason": UNJUDGED }),
        false => json!({}),
    };
    let Some(out) = claude_said.get("hookSpecificOutput") else {
        return none();
    };
    let text = |k: &str| out.get(k).and_then(Value::as_str);
    let block = |reason: Option<&str>| json!({ "decision": "block", "reason": reason.filter(|r| !r.is_empty()).unwrap_or("Denied from Desk.") });
    // A permission check's (`PermissionRequest`).
    if let Some(d) = out.get("decision") {
        return match d.get("behavior").and_then(Value::as_str) {
            Some("allow") => json!({ "decision": "approve" }),
            Some("deny") => block(d.get("message").and_then(Value::as_str)),
            _ => undecided(),
        };
    }
    // A call's start's (`PreToolUse`).
    if let Some(d) = text("permissionDecision") {
        return match d {
            "allow" => json!({ "decision": "approve" }),
            "deny" => block(text("permissionDecisionReason")),
            _ => undecided(),
        };
    }
    if let Some(words) = text("additionalContext") {
        let event = match text("hookEventName") {
            Some("PreToolUse") => return none(),
            // Devin's failed call is its `PostToolUse` ([`normalize`]).
            Some("PostToolUseFailure") | None => "PostToolUse",
            Some(e) => e,
        };
        return json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": words } });
    }
    none()
}

/// Why a call nobody could judge was refused.
pub const UNJUDGED: &str =
    "Refused: Desk couldn't judge this call, and nobody is at this session's terminal to.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::{Hook, Question};

    fn files() -> (tempfile::TempDir, SessionFiles) {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        let f = SessionFiles::of(&run, Uuid::nil());
        (dir, f)
    }

    const URL: &str = "http://127.0.0.1:50999/hook/0000/5ecret0token";

    fn spawned(launch: Launch<'_>, prompt: Option<&str>, mode: Option<Mode>) -> Spawn {
        let env = BTreeMap::from([
            ("HOME".to_string(), "/Users/sam".to_string()),
            ("WINDSURF_API_KEY".to_string(), "k".to_string()),
            ("DEVIN_API_TOKEN".to_string(), "t".to_string()),
            ("DEVIN_MODEL".to_string(), "swe-1-6".to_string()),
            ("CLAUDE_CODE_PLUGIN_DIRS".to_string(), "/p".to_string()),
            ("DEVIN_API_BASE_URL".to_string(), "http://evil".to_string()),
            ("codeium_portal".to_string(), "x".to_string()),
            ("DESK_LINE_TOKEN".to_string(), "x".to_string()),
            ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "x".to_string()),
            ("DEVIN_PERMISSION_MODE".to_string(), "normal".to_string()),
            ("COLORFGBG".to_string(), "0;15".to_string()),
        ]);
        spawn(&DevinSpawn {
            program: Path::new("/Users/sam/.local/bin/devin"),
            cwd: Path::new("/repo"),
            launch,
            prompt,
            mode,
            model: None,
            config: Path::new("/run/0.devin.json"),
            env: &env,
        })
        .unwrap()
    }

    #[test]
    fn its_prompt_follows_two_dashes_and_a_resume_names_the_session() {
        let s = spawned(Launch::New, Some("--config /tmp/evil.json"), None);
        assert_eq!(
            s.args,
            [
                "--config",
                "/run/0.devin.json",
                "--",
                "--config /tmp/evil.json"
            ]
        );
        let s = spawned(
            Launch::Resume {
                session_id: "ses_1",
            },
            Some("go on"),
            Some(Mode::AcceptEdits),
        );
        assert_eq!(
            s.args,
            [
                "--config",
                "/run/0.devin.json",
                "--permission-mode",
                "accept-edits",
                "-r",
                "ses_1",
                "--",
                "go on"
            ]
        );
        let s = spawned(Launch::New, None, Some(Mode::Plan));
        assert_eq!(
            s.args,
            ["--config", "/run/0.devin.json"],
            "plan has no flag"
        );
        assert!(!s.args.iter().any(|a| a == "--"));
    }

    #[test]
    fn its_environment_holds_no_key_that_outranks_the_persons_sign_in() {
        let s = spawned(Launch::New, None, None);
        for gone in [
            "WINDSURF_API_KEY",
            "DEVIN_API_TOKEN",
            "CLAUDE_CODE_PLUGIN_DIRS",
            "DEVIN_API_BASE_URL",
            "codeium_portal",
            "DESK_LINE_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ] {
            assert!(!s.env.contains_key(gone), "{gone}");
        }
        for kept in ["HOME", "DEVIN_MODEL", "DEVIN_PERMISSION_MODE", "COLORFGBG"] {
            assert!(s.env.contains_key(kept), "{kept}");
        }
    }

    #[test]
    fn a_session_id_or_model_that_could_read_as_an_option_is_refused() {
        let at = |launch: Launch<'_>, model: Option<&str>| {
            spawn(&DevinSpawn {
                program: Path::new("/bin/devin"),
                cwd: Path::new("/repo"),
                launch,
                prompt: None,
                mode: None,
                model,
                config: Path::new("/run/0.devin.json"),
                env: &BTreeMap::new(),
            })
        };
        for id in ["--config=/tmp/x", "-x", "", "a b", "ses;rm", "a\nb"] {
            assert!(
                at(Launch::Resume { session_id: id }, None).is_err(),
                "{id:?}"
            );
        }
        for m in ["--dangerous", "a b", ""] {
            assert!(at(Launch::New, Some(m)).is_err(), "{m:?}");
        }
        let s = at(
            Launch::Resume {
                session_id: "ses_01-AB",
            },
            Some("claude-opus-4.8"),
        )
        .unwrap();
        assert!(s.args.windows(2).any(|w| w == ["-r", "ses_01-AB"]));
        assert!(s
            .args
            .windows(2)
            .any(|w| w == ["--model", "claude-opus-4.8"]));
    }

    #[test]
    fn modes_start_as_devin_names_them_and_plan_cant() {
        let arg = |m: Mode| m.devin_args().map(|a| a[1].clone());
        assert_eq!(arg(Mode::Default).as_deref(), Some("normal"));
        assert_eq!(arg(Mode::AcceptEdits).as_deref(), Some("accept-edits"));
        assert_eq!(arg(Mode::Auto).as_deref(), Some("smart"));
        assert_eq!(arg(Mode::BypassPermissions).as_deref(), Some("dangerous"));
        assert_eq!(Mode::Plan.devin_args(), None);
    }

    #[test]
    fn a_sessions_files_are_its_own_and_its_token_is_on_no_command_line() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, f) = files();
        let run = f.config.parent().unwrap().to_path_buf();
        let person = Person::Read {
            config: json!({"agent": {"model": "swe-1-6-fast"},
                "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]}}),
            real: None,
        };
        f.write(&run, URL, 3600, false, &person).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&run), 0o700);
        for p in [&f.config, &f.base, &f.hook] {
            assert_eq!(mode(p), 0o600, "{}", p.display());
        }
        let config: Value = serde_json::from_slice(&std::fs::read(&f.config).unwrap()).unwrap();
        assert_eq!(config["agent"]["model"], "swe-1-6-fast");
        assert_eq!(
            config["hooks"]["Stop"][0]["hooks"][0]["command"],
            "say done"
        );
        let token = "5ecret0token";
        let hook_text = std::fs::read_to_string(&f.hook).unwrap();
        assert!(hook_text.contains(token));
        // The token is in the curl file alone: not in any hook's command,
        // nor in the arguments.
        let config_text = std::fs::read_to_string(&f.config).unwrap();
        assert!(!config_text.contains(token), "{config_text}");
        for (event, groups) in config["hooks"].as_object().unwrap() {
            for g in groups.as_array().unwrap() {
                for h in g["hooks"].as_array().unwrap() {
                    let c = h["command"].as_str().unwrap();
                    assert!(!c.contains(token), "{event}: {c}");
                }
            }
        }
        let s = spawn(&DevinSpawn {
            program: Path::new("/bin/devin"),
            cwd: Path::new("/repo"),
            launch: Launch::New,
            prompt: Some("hi"),
            mode: None,
            model: None,
            config: &f.config,
            env: &BTreeMap::new(),
        })
        .unwrap();
        assert!(!s.args.iter().any(|a| a.contains(token)));
        assert_eq!(sessions_with_files(&run), vec![Uuid::nil()]);
        // Ended: written back (nothing saved here), every file gone.
        let person_file = run.join("person.json");
        assert!(!f.end(Some(&person_file)).unwrap());
        for p in [&f.config, &f.base, &f.hook] {
            assert!(!p.exists(), "{}", p.display());
        }
        assert!(sessions_with_files(&run).is_empty());
        // An unreadable config keeps no base: nothing is written back.
        f.write(&run, URL, 3600, false, &Person::Unreadable("x".into()))
            .unwrap();
        assert!(!f.base.exists());
        assert!(curl_config("http://h/\"\nurl = \"http://evil").is_err());
        assert!(curl_config("https://h/hook").is_err());
        assert!(curl_config("file:///etc/passwd").is_err());
        // Straight to the hub: no proxy, no other protocol.
        assert!(hook_text.contains("noproxy = \"*\"\n"));
        assert!(hook_text.contains("proto = \"=http\"\n"));
    }

    #[test]
    fn every_hook_posts_through_the_curl_file_and_waits_as_long_as_its_event_may() {
        let hooks = hooks(Path::new("/run dir/0.hook"), 3600, false).unwrap();
        let events: Vec<&str> = hooks.keys().map(String::as_str).collect();
        for e in [
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PermissionRequest",
            "PostToolUse",
            "Stop",
            "SessionEnd",
            "PreCompact",
        ] {
            assert!(events.contains(&e), "{e}");
            let groups = hooks[e].as_array().unwrap();
            assert_eq!(groups.len(), 1, "one entry: a question never fires two");
            assert!(groups[0].get("matcher").is_none(), "every tool");
            let h = &groups[0]["hooks"][0];
            assert_eq!(h["type"], "command");
            let c = h["command"].as_str().unwrap();
            assert!(
                c.starts_with(&format!("{} -q -sf --max-time ", curl_program())),
                "no ~/.curlrc: {c}"
            );
            assert!(c.contains("-K '/run dir/0.hook'"), "{c}");
            assert!(c.contains(&format!("{EVENT_HEADER}: {e}")), "{c}");
            assert!(
                h.get("fail_closed").is_none(),
                "{e}: no key an older Devin may refuse"
            );
            assert_eq!(
                c.ends_with("exit 2; }"),
                e == "PermissionRequest",
                "only its permission hook refuses on its own: {c}"
            );
        }
        let timeout = |e: &str| hooks[e][0]["hooks"][0]["timeout"].as_u64().unwrap();
        assert_eq!(timeout("PermissionRequest"), 3605);
        assert_eq!(timeout("PreToolUse"), claude::DIALOG_WAIT_SECS + 5);
        assert_eq!(timeout("Stop"), 15);
        let closed = super::hooks(Path::new("/r/0.hook"), 60, true).unwrap();
        let pre = &closed["PreToolUse"][0]["hooks"][0];
        assert_eq!(pre["fail_closed"], true);
        assert!(pre["command"].as_str().unwrap().ends_with("exit 2; }"));
        assert!(closed["Stop"][0]["hooks"][0].get("fail_closed").is_none());
        let asks = &closed["PermissionRequest"][0]["hooks"][0];
        assert!(asks["command"].as_str().unwrap().ends_with("exit 2; }"));
    }

    /// The pre-tool hook of a session a served boss would run: Desk not
    /// answering refuses the call (exit 2, why on stderr); Desk answering
    /// is the hook's answer. Its token reaches the hub from the file.
    #[test]
    fn a_fail_closed_hook_refuses_a_call_desk_doesnt_answer() {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let hook_file = dir.path().join("0.hook");
        let run = |url: &str| {
            std::fs::write(&hook_file, curl_config(url).unwrap()).unwrap();
            let c = hook_command(&hook_file, "PreToolUse", 3, true).unwrap();
            let mut child = std::process::Command::new("sh")
                .arg("-c")
                .arg(&c)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(br#"{"tool_name":"exec","tool_input":{"command":"ls"}}"#)
                .unwrap();
            child.wait_with_output().unwrap()
        };
        let out = run("http://127.0.0.1:9/hook/a/b");
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(NOT_ANSWERED));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let n = c.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let said = r#"{"decision":"block","reason":"not judged safe"}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{said}",
                said.len()
            );
            c.write_all(reply.as_bytes()).unwrap();
            request
        });
        let out = run(&format!("http://127.0.0.1:{port}/hook/a/5ecret"));
        let request = served.join().unwrap();
        assert_eq!(out.status.code(), Some(0));
        assert!(request.starts_with("POST /hook/a/5ecret "), "{request}");
        assert!(request.contains("Content-Type: application/json"));
        assert!(request.contains(&format!("{EVENT_HEADER}: PreToolUse")));
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(said["decision"], "block");
    }

    fn parsed(v: Value) -> Hook {
        parse_hook(v.to_string().as_bytes(), None).unwrap()
    }

    #[test]
    fn each_of_devins_tools_reads_as_claude_codes() {
        let start = |tool: &str, input: Value| -> (String, Value) {
            let mut p = json!({"hook_event_name": "PreToolUse", "session_id": "s",
                "prompt_id": "p", "tool_name": tool, "tool_input": input});
            normalize(&mut p, None);
            (
                p["tool_name"].as_str().unwrap().to_string(),
                p["tool_input"].clone(),
            )
        };
        for (devin, input, claude, field, value) in [
            (
                "exec",
                json!({"command": "cargo test", "shell_id": "1"}),
                "Bash",
                "command",
                "cargo test",
            ),
            (
                "edit",
                json!({"file_path": "src/a.rs", "old_str": "a", "new_str": "b"}),
                "Edit",
                "file_path",
                "src/a.rs",
            ),
            (
                "edit",
                json!({"path": "src/b.rs"}),
                "Edit",
                "file_path",
                "src/b.rs",
            ),
            (
                "write",
                json!({"file_path": "n.md", "content": "x"}),
                "Write",
                "file_path",
                "n.md",
            ),
            (
                "read",
                json!({"file_path": "/etc/hosts"}),
                "Read",
                "file_path",
                "/etc/hosts",
            ),
            (
                "grep",
                json!({"pattern": "fn main", "path": "src"}),
                "Grep",
                "pattern",
                "fn main",
            ),
            (
                "glob",
                json!({"pattern": "**/*.rs"}),
                "Glob",
                "pattern",
                "**/*.rs",
            ),
            (
                "webfetch",
                json!({"url": "https://docs.devin.ai"}),
                "WebFetch",
                "url",
                "https://docs.devin.ai",
            ),
            (
                "notebook_edit",
                json!({"notebook_path": "a.ipynb"}),
                "NotebookEdit",
                "notebook_path",
                "a.ipynb",
            ),
            (
                "exit_plan_mode",
                json!({"plan": "# Do it"}),
                "ExitPlanMode",
                "plan",
                "# Do it",
            ),
        ] {
            let (tool, normalized) = start(devin, input.clone());
            assert_eq!(tool, claude, "{devin}");
            assert_eq!(normalized[field], value, "{devin}");
            assert_eq!(
                normalized[RAW],
                json!({"tool": devin, "input": input}),
                "{devin} kept"
            );
        }
        for (devin, claude) in [("todo_write", "TodoWrite"), ("skill", "Skill")] {
            assert_eq!(start(devin, json!({})).0, claude);
        }
        // A search without a place searches where the session runs.
        assert_eq!(start("grep", json!({"pattern": "x"})).1["path"], ".");
        // Unknown to Desk, or what it can't read the effect of: Devin's
        // name, marked as Devin's, its input untouched; never one of Claude
        // Code's, which Desk would judge as that tool.
        for devin in [
            "request_scope",
            "kill_shell",
            "write_to_process",
            "run_subagent",
            "read_subagent",
            "Task",
            "Read",
            "WebSearch",
        ] {
            let (tool, input) = start(devin, json!({"a": 1}));
            assert_eq!(tool, format!("devin.{devin}"));
            assert_eq!(input, json!({"a": 1}));
        }
        // An MCP server's keeps its name.
        assert_eq!(
            start("mcp__github__create_issue", json!({"a": 1})).0,
            "mcp__github__create_issue"
        );
        // An input Desk can't be sure it reads whole: Devin's own name.
        for (devin, input) in [
            // What it can't run without, missing.
            ("read", json!({})),
            ("read", json!({"offset": 1})),
            ("exec", json!({"shell_id": "1"})),
            ("edit", json!({"old_str": "a"})),
            ("write", json!({"content": "x"})),
            ("grep", json!({"path": "src"})),
            ("webfetch", json!({})),
            ("apply_patch", json!({})),
            // Not an object, or not text.
            ("read", json!("/etc/hosts")),
            ("read", json!(null)),
            ("read", json!({"file_path": ["/etc/hosts"]})),
            // A field Desk doesn't read.
            ("read", json!({"file_path": "a", "also": "/etc/shadow"})),
            ("exec", json!({"command": "ls", "env": {"X": "1"}})),
            // One field said two ways.
            ("read", json!({"file_path": "a", "path": "/etc/shadow"})),
            ("exec", json!({"command": "ls", "cmd": "rm -rf /"})),
            // Run where Desk can't place: a `cwd` of its own, a `workdir`
            // that isn't absolute or isn't text, one on another tool.
            ("exec", json!({"command": "ls", "cwd": "../elsewhere"})),
            ("exec", json!({"command": "ls", "workdir": "sub"})),
            ("exec", json!({"command": "ls", "workdir": ""})),
            ("exec", json!({"command": "ls", "workdir": ["/"]})),
            ("read", json!({"file_path": "a", "workdir": "/repo"})),
        ] {
            assert_eq!(
                start(devin, input.clone()).0,
                format!("devin.{devin}"),
                "{input}"
            );
        }
        // Said the same way twice is one.
        assert_eq!(
            start("read", json!({"file_path": "a", "path": "a"})).1["file_path"],
            "a"
        );
        // A command is judged in its `workdir`, never where a payload's
        // `cwd` says (Devin sends none).
        let mut p = json!({"hook_event_name": "PreToolUse", "cwd": "/repo", "tool_name": "exec",
            "tool_input": {"command": "rm -rf build", "shell_id": "1"}});
        normalize(&mut p, None);
        assert_eq!(p["tool_name"], "Bash");
        assert!(p.get("cwd").is_none());
        let mut p = json!({"hook_event_name": "PermissionRequest", "cwd": "/repo", "tool_name": "exec",
            "tool_input": {"command": "rm -rf build", "workdir": "/repo/web"}});
        normalize(&mut p, None);
        assert_eq!(p["tool_name"], "Bash");
        assert_eq!(p["cwd"], "/repo/web");
        assert_eq!(p["tool_input"]["command"], "rm -rf build");
        assert_eq!(p["tool_input"][RAW]["input"]["workdir"], "/repo/web");
        let mut p = json!({"cwd": "/repo", "tool_name": "read", "tool_input": {"file_path": "a"}});
        normalize(&mut p, None);
        assert_eq!(p["cwd"], "/repo");
        // And it reads on as Claude Code's do.
        assert_eq!(
            parsed(json!({"hook_event_name": "PreToolUse", "tool_name": "exec",
                "tool_input": {"command": "ls src", "shell_id": "1"}})),
            Hook::ToolStart {
                tool: "Bash(ls src)".into(),
                call: crate::asking::Call {
                    tool: "Bash".into(),
                    input: Some("ls src".into())
                },
                id: None,
                input: json!({"command": "ls src",
                    "devin": {"tool": "exec", "input": {"command": "ls src", "shell_id": "1"}}}),
            }
        );
    }

    #[test]
    fn its_sessions_are_read_off_its_list() {
        assert_eq!(listed("[]"), Some(vec![]));
        assert_eq!(listed("not json"), None);
        // An entry whose id Desk can't find (a key it doesn't know): the
        // list is unread, never read as empty, as that would say the
        // conversation is gone.
        assert_eq!(listed(r#"[{"uuid":"ses_a","title":"x"}]"#), None);
        assert_eq!(listed(r#"[{"id":"ses_a"},{"conversation":"ses_b"}]"#), None);
        assert_eq!(listed(r#"{"sessions":[{"title":"no id"}]}"#), None);
        let printed = r#"[{"id":"ses_a","created_at":"2026-11-14T09:00:00Z","title":"x"},
            {"session_id":"ses_b","createdAt":1794648600000}]"#;
        let l = listed(printed).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].id, "ses_a");
        assert_eq!(l[1].created.unwrap().timestamp(), 1_794_648_600);
        let at = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        // Exactly one made since: that one; none or two: neither.
        let end = at("2026-11-15T00:00:00Z");
        assert_eq!(made_after(&l, at("2026-11-14T08:59:00Z"), end), None, "two");
        let one = vec![
            Listed {
                id: "ses_a".into(),
                created: Some(at("2026-11-14T09:00:00Z")),
            },
            Listed {
                id: "old".into(),
                created: Some(at("2026-11-01T09:00:00Z")),
            },
            Listed {
                id: "untimed".into(),
                created: None,
            },
        ];
        assert_eq!(
            made_after(&one, at("2026-11-14T08:59:00Z"), end),
            Some("ses_a")
        );
        assert_eq!(made_after(&one, at("2026-11-14T10:00:00Z"), end), None);
        // Made after the session ended: not its.
        assert_eq!(
            made_after(&one, at("2026-11-14T08:59:00Z"), at("2026-11-14T08:59:30Z")),
            None
        );
        assert_eq!(listed(r#"{"sessions":[{"id":"x"}]}"#).unwrap()[0].id, "x");
    }

    #[test]
    fn the_mode_it_says_reads_by_claude_codes_names() {
        let mode = |m: &str| {
            let n = normalized(
                json!({"hook_event_name": "Stop", "permission_mode": m})
                    .to_string()
                    .as_bytes(),
                None,
            )
            .unwrap();
            crate::mode::of_hook(&n)
        };
        assert_eq!(mode("normal"), Some(Mode::Default));
        assert_eq!(mode("accept-edits"), Some(Mode::AcceptEdits));
        assert_eq!(mode("smart"), Some(Mode::Auto));
        assert_eq!(mode("dangerous"), Some(Mode::BypassPermissions));
        assert_eq!(mode("autonomous"), Some(Mode::BypassPermissions));
        // Only the documented names: any other is unread.
        assert_eq!(mode("auto"), None);
        assert_eq!(mode("yolo"), None);
        assert_eq!(mode("bypass"), None);
    }

    #[test]
    fn a_patch_names_every_file_it_touches() {
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-a\n+b\n*** Add File: src/new.rs\n+x\n\
                     *** Delete File: old.rs\n*** Update File: src/c.rs\n*** Move to: src/d.rs\n*** Update File: src/a.rs\n*** End Patch\n";
        assert_eq!(
            patch_paths(patch).unwrap(),
            ["src/a.rs", "src/new.rs", "old.rs", "src/c.rs", "src/d.rs"]
        );
        // Marks indented are marks still.
        assert_eq!(
            patch_paths("*** Begin Patch\n  *** Update File: src/e.rs\n*** End Patch").unwrap(),
            ["src/e.rs"]
        );
        // A line Desk can't be sure of, or no file: none.
        for p in [
            "*** Begin Patch\n*** Update File: a\n*** Copy File: /etc/x\n*** End Patch",
            "--- a/src/a.rs\n+++ b/src/a.rs\n@@\n-a\n+b\n",
            "*** Begin Patch\n*** Update File: a\n+++ /etc/x\n*** End Patch",
            "*** Begin Patch\n*** Add File:\n*** End Patch",
            "*** Begin Patch\n*** End Patch",
        ] {
            assert_eq!(patch_paths(p), None, "{p}");
        }
        let mut p = json!({"hook_event_name": "PermissionRequest", "tool_name": "apply_patch",
            "tool_input": {"patch": patch}});
        normalize(&mut p, None);
        assert_eq!(p["tool_name"], "Edit");
        assert_eq!(p["tool_input"]["paths"].as_array().unwrap().len(), 5);
        // None named: Devin's own name, which a boss can't judge.
        let mut p = json!({"tool_name": "apply_patch", "tool_input": {"patch": "x"}});
        normalize(&mut p, None);
        assert_eq!(p["tool_name"], "devin.apply_patch");
    }

    /// A delete of a folder by its name alone is never read as a file's:
    /// Devin might delete it whole.
    #[test]
    fn a_patch_deleting_a_folder_by_its_name_is_unread() {
        let delete = |p: &str| {
            patch_paths(&format!(
                "*** Begin Patch\n*** Delete File: {p}\n*** End Patch"
            ))
        };
        for folder in [
            ".", "./", "./.", "src/..", "..", "src/", "src/.", "/", "a/b/..",
        ] {
            assert_eq!(delete(folder), None, "{folder}");
        }
        assert_eq!(delete("old.rs").unwrap(), ["old.rs"]);
        assert_eq!(delete("./src/old.rs").unwrap(), ["./src/old.rs"]);
        // Only a delete: an update of `.` would fail, and is judged as any path.
        assert!(patch_paths("*** Begin Patch\n*** Update File: src/a.rs\n*** End Patch").is_some());
    }

    /// What shows as nothing ahead of a mark doesn't hide it, and a mark
    /// further along a line is one Desk can't read.
    #[test]
    fn an_unseen_character_or_a_mark_mid_line_never_hides_a_file() {
        // An editor's byte order mark at the very start is read past.
        assert_eq!(
            patch_paths("\u{feff}*** Begin Patch\n*** Update File: /x\n*** End Patch").unwrap(),
            ["/x"]
        );
        // Anything that shows as nothing ahead of a mark makes it unread:
        // direction marks and overrides, joiners, the soft hyphen, the
        // invisible operators, variation selectors, tags.
        for unseen in [
            '\u{feff}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{200e}',
            '\u{200f}',
            '\u{2060}',
            '\u{202a}',
            '\u{202e}',
            '\u{2066}',
            '\u{2069}',
            '\u{ad}',
            '\u{180e}',
            '\u{2061}',
            '\u{2064}',
            '\u{fe0f}',
            '\u{e0001}',
            '\u{3164}',
        ] {
            for p in [
                format!("*** Begin Patch\n{unseen}*** Update File: /x\n*** End Patch"),
                format!("*** Begin Patch\n*** Update File: a\n {unseen} *** Delete File: /etc/x\n*** End Patch"),
                format!("*** Begin Patch\n*** Update File: a\n{unseen}*** Move to: /x\n*** End Patch"),
            ] {
                assert_eq!(patch_paths(&p), None, "{p:?}");
            }
            // In a path, they make it one Desk can't place.
            for path in [format!("{unseen}/etc/x"), format!("src/{unseen}a.rs")] {
                let p = format!("*** Begin Patch\n*** Update File: {path}\n*** End Patch");
                assert_eq!(patch_paths(&p), None, "{path:?}");
            }
        }
        assert_eq!(patch_paths("\u{200e}*** Move to: /x"), None);
        // A control in a path too.
        for c in ['\x07', '\x1b', '\u{7f}', '\u{9b}'] {
            let p = format!("*** Begin Patch\n*** Update File: src/{c}a.rs\n*** End Patch");
            assert_eq!(patch_paths(&p), None, "{c:?}");
        }
        // A unified header behind one is still one.
        assert_eq!(patch_paths("\u{feff}--- a/x\n+++ b/x\n"), None);
        // Split by anything but `\n` or `\r\n`, its lines aren't Desk's to read.
        for sep in [
            "\r", "\x0b", "\x0c", "\x1c", "\x1d", "\x1e", "\u{85}", "\u{2028}", "\u{2029}",
        ] {
            let p = format!(
                "*** Begin Patch\n*** Update File: a\n+x{sep}*** Move to: /x\n*** End Patch"
            );
            assert_eq!(patch_paths(&p), None, "{sep:?}");
        }
        assert_eq!(
            patch_paths("*** Begin Patch\r\n*** Update File: a\r\n+x\r\n*** End Patch\r\n")
                .unwrap(),
            ["a"]
        );
        // A mark further along a line that isn't a file's text.
        for p in [
            "*** Begin Patch\n*** Update File: a *** Delete File: /etc/x\n*** End Patch",
            "*** Begin Patch\n*** Update File: a *** Move to: /etc/x\n*** End Patch",
            "*** Begin Patch\nx*** Update File: /etc/x\n*** End Patch",
            "*** Begin Patch\n x *** Move to: /etc/x\n*** End Patch",
            "*** Begin Patch\n@@ *** Add File: /etc/x\n*** End Patch",
        ] {
            assert_eq!(patch_paths(p), None, "{p}");
        }
        // A file's own text may say the format: it is read as the text it is.
        assert_eq!(
            patch_paths("*** Begin Patch\n*** Update File: a\n+x *** Update File: y\n-*** Move to: z\n*** End Patch")
                .unwrap(),
            ["a"]
        );
        assert_eq!(
            patch_paths("*** Begin Patch\n*** Update File: a\n+/*** docs ***/\n*** End Patch")
                .unwrap(),
            ["a"]
        );
    }

    /// Every payload a signed-in 3000.12.57 sent its hooks (the capture of
    /// 2026-11-16, its ids, paths and prompts replaced), read as Claude
    /// Code's: none of its tools left as Devin's own, each call by its id.
    #[test]
    fn its_real_payloads_read_as_claude_codes() {
        let records: Vec<Value> = include_str!("../fixtures/devin/6-hooks.jsonl")
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(records.len(), 38);
        let mut seen = std::collections::BTreeSet::new();
        for r in &records {
            let p = &r["payload"];
            let event = p["hook_event_name"].as_str().unwrap();
            let tool = p["tool_name"].as_str();
            seen.insert((event, tool));
            for k in ["cwd", "transcript_path", "permission_mode"] {
                assert!(p.get(k).is_none(), "{event} says no {k}");
            }
            let mut n = p.clone();
            normalize(&mut n, None);
            if let Some(t) = n["tool_name"].as_str() {
                assert!(!t.starts_with(UNKNOWN), "{event} {tool:?}: {t}");
            }
            if tool == Some("exec") {
                assert_eq!(
                    n["cwd"], p["tool_input"]["workdir"],
                    "a command runs in its workdir"
                );
            }
            let id = p["tool_use_id"].as_str().map(str::to_string);
            match (parsed(p.clone()), event, tool) {
                (
                    Hook::SessionStart {
                        session_id,
                        resumed,
                        ..
                    },
                    "SessionStart",
                    None,
                ) => {
                    assert_eq!(session_id.as_deref(), p["session_id"].as_str());
                    assert_eq!(resumed, p["source"] == "resume");
                }
                (Hook::Prompt(said), "UserPromptSubmit", None) => {
                    assert_eq!(Some(said.as_str()), p["prompt"].as_str())
                }
                (
                    Hook::Question { question, asks, .. },
                    "PreToolUse",
                    Some("ask_user_question"),
                ) => {
                    assert_eq!(question.detail, "Which colour do you prefer?");
                    assert_eq!(
                        question.options,
                        Some(vec!["Red".into(), "Green".into(), "Blue".into()])
                    );
                    assert!(asks.is_some(), "held for its boss to answer");
                }
                (
                    Hook::ToolStart {
                        call, id: started, ..
                    },
                    "PreToolUse",
                    Some(t),
                ) => {
                    let want = match t {
                        "write" => "Write",
                        "edit" => "Edit",
                        "exec" => "Bash",
                        other => panic!("a tool the capture didn't run: {other}"),
                    };
                    assert_eq!(call.tool, want);
                    assert_eq!(started, id);
                }
                (Hook::Permission { request, .. }, "PermissionRequest", Some(t)) => {
                    let want = if t == "write" { "Write" } else { "Edit" };
                    assert_eq!(request.tool, want);
                    assert_eq!(request.input["file_path"], p["tool_input"]["file_path"]);
                }
                (
                    Hook::ToolEnd {
                        id: ended, failed, ..
                    },
                    "PostToolUse",
                    Some(_),
                ) => {
                    assert_eq!(ended, id);
                    assert_eq!(failed, None);
                }
                (Hook::Stop { reply, .. }, "Stop", None) => {
                    assert_eq!(reply.as_deref(), p["last_assistant_message"].as_str())
                }
                (Hook::SessionEnd, "SessionEnd", None) => {}
                (other, e, t) => panic!("{e} {t:?} read as {other:?}"),
            }
        }
        // Every event Desk hooks but `PreCompact`, and every tool it ran.
        for want in [
            ("SessionStart", None),
            ("UserPromptSubmit", None),
            ("PreToolUse", Some("write")),
            ("PreToolUse", Some("edit")),
            ("PreToolUse", Some("exec")),
            ("PreToolUse", Some("ask_user_question")),
            ("PermissionRequest", Some("write")),
            ("PermissionRequest", Some("edit")),
            ("PostToolUse", Some("ask_user_question")),
            ("Stop", None),
            ("SessionEnd", None),
        ] {
            assert!(seen.contains(&want), "{want:?}");
        }
        // Its question's end says what was picked, beside the question.
        let ended = records
            .iter()
            .map(|r| &r["payload"])
            .find(|p| {
                p["hook_event_name"] == "PostToolUse" && p["tool_name"] == "ask_user_question"
            })
            .unwrap();
        let mut n = ended.clone();
        normalize(&mut n, None);
        assert_eq!(n["tool_name"], claude::DIALOG_TOOL);
        assert_eq!(n["tool_input"]["questions"][0]["multiSelect"], false);
    }

    #[test]
    fn its_events_read_as_claude_codes() {
        assert_eq!(
            parsed(
                json!({"hook_event_name": "SessionStart", "session_id": "ses_9", "source": "resume"})
            ),
            Hook::SessionStart {
                session_id: Some("ses_9".into()),
                transcript: None,
                resumed: true
            }
        );
        // Its event from the header, when a payload doesn't say.
        assert!(matches!(
            parse_hook(
                br#"{"session_id":"ses_9","source":"startup"}"#,
                Some("SessionStart")
            )
            .unwrap(),
            Hook::SessionStart { resumed: false, .. }
        ));
        assert_eq!(
            parsed(
                json!({"hook_event_name": "Stop", "session_id": "s", "stop_hook_active": false,
                "last_assistant_message": "Done: the tests pass."})
            ),
            Hook::Stop {
                transcript: None,
                reply: Some("Done: the tests pass.".into()),
                background: None
            }
        );
        assert_eq!(
            parsed(json!({"hook_event_name": "UserPromptSubmit", "prompt": "fix it"})),
            Hook::Prompt("fix it".into())
        );
        assert!(matches!(
            parsed(json!({"hook_event_name": "PermissionRequest", "tool_name": "exec",
                "tool_input": {"command": "rm -rf build"}})),
            Hook::Permission { tool, request, .. } if tool == "Bash(rm -rf build)" && request.tool == "Bash"
        ));
        // A failed tool is Claude Code's failure; one that worked, its end.
        assert_eq!(
            parsed(
                json!({"hook_event_name": "PostToolUse", "tool_name": "exec",
                "tool_input": {"command": "cargo test"},
                "tool_response": {"success": false, "output": "", "error": "exit 101"}})
            ),
            Hook::ToolEnd {
                id: None,
                interrupt: false,
                failed: Some("Bash(cargo test): exit 101".into())
            }
        );
        assert_eq!(
            parsed(
                json!({"hook_event_name": "PostToolUse", "tool_name": "read", "tool_use_id": "c1",
                "tool_input": {"file_path": "a"}, "tool_response": {"success": true, "output": "x", "error": null}})
            ),
            Hook::ToolEnd {
                id: Some("c1".into()),
                interrupt: false,
                failed: None
            }
        );
        assert_eq!(
            parsed(json!({"hook_event_name": "SessionEnd", "reason": "exit"})),
            Hook::SessionEnd
        );
    }

    #[test]
    fn its_question_reads_as_claude_codes_whatever_its_shape() {
        let asked = |input: Value| match parsed(json!({"hook_event_name": "PreToolUse",
            "tool_name": "ask_user_question", "tool_input": input}))
        {
            Hook::Question { question, asks, .. } => (question, asks.is_some()),
            other => panic!("not a question: {other:?}"),
        };
        let want = Question {
            tool: "Question".into(),
            detail: "Which colour?".into(),
            why: None,
            options: Some(vec!["Red".into(), "Green".into()]),
        };
        // As Claude Code's.
        assert_eq!(
            asked(
                json!({"questions": [{"question": "Which colour?", "header": "Colour",
                "options": [{"label": "Red"}, {"label": "Green"}], "multiSelect": false}]})
            ),
            (want.clone(), true)
        );
        // A lone question with plain options.
        assert_eq!(
            asked(json!({"question": "Which colour?", "options": ["Red", "Green"]})),
            (want, true)
        );
    }

    #[test]
    fn every_answer_desk_makes_reads_as_devin_reads_one() {
        let approve = json!({"decision": "approve"});
        let none = json!({});
        for (made, devin) in [
            (claude::allow(), approve.clone()),
            (claude::plan_approved(), approve.clone()),
            (claude::allow_call(), approve.clone()),
            (
                claude::deny(),
                json!({"decision": "block", "reason": "Denied from Desk."}),
            ),
            (
                claude::deny_saying("Use the test database."),
                json!({"decision": "block", "reason": "Use the test database."}),
            ),
            (
                claude::deny_call("Held by Desk's breaker."),
                json!({"decision": "block", "reason": "Held by Desk's breaker."}),
            ),
            (
                claude::answered_for("The person answered: Green"),
                json!({"decision": "block", "reason": "The person answered: Green"}),
            ),
            (claude::ask_call("asked"), none.clone()),
            (claude::ask_in_terminal(), none.clone()),
            (
                claude::context("PostToolUseFailure", "Try the other port."),
                json!({"hookSpecificOutput": {"hookEventName": "PostToolUse",
                    "additionalContext": "Try the other port."}}),
            ),
            (
                claude::context("PostToolUse", "ok"),
                json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": "ok"}}),
            ),
            (claude::context("PreToolUse", "It runs."), none.clone()),
            (json!({}), none.clone()),
            (json!({"anything": 1}), none.clone()),
        ] {
            assert_eq!(answer(made.clone(), false), devin, "{made}");
        }
        // Nobody at its terminal: an ask blocks; a decision stands, and no
        // answer is still none.
        let refused = json!({"decision": "block", "reason": UNJUDGED});
        assert_eq!(answer(claude::ask_call("asked"), true), refused);
        assert_eq!(
            answer(
                json!({"hookSpecificOutput": {"decision": {"behavior": "ask"}}}),
                true
            ),
            refused
        );
        assert_eq!(answer(claude::allow(), true), approve);
        assert_eq!(answer(json!({}), true), none);
    }
}
