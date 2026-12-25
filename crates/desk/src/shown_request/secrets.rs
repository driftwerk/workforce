//! Secrets known only by what they are called, as a request shown on a phone
//! hides them: whatever a password's field, option or variable holds, however
//! short. Stricter than what logs and memory hide, which this leaves alone.
//!
//! Not known for one, and so shown unless its pattern is: an option of one
//! letter's (`mysql -psecret`, `sshpass -p x`, `redis-cli -a x`,
//! `curl -usam:x`), what is piped to a login (`echo x | docker login`), a
//! login apart from its `curl`, an unquoted `password = x` or `"pin": 1234`,
//! and a typed `password: &str = "x"`.

use std::ops::Range;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use workforce_common::redact::is_credential_field;

/// What is shown in a secret's place.
pub(super) const HIDDEN: &str = "[hidden]";

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

/// Names of a secret that [`is_credential_field`] doesn't know.
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?i)(?:passw(?:or)?ds?|passphrase|passcode|secrets?|token|apikeys?|credentials?|pwd)$",
        r"|(?:^|[_.-])(?:auth|pass|pat|creds?|otp|jwt",
        r"|(?:api|access|private|secret)[_-]?keys|(?:api|access|auth|refresh)[_-]?tokens",
        r"|(?:database|db|redis|mongo(?:db)?|postgres)[_-]?ur[il])$",
        r"|(?-i:_KEY)$",
    ))
});

/// Names one of the two takes for a secret's that are an ordinary value's: a
/// ticket's or a list's key, and a shell's folders.
static ORDINARY: LazyLock<Regex> = LazyLock::new(|| regex(r"^(?:(?i:key)|(?:OLD)?PWD)$"));

/// Names of a table that may hold one.
static TABLE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)(?:^|[_.-])(?:env(?:iron(?:ment)?)?(?:[_-]?var(?:iable)?s?)?|headers)$")
});

/// Where a camelCase name's next word begins.
static WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"([a-z0-9])([A-Z])"));
static ACRONYM: LazyLock<Regex> = LazyLock::new(|| regex(r"([A-Z])([A-Z][a-z])"));

/// What a value may be given by, up to where the value begins, and where a
/// `curl` begins and ends, whose `-u` is a login.
static NAMED: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r#"(?P<curl>(?-u:\b)curl(?-u:\b))"#,
        r#"|(?P<ends>\\\r?\n|\r?\n| && | \| )"#,
        r#"|(?P<url>://[^\s/:@"'<>]*):"#,
        r#"|(?:(?m:^)|[\s"'`=(])(?:-H|--header)(?:[ \t=]|\\\r?\n)*\\?["']?(?P<header>[\w-]+)[ \t]*:[ \t]*"#,
        r#"|(?:(?m:^)|[\s"'`=(])(?P<option>--?[A-Za-z][\w-]*)(?:[ \t]|\\\r?\n)+"#,
        r#"|(?P<variable>[A-Za-z_][\w.-]*)="#,
        r#"|(?P<field>[A-Za-z_][\w.-]*)\\?["']?\]?\s*(?::=|=>|[:=])\s*"#,
    ))
});

/// The ways a value is written, each read from where it begins.
static SHELL: LazyLock<Regex> = LazyLock::new(|| {
    regex(r#"\A(?:\[REDACTED[^\]]*\]|"(?:(?s:\\.)|[^"\\])*"|'[^']*'|(?s:\\.)|[^\s;|&"'\\]|["'])+"#)
});
static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"\A(?:\\"[^"]*"|"(?:(?s:\\.)|[^"\\])*"|'[^']*')"#));
static LINE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:[|>][+-]?[ \t]*\r?\n)?[^\r\n]+"));
static IN_DOUBLE: LazyLock<Regex> = LazyLock::new(|| regex(r#"\A(?:\\.|[^"\\\r\n])+"#));
static IN_SINGLE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A[^'\r\n]+"));
static IN_URL: LazyLock<Regex> = LazyLock::new(|| regex(r#"\A[^\s/"'<>]+@"#));

/// How a value that is worked out where it is used begins, or a comparison:
/// `$(gh auth token)`, `${{ secrets.TOKEN }}`, `== other`.
static WORKED_OUT: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"(?i)\A(?:=|\\?"?(?:(?:basic|bearer|token)\s+)?\$(?:\(|\{\{))"#));

/// A value that is no secret itself: none, one hidden already, or the name
/// of where it is.
static NO_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r#"(?i)\A(?:[\\"']*|["']?\[REDACTED[^\]]*\]["']?"#,
        r#"|\\?"?(?:(?:basic|bearer|token)\s+)?(?:\$\w+|\$?\{[\w.]+\})\\?"?)\z"#,
    ))
});

/// A field's value that only says a version, a type or a permission.
static SETTING: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r#"\A(?:["']?(?:[~^]\d+|[~^<>=v]*\d+(?:\.\d+)+)(?:-[a-z]+(?:\.\d+)?)?["']?"#,
        r"|(?i:&?str|string|bytes|any|unknown|number|int|bool(?:ean)?|null|none|nil|undefined",
        r"|true|false|read|write|inherit))\z",
    ))
});

