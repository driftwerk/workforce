//! What a standing directive could cover (DW-858): at Act fully, while the
//! person has standing directives, only a request of one of these kinds
//! still goes to the boss's model, to be judged by them. Any other plain
//! request is allowed at once, as it is with no directives.
//!
//! A kind is read off the tool and the command as the shell runs it: the
//! hard limits it runs into ([`crate::never::command`]), whether it ships
//! ([`crate::boss_ask::ships`]), its class
//! ([`crate::computer::boss::Class`]), and the programs below, each read
//! from its own name and subcommand. Never off the words of a request.

use crate::computer::boss::Class;
use crate::never::{self, Never, Where};

/// A kind of request a standing directive could cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Covered {
    /// Production: deploying, a cloud or cluster tool, another machine.
    Production,
    /// A migration, or a change to a database's data.
    Data,
    /// Deleting files, branches, tags or records.
    Deletes,
    /// Spending or moving money.
    Spends,
    /// Sending to other people.
    Messages,
    /// Merging or pushing.
    Ships,
    /// What Desk can't read for certain: it may be any of them.
    Unread,
}

impl Covered {
    /// Why, as the person reads it after "it".
    pub fn why(self) -> &'static str {
        match self {
            Self::Production => "touches production or deploys",
            Self::Data => "runs a migration or changes data",
            Self::Deletes => "deletes",
            Self::Spends => "spends money",
            Self::Messages => "sends to people",
            Self::Ships => "merges or pushes",
            Self::Unread => "does what Desk can't read for certain",
        }
    }
}

/// The kind a request of `class` ([`crate::service::Desk::request_class`])
/// is, when its class says one.
pub fn of_class(class: Class) -> Option<Covered> {
    match class {
        Class::ProdRead | Class::Deploy => Some(Covered::Production),
        Class::RemoteDelete => Some(Covered::Deletes),
        Class::OwnBranchPush
        | Class::TagPush
        | Class::DefaultBranchPush
        | Class::GhPrMerge
        | Class::ForcePush => Some(Covered::Ships),
        Class::LocalGit
        | Class::GhRead
        | Class::FetchPull
        | Class::Commit
        | Class::TestBuild
        | Class::PackageInstall
        | Class::GhPrCreate
        | Class::Other => None,
    }
}

/// The kind a hard limit is, when it is one a directive could cover.
fn of_never(n: Never) -> Option<Covered> {
    match n {
        Never::Money => Some(Covered::Spends),
        Never::DeleteOutside | Never::DeleteRemote | Never::Records => Some(Covered::Deletes),
        Never::RewriteHistory => Some(Covered::Ships),
        Never::Registry => Some(Covered::Production),
        // Kept by the risk check as it is (secrets, a way out, an agent's
        // own settings), or no directive's kind.
        Never::Secrets
        | Never::WaysOut
        | Never::OwnLimits
        | Never::Permissionless
        | Never::Accounts => None,
    }
}

/// The kind of `command`, a shell command a session asks to run where
/// `at` says; none for a plain one.
pub fn command(command: &str, at: &Where<'_>) -> Option<Covered> {
    if let Some(c) = never::command(command, at).and_then(of_never) {
        return Some(c);
    }
    // Program by program first, so a kind is said as it is.
    if let Some(c) = never::commands(command)
        .iter()
        .find_map(|words| one(never::from_program(words)))
    {
        return Some(c);
    }
    if crate::boss_ask::opaque(command) {
        return Some(Covered::Unread);
    }
    crate::boss_ask::ships(command).then_some(Covered::Ships)
}

/// Programs that run a package's own command: what they run is read.
const RUNNERS: &[&str] = &["npx", "bunx", "pnpx"];

/// Database clients: what they run changes data as often as it reads it.
const DATABASES: &[&str] = &[
    "psql",
    "pgcli",
    "pg_restore",
    "mysql",
    "mariadb",
    "mycli",
    "sqlite3",
    "sqlite",
    "litecli",
    "duckdb",
    "usql",
    "mongo",
    "mongosh",
    "mongoimport",
    "mongorestore",
    "redis-cli",
    "cqlsh",
    "clickhouse-client",
    "sqlcmd",
];

