//! The dialogs Claude Code shows before a session starts that only the
//! person answers: "Trust this folder?", "Trust this repository?" and their
//! kin, and any other it asks Yes or No of before it works. Read from the
//! rows its terminal shows now, never its history: a dialog is one only
//! while its numbered choices, a Yes and a No among them, are the last rows
//! on the screen under its question, with nothing after them but its own
//! hint line. Words that only quote one (an agent's reply, a file shown)
//! never end the screen so. Desk never answers one.

/// The most rows above a dialog's choices its question and folder are
/// looked for in.
const ABOVE: usize = 12;

/// What a dialog's frame is drawn with, trimmed from each row's ends.
const FRAME: &[char] = &[
    '│', '┃', '║', '╭', '╮', '╰', '╯', '┌', '┐', '└', '┘', '─', '━', '═', '|',
];

/// What marks the choice a dialog has picked.
const MARKS: &[char] = &['❯', '›', '>', '▶', '●', '○', '◉'];

/// What a dialog's hint line under its choices says.
const HINTS: [&str; 5] = ["enter to", "esc to", "↑/↓", "↑↓", "to navigate"];

/// A dialog a session's CLI shows, as its screen reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog {
    /// Its question, as it asks it.
    pub question: String,
    /// It asks whether to trust a folder.
    pub trust: bool,
    /// The folder it names on a row of its own, when it does.
    pub folder: Option<String>,
}

impl Dialog {
    /// What its session's status says while it waits on it.
    pub fn status(&self) -> &'static str {
        match self.trust {
            true => "Waiting for you to trust this folder",
            false => "Waiting for you to answer in its terminal",
        }
    }

    /// "acme-web is waiting for you to trust ~/dev/acme", of the session
    /// called `name` in `cwd`.
    pub fn said(&self, name: &str, cwd: &str) -> String {
        let folder = self.folder.as_deref().unwrap_or(cwd);
        match self.trust {
            true => format!("{name} is waiting for you to trust {folder}"),
            false => format!(
                "{name} is waiting for you in its terminal: {}",
                self.question
            ),
        }
    }
}

/// The dialog `screen` (the rows a terminal shows, as plain text) ends in,
/// if it ends in one.
pub fn shown(screen: &str) -> Option<Dialog> {
    let rows: Vec<&str> = screen.lines().map(bare).filter(|r| !r.is_empty()).collect();
    let last = rows.iter().rposition(|r| !hint(r))?;
    let count = rows[..=last]
        .iter()
        .rev()
        .take_while(|r| choice(r).is_some())
        .count();
    let first = (last + 1).checked_sub(count)?;
    let choices: Vec<(u32, &str)> = rows[first..=last]
        .iter()
        .filter_map(|r| choice(r))
        .collect();
    let numbered = choices.iter().zip(1..).all(|(&(n, _), i)| n == i);
    let says = |word: &str| choices.iter().any(|&(_, c)| starts_with_word(c, word));
    if choices.len() < 2 || !numbered || !says("yes") || !says("no") {
        return None;
    }
    let above = &rows[first.saturating_sub(ABOVE)..first];
    let question = above.iter().rev().find(|r| r.ends_with('?'))?;
    let trust = std::iter::once(*question)
        .chain(choices.iter().map(|&(_, c)| c))
        .any(|t| {
            t.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w == "trust")
        });
    Some(Dialog {
        question: question.to_string(),
        trust,
        folder: above.iter().find(|r| is_path(r)).map(|r| r.to_string()),
    })
}

/// A row without its frame and the space around it.
fn bare(row: &str) -> &str {
    row.trim_matches(|c: char| c.is_whitespace() || FRAME.contains(&c))
}

fn hint(row: &str) -> bool {
    let row = row.to_lowercase();
    HINTS.iter().any(|h| row.contains(h))
}

/// A numbered choice: `❯ 1. Yes, I trust this folder`, its number and words.
fn choice(row: &str) -> Option<(u32, &str)> {
    let row = row.trim_start_matches(MARKS).trim_start();
    let digits = row.find(|c: char| !c.is_ascii_digit())?;
    let n = row[..digits].parse().ok().filter(|_| digits <= 2)?;
    let words = row[digits..].strip_prefix(['.', ')'])?;
    let words = words.strip_prefix(char::is_whitespace)?.trim();
    (!words.is_empty()).then_some((n, words))
}

fn starts_with_word(text: &str, word: &str) -> bool {
    text.get(..word.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(word))
        && !text[word.len()..].starts_with(char::is_alphanumeric)
}