/// How a text is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reading {
    /// As what may be allowed: nothing that could be a secret is shown.
    Exactly,
    /// As words, whose `Token: refreshed on every call` is a sentence: a
    /// line's value is a secret only when it is one word.
    Prose,
}

fn words(name: &str) -> String {
    let split = ACRONYM.replace_all(name, "${1}_${2}");
    WORD.replace_all(&split, "${1}_${2}").into_owned()
}

/// Whether what is called `name` is a secret.
fn is_secret(name: &str) -> bool {
    if ORDINARY.is_match(name) {
        return false;
    }
    let name = words(name);
    SECRET.is_match(&name) || is_credential_field(&name) && !TABLE.is_match(&name)
}

/// Whether a field called `name` holds a secret, or a table that may.
pub(super) fn holds(name: &str) -> bool {
    is_secret(name) || TABLE.is_match(&words(name))
}

/// `text`, read as `reading`, with each secret it gives by name hidden,
/// counted in `count`.
pub(super) fn hidden_in(text: &str, reading: Reading, count: &mut u32) -> String {
    let mut shown = String::with_capacity(text.len());
    let (mut kept, mut from, mut curl) = (0, 0, false);
    while let Some(named) = NAMED.captures_at(text, from) {
        let Some((kind, name)) = [
            "curl", "ends", "url", "header", "option", "variable", "field",
        ]
        .into_iter()
        .find_map(|kind| Some((kind, named.name(kind)?))) else {
            break;
        };
        from = name.end();
        match kind {
            "curl" => curl = true,
            "ends" => curl &= name.as_str().starts_with('\\'),
            _ => {
                if let Some(secret) = secret_of(text, reading, kind, &named, curl) {
                    shown.push_str(&text[kept..secret.start]);
                    shown.push_str(HIDDEN);
                    *count += 1;
                    (kept, from) = (secret.end, secret.end);
                }
            }
        }
    }
    shown.push_str(&text[kept..]);
    shown
}

