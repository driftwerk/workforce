//! Secrets known only by what they are called, as a request shown on a phone
//! hides them: whatever a password's field, option or variable holds, however
//! short. Stricter than what logs and memory hide, which this leaves alone.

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
    ))
});

/// Names of a table that may hold one.
static TABLE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)(?:^|[_.-])(?:env(?:iron(?:ment)?)?(?:[_-]?var(?:iable)?s?)?|headers)$")
});

/// Where a camelCase name's next word begins.
static WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"([a-z0-9])([A-Z])"));
static ACRONYM: LazyLock<Regex> = LazyLock::new(|| regex(r"([A-Z])([A-Z][a-z])"));

/// What a secret may be given by, in a command or a file's text: an option
/// and its argument, a variable or option set with `=`, a quoted field, or a
/// header.
static GIVEN: LazyLock<Regex> = LazyLock::new(|| {
    const VALUE: &str =
        r#"(?:\[REDACTED[^\]]*\]|"(?:(?s:\\.)|[^"\\])*"|'[^']*'|(?s:\\.)|[^\s;|&"'\\]|["'])+"#;
    regex(&format!(
        r#"(?:^|[\s"'`=(])(?P<option>--?[A-Za-z][\w-]*)(?:[ \t]|\\\r?\n)+(?P<argument>{VALUE})|(?P<variable>[A-Za-z_][\w.-]*)=(?P<set>{VALUE})|["'](?P<key>[\w.-]+)\\?["']\s*:\s*(?P<field>\\"[^"]*"|"(?:(?s:\\.)|[^"\\])*"|'[^']*')|(?P<header>[A-Za-z][A-Za-z0-9-]*)[ \t]*:[ \t]*(?P<rest>[^\s"'][^"'\n]*)"#
    ))
});

/// A value that only names where the secret is: `$TOKEN`, `"$(gh auth token)`.
static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"(?i)^"?(?:(?:basic|bearer|token)\s+)?\$(?:\w+|\{\w+\}|\(.*)"?$"#));

fn words(name: &str) -> String {
    let split = ACRONYM.replace_all(name, "${1}_${2}");
    WORD.replace_all(&split, "${1}_${2}").into_owned()
}

/// Whether what is called `name` is a secret.
fn is_secret(name: &str) -> bool {
    let name = words(name);
    SECRET.is_match(&name) || is_credential_field(&name) && !TABLE.is_match(&name)
}

/// Whether a field called `name` holds a secret, or a table that may.
pub(super) fn holds(name: &str) -> bool {
    is_secret(name) || TABLE.is_match(&words(name))
}

/// `text` with each secret it gives by name hidden, counted in `count`.
pub(super) fn hidden_in(text: &str, count: &mut u32) -> String {
    let mut shown = String::with_capacity(text.len());
    let (mut kept, mut from) = (0, 0);
    while let Some(given) = GIVEN.captures_at(text, from) {
        let Some((name, value, secret)) = read(&given) else {
            break;
        };
        from = name;
        if secret {
            shown.push_str(&text[kept..value.0]);
            shown.push_str(HIDDEN);
            *count += 1;
            (kept, from) = (value.1, value.1);
        }
    }
    shown.push_str(&text[kept..]);
    shown
}

/// Where the name of what is `given` ends, its value's span, and whether that
/// is a secret not hidden already.
fn read(given: &Captures<'_>) -> Option<(usize, (usize, usize), bool)> {
    let (kind, name, value) = [
        ("option", "argument"),
        ("variable", "set"),
        ("key", "field"),
        ("header", "rest"),
    ]
    .into_iter()
    .find_map(|(kind, value)| Some((kind, given.name(kind)?, given.name(value)?)))?;
    let (called, held) = (name.as_str(), value.as_str());
    let login = matches!(called, "-u" | "--user" | "user")
        && held.contains(':')
        && held.contains(|c: char| c.is_ascii_alphabetic());
    // Prose and code put a colon after most words.
    let named = is_secret(called.trim_start_matches('-'))
        && (kind != "header"
            || called.contains('-')
            || ["authorization", "cookie"]
                .iter()
                .any(|h| called.eq_ignore_ascii_case(h)));
    let hidden = held.starts_with("[REDACTED") && held.find(']') == Some(held.len() - 1);
    let empty = held.trim_matches(['"', '\'', '\\']).is_empty();
    let compared = kind == "variable" && held.starts_with('=');
    let secret = (login || named) && !(hidden || empty || compared || REFERENCE.is_match(held));
    Some((name.end(), (value.start(), value.end()), secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hides(text: &str) -> String {
        hidden_in(text, &mut 0)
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
            "NODE_ENV=production npm start",
            "if token == other { fail(token) }",
            "fn login(password: String, my-token is here)",
            "read --password\nnpm test",
            "api_key=[REDACTED KEY]",
        ] {
            assert_eq!(hides(text), text);
        }
    }
}
