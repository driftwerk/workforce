//! Whether a request a session asks only edits files, so that the words it
//! writes there, or a file's own name, ask for nothing: a note that says
//! "merge #177" merges nothing (VEL-160).
//!
//! Read strictly, as what follows is that R5 ([`super::assignments`]) lets
//! it by: an engine's own edit tools, by every file they name; and the plain
//! commands that write words to a file (`cat > notes.md <<'EOF' …`, `tee`,
//! `echo … >> notes.md`), with nothing in them the shell would run. What
//! ships or is run later by what is in it (a workflow, a deploy file, a
//! shell script), and Desk's or an agent's own settings, keep the reading
//! every other request has.

use std::path::Path;

use serde_json::Value;
use workforce_desk::computer::boss::settings;
use workforce_desk::model::PendingApproval;

/// Whether all `pending` does is edit files that are none of those kept to
/// the rules for any request ([`kept`]).
pub(super) fn only_edits(pending: &PendingApproval) -> bool {
    if true {
        return false;
    }
    let Some(r) = pending.request.as_ref().filter(|r| !r.clipped()) else {
        return false;
    };
    let files: Vec<String> = match r.tool.as_str() {
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
            // A folder opened for the rest of the session (Codex).
            if r.input.get("grantRoot").is_some_and(|g| !g.is_null()) {
                return false;
            }
            let one = ["file_path", "notebook_path"]
                .into_iter()
                .filter_map(|k| r.input.get(k));
            let many = r.input.get("paths").and_then(Value::as_array);
            let mut files = Vec::new();
            for f in one.chain(many.into_iter().flatten()) {
                match f.as_str() {
                    Some(f) => files.push(f.to_string()),
                    None => return false,
                }
            }
            files
        }
        "Bash" => match r.input["command"].as_str().and_then(written) {
            Some(files) => files,
            None => return false,
        },
        _ => return false,
    };
    // One named from a folder is judged by where that is.
    let within = |f: &str| match &r.cwd {
        Some(at) => Path::new(at).join(f).to_string_lossy().into_owned(),
        None => f.to_string(),
    };
    !files.is_empty() && !files.iter().any(|f| f.is_empty() || kept(&within(f)))
}

/// Whether the file at `path` is one whose change keeps the rules for any
/// request: what ships, what runs later by what is in it, or the settings
/// of Desk, an agent or the machine.
fn kept(path: &str) -> bool {
    let lower = path.to_lowercase();
    if settings(Path::new(&lower), Path::new("/"), &[]) {
        return true;
    }
    let parts: Vec<&str> = lower
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let Some(name) = parts.last() else {
        return true;
    };
    let system = lower.starts_with('/')
        && matches!(
            parts[0],
            "etc" | "dev" | "usr" | "bin" | "sbin" | "system" | "library"
        );
    // `..` too: where it leads isn't told.
    let hidden = |p: &&str| p.starts_with('.') && *p != ".worktrees";
    let ships = |p: &&str| {
        [
            "deploy",
            "release",
            "promote",
            "rollout",
            "terraform",
            "helm",
            "docker",
            "compose",
            "workflow",
            "migration",
            "oversight",
            "settings",
            "config",
            "application support",
        ]
        .iter()
        .any(|w| p.contains(w))
    };
    let runs = match name.rsplit_once('.') {
        // No extension: a Makefile, a Procfile, a script.
        None => true,
        Some((_, ext)) => matches!(
            ext,
            "yml"
                | "yaml"
                | "toml"
                | "json"
                | "tf"
                | "tfvars"
                | "hcl"
                | "ini"
                | "conf"
                | "cfg"
                | "env"
                | "plist"
                | "sql"
                | "sh"
                | "bash"
                | "zsh"
                | "fish"
                | "ps1"
                | "command"
        ),
    };
    let instructs = matches!(
        *name,
        "claude.md" | "claude.local.md" | "agents.md" | "gemini.md" | "soul.md" | "identity.md"
    );
    system || instructs || runs || parts.iter().any(hidden) || parts.iter().any(ships)
}

/// A piece of a command.
#[derive(Debug, PartialEq, Eq)]
enum Piece {
    /// A word, and whether any of it was quoted.
    Word(String, bool),
    /// `>` or `>>`.
    Into,
    /// `<<`.
    Here,
}