/// Where in `text` the secret is that `named` gives as a `kind`, in a `curl`
/// or not. Its value is read only when its name is a secret's, so a long
/// text is read through once.
fn secret_of(
    text: &str,
    reading: Reading,
    kind: &str,
    named: &Captures<'_>,
    curl: bool,
) -> Option<Range<usize>> {
    let name = &named[kind];
    let (before, given) = text.split_at(named.get(0)?.end());
    let begins = named.name(kind)?.start();
    let login = curl
        && match kind {
            "option" => ["-u", "--user"].contains(&name),
            "variable" => name == "user" && text[..begins].ends_with("--"),
            _ => false,
        };
    let secret = login || kind == "url" || is_secret(name.trim_start_matches('-'));
    if !secret || WORKED_OUT.is_match(given) {
        return None;
    }
    let quoted = given.starts_with(['"', '\'']) || given.starts_with("\\\"");
    let whole_line = || {
        let line = text[..begins].trim_end_matches([' ', '\t', '-', '+']);
        line.is_empty() || line.ends_with('\n')
    };
    // Prose and code put a colon after most words.
    let sent = name.contains('-')
        || ["authorization", "cookie"]
            .iter()
            .any(|header| name.eq_ignore_ascii_case(header));
    let within = || match text[..begins].chars().next_back() {
        Some('"') => Some(&*IN_DOUBLE),
        Some('\'') => Some(&*IN_SINGLE),
        _ => None,
    };
    let written: &Regex = match kind {
        "url" => &IN_URL,
        "header" => within().unwrap_or(&SHELL),
        "field" if quoted => &QUOTED,
        "field" => {
            let colon = &before[begins + name.len()..];
            if !colon.starts_with(':') || colon.contains(['\n', '=']) {
                return None;
            }
            match (sent, colon.len() > 1 && whole_line()) {
                (_, true) => &LINE,
                (true, false) => within().unwrap_or(&LINE),
                (false, false) => return None,
            }
        }
        _ => &SHELL,
    };
    let held = written.find(given)?.as_str();
    let held = match kind {
        "url" => held.strip_suffix('@')?,
        _ => held,
    };
    let code = || {
        !sent
            && held
                .trim_end()
                .ends_with([',', ';', '(', ')', '{', '[', '>'])
    };
    let sentence = || {
        let words = held.trim_start_matches(['|', '>', '+', '-']);
        reading == Reading::Prose && !sent && words.split_whitespace().nth(1).is_some()
    };
    let ordinary = match kind {
        "field" => SETTING.is_match(held.trim_end()) || (!quoted && (code() || sentence())),
        _ => login && !(held.contains(':') && held.contains(|c: char| c.is_ascii_alphabetic())),
    };
    let start = before.len();
    (!ordinary && !NO_SECRET.is_match(held)).then(|| start..start + held.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hides(text: &str) -> String {
        hidden_in(text, Reading::Exactly, &mut 0)
    }

    #[test]
    fn a_name_says_whether_it_holds_a_secret() {
        for name in [
            "dbPassword",
            "refreshToken",
            "secretAccessKey",
            "APIKey",
            "PGPASSWORD",
            "MYSQL_PWD",
            "pwd",
            "env",
            "envVars",
            "environment_variables",
            "GITHUB_PAT",
            "databaseUrl",
            "headers",
            "STRIPE_KEY",
        ] {
            assert!(holds(name), "{name}");
        }
        for name in [
            "cwd",
            "max_tokens",
            "maxTokens",
            "path",
            "pattern",
            "command",
            "key",
            "PWD",
            "OLDPWD",
            "primaryKey",
        ] {
            assert!(!holds(name), "{name}");
        }
        assert!(!is_secret("NODE_ENV"), "a table's name, but one value's");
    }

    #[test]
    fn a_secret_given_by_name_is_hidden_and_the_rest_kept() {
        for (text, shown) in [
            (
                "mysql --password x -h db",
                "mysql --password [hidden] -h db",
            ),
            ("deploy --token=x && ls", "deploy --token=[hidden] && ls"),
            ("PGPASSWORD=x psql", "PGPASSWORD=[hidden] psql"),
            (
                r#"A=1 DB_PASSWORD="a b"'c' run"#,
                "A=1 DB_PASSWORD=[hidden] run",
            ),
            ("login --password \\\n x", "login --password \\\n [hidden]"),
            (
                "curl https://example.com/?a=1&token=x",
                "curl https://example.com/?a=1&token=[hidden]",
            ),
            (
                "curl -H 'X-Api-Key: a b' example.com",
                "curl -H 'X-Api-Key: [hidden]' example.com",
            ),
            ("curl -u sam:x example.com", "curl -u [hidden] example.com"),
            (
                r#"curl -d '{"password": "a\"b", "n": "1"}'"#,
                r#"curl -d '{"password": [hidden], "n": "1"}'"#,
            ),
            (
                r#"curl -d "{\"password\": \"x\"}""#,
                r#"curl -d "{\"password\": [hidden]}""#,
            ),
            ("api_key=[REDACTED KEY]tail", "api_key=[hidden]"),
            (
                "git clone https://sam:x@example.com/a",
                "git clone https://sam:[hidden]@example.com/a",
            ),
            (
                "psql postgres://app:x@db",
                "psql postgres://app:[hidden]@db",
            ),
            (r#"password = "x""#, "password = [hidden]"),
            ("{ password: 'x' }", "{ password: [hidden] }"),
            (
                "a: 1\npassword: x y\nb: 2",
                "a: 1\npassword: [hidden]\nb: 2",
            ),
            ("- password: x", "- password: [hidden]"),
            ("password: |\n  x\nb: 2", "password: [hidden]\nb: 2"),
            (r#"curl -H "token: x" a"#, r#"curl -H "token: [hidden]" a"#),
            ("curl --header=token:x a", "curl --header=token:[hidden] a"),
            ("STRIPE_KEY=x run", "STRIPE_KEY=[hidden] run"),
            (
                "curl -s \\\n  --user=sam:x a",
                "curl -s \\\n  --user=[hidden] a",
            ),
        ] {
            assert_eq!(hides(text), shown);
        }
    }

    #[test]
    fn what_only_mentions_a_secret_is_left_alone() {
        for text in [
            "deploy --token $TOKEN",
            "TOKEN=$(gh auth token) deploy",
            "curl -H \"Authorization: Bearer $TOKEN\" example.com",
            "docker login --password-stdin",
            "docker run -u 1000:1000 app",
            "docker run --user app:staff img",
            "curl example.com | docker exec -u app:staff web sh",
            "git push -u origin sam:main",
            "NODE_ENV=production npm start",
            "if token == other { fail(token) }",
            "fn login(password: String, my-token is here)",
            "read --password\nnpm test",
            "api_key=[REDACTED KEY]",
        ] {
            assert_eq!(hides(text), text);
        }
    }

    #[test]
    fn a_sentence_after_a_secrets_name_is_left_in_prose() {
        let prose = |text: &str| hidden_in(text, Reading::Prose, &mut 0);
        for text in [
            "auth: fix the login page",
            "Pass: 42 tests",
            "- Auth: add the login page",
            "Secrets: none found",
            "Token: refreshed on every call",
        ] {
            assert_eq!(prose(text), text);
            assert_ne!(hides(text), text);
        }
        for (text, shown) in [
            ("password: hunter2", "password: [hidden]"),
            ("password: |\n  hunter2", "password: [hidden]"),
            ("password: 'a b'", "password: [hidden]"),
            ("Authorization: Bearer x", "Authorization: [hidden]"),
        ] {
            assert_eq!(prose(text), shown);
        }
    }

    /// Read again from each name on, this would take minutes.
    #[test]
    fn a_long_text_is_read_through_once() {
        for part in ["token=$token ", "a=\"b ", "--password $( ", "x: ://a:"] {
            let long = part.repeat(200_000 / part.len());
            assert_eq!(hides(&long), long);
        }
        let held = format!("--password {}", "x".repeat(200_000));
        assert_eq!(hides(&held), "--password [hidden]");
    }
}