/// A row that is a path and nothing else: `/Users/…`, `~/dev/…`, `C:\…`.
fn is_path(row: &str) -> bool {
    let mut chars = row.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some('/'), ..) | (Some('~'), None | Some('/'), _) => true,
        (Some(drive), Some(':'), Some('\\')) => drive.is_ascii_alphabetic(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/home/person";

    fn trust_screen(question: &str, yes: &str, no: &str) -> String {
        format!(
            "\n\
             ╭──────────────────────────────────────────────────────╮\n\
             │ {question}                                            │\n\
             │                                                       │\n\
             │ {HOME}/dev/projects/infra                             │\n\
             │                                                       │\n\
             │ Files here can run code without asking.               │\n\
             │                                                       │\n\
             │ ❯ 1. {yes}                                            │\n\
             │   2. {no}                                             │\n\
             ╰──────────────────────────────────────────────────────╯\n\
             \x20 Enter to confirm · Esc to exit\n\
             \n\n"
        )
    }

    #[test]
    fn each_trust_dialog_is_read_with_its_question_and_folder() {
        for (question, yes, no) in [
            (
                "Trust this repository?",
                "Yes, I trust this repository",
                "No, exit",
            ),
            (
                "Trust this folder?",
                "Yes, I trust this folder and its repository",
                "No, continue without this folder's plugins and agent hooks",
            ),
            (
                "Trust this repository and your home folder?",
                "Yes, I trust this repository and my home folder",
                "No, exit",
            ),
            (
                "Do you trust the files in this folder?",
                "Yes, proceed",
                "No, exit",
            ),
        ] {
            let d = shown(&trust_screen(question, yes, no)).unwrap_or_else(|| panic!("{question}"));
            assert_eq!(d.question, question);
            assert!(d.trust, "{question}");
            assert_eq!(d.folder.as_deref(), Some("/home/person/dev/projects/infra"));
            assert_eq!(d.status(), "Waiting for you to trust this folder");
            assert_eq!(
                d.said("infra-fix", "/elsewhere"),
                "infra-fix is waiting for you to trust /home/person/dev/projects/infra"
            );
        }
    }

    #[test]
    fn the_choices_may_come_in_either_order_without_a_frame_or_a_hint() {
        let screen = "Trust this repository?\n\n  1. No, exit\n❯ 2. Yes, I trust this repository\n";
        let d = shown(screen).unwrap();
        assert!(d.trust);
        assert_eq!(d.folder, None);
        assert_eq!(
            d.said("infra-fix", "~/dev/infra"),
            "infra-fix is waiting for you to trust ~/dev/infra"
        );
    }

    #[test]
    fn another_yes_or_no_dialog_is_read_as_one_only_the_terminal_answers() {
        let screen = "Managed settings require approval\n\nApply these settings?\n\n❯ 1. Yes, apply them\n  2. No, exit\n\nEnter to confirm";
        let d = shown(screen).unwrap();
        assert!(!d.trust);
        assert_eq!(d.question, "Apply these settings?");
        assert_eq!(d.status(), "Waiting for you to answer in its terminal");
        assert_eq!(
            d.said("infra-fix", "/w"),
            "infra-fix is waiting for you in its terminal: Apply these settings?"
        );
    }

    #[test]
    fn prose_that_quotes_a_dialog_is_not_one() {
        let quoted = format!(
            "⏺ Claude Code asks on its first start in a folder:\n\n\
             \x20 Trust this repository?\n\
             \x20 ❯ 1. Yes, I trust this repository\n\
             \x20   2. No, exit\n\n\
             \x20 Pick Yes to go on.\n\n\
             ╭────────────────────────────────────╮\n\
             │ >                                  │\n\
             ╰────────────────────────────────────╯\n\
             \x20 ? for shortcuts\n{HOME}"
        );
        assert_eq!(shown(&quoted), None);
        // Its choices last, but not under a question.
        assert_eq!(
            shown("Pick one:\n1. Yes, I trust this repository\n2. No, exit\n"),
            None
        );
        // The prompt under them.
        assert_eq!(
            shown(&format!(
                "{}\n> trust it\n",
                trust_screen("Trust this folder?", "Yes", "No, exit")
            )),
            None
        );
    }

    #[test]
    fn choices_that_are_not_a_yes_and_a_no_numbered_from_one_are_not_a_dialog() {
        for screen in [
            "Which one?\n1. Keep it\n2. Drop it\n",
            "Trust this folder?\n1. Yes, I trust it\n",
            "Trust this folder?\n2. Yes, I trust it\n3. No, exit\n",
            "Trust this folder?\n1. Yesterday's\n2. Nothing\n",
            "",
        ] {
            assert_eq!(shown(screen), None, "{screen:?}");
        }
    }

    #[test]
    fn a_dialog_drawn_in_colour_is_read_from_the_screen_not_its_bytes() {
        let mut t = crate::vt::Term::new(80, 20, 100);
        for i in 0..40 {
            t.feed(format!("old line {i}\r\n").as_bytes());
        }
        t.feed(
            b"\x1b[2J\x1b[H\x1b[1m\x1b[38;5;214mTrust this repository?\x1b[m\r\n\r\n\
              \x1b[2m/home/person/dev/projects/infra\x1b[m\r\n\r\n\
              \x1b[36m\xe2\x9d\xaf 1. Yes, I trust this repository\x1b[m\r\n\
              \x20 2. No, exit\r\n\r\n\
              \x1b[2mEnter to confirm \xc2\xb7 Esc to exit\x1b[m\r\n",
        );
        let d = shown(&t.visible()).unwrap();
        assert_eq!(d.question, "Trust this repository?");
        assert_eq!(d.folder.as_deref(), Some("/home/person/dev/projects/infra"));

        // Answered: the session's own screen replaces it.
        t.feed(
            b"\x1b[2J\x1b[H\xe2\x95\xad\xe2\x94\x80\xe2\x95\xae\r\n\xe2\x94\x82 > \xe2\x94\x82\r\n",
        );
        assert_eq!(shown(&t.visible()), None);
    }

    #[test]
    fn a_row_is_a_path_only_when_it_is_nothing_else() {
        for path in ["/w", "~", "~/dev", "C:\\work"] {
            assert!(is_path(path), "{path}");
        }
        for not in [
            "Files here can run code",
            "~x",
            "1:\\",
            "It's part of the repository at /w",
        ] {
            assert!(!is_path(not), "{not}");
        }
    }
}