/// Migration tools, every command of which is about migrations.
const MIGRATORS: &[&str] = &[
    "flyway",
    "liquibase",
    "alembic",
    "dbmate",
    "goose",
    "atlas",
    "migrate",
    "sqitch",
    "refinery",
];

/// Cloud, cluster and hosting tools: each reaches production.
const PRODUCTION: &[&str] = &[
    "kubectl",
    "helm",
    "terraform",
    "tofu",
    "pulumi",
    "aws",
    "gcloud",
    "gsutil",
    "az",
    "doctl",
    "eksctl",
    "heroku",
    "fly",
    "flyctl",
    "vercel",
    "netlify",
    "railway",
    "wrangler",
    "serverless",
    "sls",
    "cdk",
    "ansible",
    "ansible-playbook",
    "ssh",
    "mosh",
];

/// Programs that send mail.
const MAILERS: &[&str] = &["mail", "mailx", "sendmail", "mutt", "msmtp", "swaks"];

/// The kind of one command, `words` from its program on.
fn one(words: &[String]) -> Option<Covered> {
    let (first, args) = words.split_first()?;
    let program = never::program(first);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // `npx prisma migrate`, `pnpm exec sqlx …`: the package's command.
    let runner = RUNNERS.contains(&program)
        || (matches!(program, "pnpm" | "yarn" | "bun")
            && matches!(args.first(), Some(&("exec" | "dlx" | "x"))))
        || (matches!(program, "uv" | "poetry" | "pipenv") && args.first() == Some(&"run"))
        || (program == "bundle" && args.first() == Some(&"exec"));
    if runner {
        let from = args
            .iter()
            .position(|a| !a.starts_with('-') && !matches!(*a, "exec" | "dlx" | "x" | "run"));
        return from.and_then(|i| one(&words[1 + i..]));
    }
    if DATABASES.contains(&program) || MIGRATORS.contains(&program) {
        return Some(Covered::Data);
    }
    if PRODUCTION.contains(&program) {
        return Some(Covered::Production);
    }
    if MAILERS.contains(&program) {
        return Some(Covered::Messages);
    }
    if let Some(Class::Deploy | Class::ProdRead) = crate::computer::boss::shipping(program, &args) {
        return Some(Covered::Production);
    }
    let sub = args.iter().copied().find(|a| !a.starts_with('-'));
    let python = program.starts_with("python");
    match (program, sub) {
        ("rm" | "rmdir" | "unlink" | "shred" | "srm" | "trash", _) => Some(Covered::Deletes),
        ("find", _) if args.contains(&"-delete") => Some(Covered::Deletes),
        ("git", _) => git(&args),
        ("gh", Some("pr" | "issue")) => gh(&args),
        // `cargo sqlx migrate`, `sqlx database drop`.
        ("cargo", Some("sqlx")) => one(&words[1 + args.iter().position(|a| *a == "sqlx")?..]),
        ("sqlx", Some("migrate" | "database" | "db"))
        | ("diesel", Some("migration" | "database"))
        | ("prisma", Some("migrate" | "db"))
        | ("supabase", Some("db" | "migration"))
        | ("drizzle-kit", Some("push" | "migrate" | "drop")) => Some(Covered::Data),
        ("knex" | "sequelize" | "typeorm" | "rails" | "rake" | "mix", Some(s))
            if ["db:", "migrate", "migration:", "seed:", "ecto."]
                .iter()
                .any(|p| s.starts_with(p)) =>
        {
            Some(Covered::Data)
        }
        // `python manage.py migrate`.
        (_, Some(script)) if python && never::program(script) == "manage.py" => {
            let cmd = args
                .iter()
                .skip_while(|a| never::program(a) != "manage.py")
                .nth(1)?;
            matches!(
                *cmd,
                "migrate" | "flush" | "loaddata" | "sqlflush" | "dbshell" | "squashmigrations"
            )
            .then_some(Covered::Data)
        }
        _ => None,
    }
}