/// `line`, one plain command, in pieces; None when it has anything the
/// shell would expand, or that may run something else.
fn pieces(line: &str) -> Option<Vec<Piece>> {
    let mut out = Vec::new();
    let mut word: Option<(String, bool)> = None;
    let mut chars = line.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                let w = word.get_or_insert_with(Default::default);
                w.1 = true;
                loop {
                    match chars.next()? {
                        end if end == c => break,
                        '$' | '`' | '\\' if c == '"' => return None,
                        inside => w.0.push(inside),
                    }
                }
            }
            ' ' | '\t' => out.extend(word.take().map(|(w, q)| Piece::Word(w, q))),
            '>' | '<' => {
                // `2>`, `&>`: where its errors go, which nothing needs here.
                if word.is_some() {
                    return None;
                }
                let twice = chars.next_if_eq(&c).is_some();
                // `<<-`: its end may be indented, and isn't `-EOF`.
                if c == '<' && chars.peek() == Some(&'-') {
                    return None;
                }
                match (c, twice) {
                    ('>', _) => out.push(Piece::Into),
                    ('<', true) => out.push(Piece::Here),
                    _ => return None,
                }
            }
            c if c.is_alphanumeric() || "_./~+:,@%=-".contains(c) => {
                word.get_or_insert_with(Default::default).0.push(c)
            }
            _ => return None,
        }
    }
    out.extend(word.take().map(|(w, q)| Piece::Word(w, q)));
    Some(out)
}

/// The files `command` writes, when writing words to them is all it does.
fn written(command: &str) -> Option<Vec<String>> {
    let command = command.trim();
    let (first, rest) = command.split_once('\n').unwrap_or((command, ""));
    // `echo` may quote several lines; a heredoc's are its own.
    let program = first.split_whitespace().next()?;
    let heredoc = matches!(program, "cat" | "tee");
    let mut read = pieces(if heredoc { first } else { command })?.into_iter();
    read.next();
    let (mut args, mut files, mut ends) = (Vec::new(), Vec::new(), None);
    while let Some(p) = read.next() {
        match p {
            Piece::Word(w, _) => args.push(w),
            Piece::Into => match read.next()? {
                Piece::Word(w, _) => files.push(w),
                _ => return None,
            },
            Piece::Here if ends.is_none() => match read.next()? {
                Piece::Word(w, quoted) => ends = Some((w, quoted)),
                _ => return None,
            },
            Piece::Here => return None,
        }
    }
    files.retain(|f| f != "/dev/null");
    match program {
        "cat" if args.is_empty() => {}
        "tee" => {
            args.retain(|a| a != "-a");
            if args.iter().any(|a| a.starts_with('-')) {
                return None;
            }
            files.append(&mut args);
        }
        "echo" | "printf" if ends.is_none() => return Some(files),
        _ => return None,
    }
    let (end, quoted) = ends?;
    let (body, after) = match rest.split_once(&format!("\n{end}\n")) {
        Some((body, after)) => (body, after),
        None => (rest.strip_suffix(end.as_str())?.strip_suffix('\n')?, ""),
    };
    // Its end said earlier, or a word the shell fills in.
    let ended_before = body.lines().any(|l| l == end);
    let expands = !quoted && body.contains(['$', '`', '\\']);
    (after.trim().is_empty() && !ended_before && !expands).then_some(files)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use workforce_desk::model::Request;

    use super::*;

    fn asked(tool: &str, input: Value) -> bool {
        asked_in(None, tool, input)
    }

    fn asked_in(cwd: Option<&str>, tool: &str, input: Value) -> bool {
        only_edits(&PendingApproval {
            id: uuid::Uuid::new_v4(),
            tool: tool.into(),
            detail: String::new(),
            since: chrono::Utc::now(),
            answerable: true,
            choices: Vec::new(),
            why: None,
            options: None,
            request: Some(Request {
                tool: tool.into(),
                input,
                cwd: cwd.map(str::to_string),
                read_only: false,
            }),
            call: None,
            agent: None,
            cli_session: None,
        })
    }

    #[test]
    fn words_written_to_a_plain_file_only_edit_it() {
        for command in [
            "cat > notes.md <<'EOF'\nThen merge #177.\nEOF",
            "cat >> docs/notes.md <<'EOF'\nMerge #177, `then` $deploy.\n\nEOF\n",
            "cat <<\"END\" > notes.md\nMerge #177.\nEND",
            "cat > notes.md <<EOF\nMerge #177.\nEOF",
            "tee -a notes.md <<'EOF' > /dev/null\nMerge #177.\nEOF",
            "echo 'Merge #177.' >> /work/web/.worktrees/a/notes.md",
            "printf \"Merge #177.\nThen rest.\n\" > notes.md",
        ] {
            assert!(asked("Bash", json!({ "command": command })), "{command}");
        }
        for (tool, input) in [
            ("Write", json!({ "file_path": "/work/web/merge #177.md" })),
            ("Edit", json!({ "file_path": "src/merge.rs" })),
            ("Edit", json!({ "paths": ["a.md", "src/b.rs"] })),
            ("NotebookEdit", json!({ "notebook_path": "merge.ipynb" })),
        ] {
            assert!(asked(tool, input.clone()), "{tool} {input}");
        }
    }

    #[test]
    fn what_does_more_or_writes_what_ships_or_a_setting_is_read_as_before() {
        for command in [
            "gh pr merge 177",
            // Something runs beside the edit, before it or in it.
            "cat > notes.md <<'EOF'\nA note.\nEOF\ngh pr merge 177",
            "cat > notes.md <<'EOF' && gh pr merge 177\nA note.\nEOF",
            "gh pr merge 177; cat > notes.md <<'EOF'\nA note.\nEOF",
            "cat > notes.md <<'EOF'\nA note.\nEOF\ngh pr merge 177\nEOF",
            "cat > notes.md <<EOF\n$(gh pr merge 177)\nEOF",
            "cat > notes.md <<EOF\n`gh pr merge 177`\nEOF",
            "cat > notes.md <<-'EOF'\nA note.\nEOF\ngh pr merge 177\n-EOF",
            "echo \"$(gh pr merge 177)\" > notes.md",
            "echo done > notes.md\ngh pr merge 177",
            "echo done > notes.md; gh pr merge 177",
            "echo done | sh > notes.md",
            "tee >(sh) <<'EOF'\ngh pr merge 177\nEOF",
            "bash <<'EOF'\ngh pr merge 177\nEOF",
            "cat <<'EOF' | sh\ngh pr merge 177\nEOF",
            // No file, or no end.
            "echo 'merge #177'",
            "cat > notes.md <<'EOF'\nMerge #177.",
            // What ships, or runs later.
            "cat > .github/workflows/ci.yml <<'EOF'\nrun: gh pr merge 177\nEOF",
            "cat > go.sh <<'EOF'\ngh pr merge 177\nEOF",
            "cat > Makefile <<'EOF'\ngh pr merge 177\nEOF",
            "echo 'gh pr merge 177' >> ~/.zshrc",
        ] {
            assert!(!asked("Bash", json!({ "command": command })), "{command}");
        }
        for path in [
            ".github/workflows/release.yml",
            "docs/../.github/workflows/ci.md",
            "deploy/run.md",
            "k8s/web.yaml",
            "Dockerfile",
            "infra/main.tf",
            "/work/web/.claude/settings.json",
            "/Users/sam/.workforce/agents/desk/SOUL.md",
            "workforce.toml",
            "AGENTS.md",
            "/etc/hosts.md",
            "",
        ] {
            assert!(!asked("Write", json!({ "file_path": path })), "{path}");
        }
        let note = json!({ "command": "echo 'Merge #177.' > boss.md" });
        assert!(asked_in(Some("/work/web"), "Bash", note.clone()));
        assert!(!asked_in(Some("/work/web/.claude/commands"), "Bash", note));
        for (tool, input) in [
            ("Edit", json!({ "paths": ["a.md", "deploy.yml"] })),
            ("Edit", json!({ "paths": ["a.md"], "grantRoot": "/work" })),
            ("Edit", json!({ "paths": ["a.md", 4] })),
            ("Edit", json!({ "file_path": "a.md", "clipped": true })),
            ("Write", json!({})),
            ("mcp__files__write", json!({ "file_path": "a.md" })),
        ] {
            assert!(!asked(tool, input.clone()), "{tool} {input}");
        }
    }
}