/// The kind of a `git` command given `args`.
fn git(args: &[&str]) -> Option<Covered> {
    // Past `-C <dir>`, `-c <k=v>` and the like.
    let mut i = 0;
    while let Some(a) = args.get(i) {
        match *a {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => i += 2,
            a if a.starts_with('-') => i += 1,
            _ => break,
        }
    }
    let (sub, rest) = (args.get(i)?, &args[i + 1..]);
    match *sub {
        "push" | "send-pack" => Some(Covered::Ships),
        "rm" | "clean" => Some(Covered::Deletes),
        "branch" | "tag"
            if rest.iter().any(|a| {
                matches!(*a, "-d" | "-D" | "--delete") || (a.starts_with("-d") && a.len() > 2)
            }) =>
        {
            Some(Covered::Deletes)
        }
        _ => None,
    }
}

/// The kind of a `gh pr` or `gh issue` command given `args`.
fn gh(args: &[&str]) -> Option<Covered> {
    let mut words = args.iter().copied().filter(|a| !a.starts_with('-'));
    match (words.next()?, words.next()?) {
        ("pr", "merge") => Some(Covered::Ships),
        ("pr", "comment" | "review") | ("issue", "comment" | "create") => Some(Covered::Messages),
        ("issue", "delete") => Some(Covered::Deletes),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    fn kind(c: &str) -> Option<Covered> {
        let scratch = [PathBuf::from("/tmp")];
        let own = Path::new("/home/sam/acme");
        let at = Where {
            cwd: Some(own),
            own: Some(own),
            home: Path::new("/home/sam"),
            scratch: &scratch,
        };
        command(c, &at)
    }

    #[test]
    fn plain_work_is_no_kind_a_directive_covers() {
        for c in [
            "cargo test -p workforce-desk",
            "make docs",
            "npm run build",
            "git status",
            "git commit -m 'Fix the date picker'",
            "git checkout -b dw-1",
            "gh pr view 551",
            "ls -la",
            "cargo fmt --all",
            "pytest tests/",
        ] {
            assert_eq!(kind(c), None, "{c}");
        }
    }

    #[test]
    fn each_kind_a_directive_covers_is_read_off_the_command() {
        for (c, k) in [
            ("kubectl apply -f deploy.yaml", Covered::Production),
            (
                "KUBECONFIG=prod kubectl apply -f x.yaml",
                Covered::Production,
            ),
            ("terraform apply", Covered::Production),
            ("ssh prod-1 uptime", Covered::Production),
            ("npm publish", Covered::Production),
            ("sqlx migrate run", Covered::Data),
            ("cargo sqlx migrate run", Covered::Data),
            ("npx prisma migrate deploy", Covered::Data),
            ("bin/rails db:migrate", Covered::Data),
            ("python manage.py migrate", Covered::Data),
            ("psql -c 'UPDATE users SET plan = 1'", Covered::Data),
            ("rm -rf build", Covered::Deletes),
            ("git clean -fdx", Covered::Deletes),
            ("git branch -D old", Covered::Deletes),
            ("stripe refunds create --charge ch_1", Covered::Spends),
            ("gh pr comment 5 --body hi", Covered::Messages),
            ("gh issue create --title x", Covered::Messages),
            ("sendmail sam@example.com", Covered::Messages),
            ("git push origin dw-1", Covered::Ships),
            ("git push 2>&1 | tee log", Covered::Ships),
            ("gh pr merge 5 --squash", Covered::Ships),
            // It pushes its branch when it isn't.
            ("gh pr create --fill", Covered::Ships),
            ("sudo -u deploy git push", Covered::Ships),
            ("python3 -c 'import os'", Covered::Unread),
        ] {
            assert_eq!(kind(c), Some(k), "{c}");
        }
    }

    #[test]
    fn a_class_says_its_kind() {
        assert_eq!(of_class(Class::Deploy), Some(Covered::Production));
        assert_eq!(of_class(Class::ProdRead), Some(Covered::Production));
        assert_eq!(of_class(Class::OwnBranchPush), Some(Covered::Ships));
        assert_eq!(of_class(Class::GhPrMerge), Some(Covered::Ships));
        assert_eq!(of_class(Class::RemoteDelete), Some(Covered::Deletes));
        assert_eq!(of_class(Class::TestBuild), None);
        assert_eq!(of_class(Class::Other), None);
    }
}
