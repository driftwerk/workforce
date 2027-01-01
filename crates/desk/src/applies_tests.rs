use super::*;

/// A repository like the one DW-1222 was seen in: a deploy that tests a
/// pull request's code but not its runbooks, an image built from `main`
/// alone, a job by hand, a nightly one, and one switched off.
pub(crate) const DEPLOY: &str = "name: Deploy
on:
  workflow_dispatch:
    inputs:
      first: { type: boolean, default: false }
  push:
    branches: [main]
    paths:
      - 'components/**'
  pull_request:
    paths:
      - 'components/**'
      - 'index.ts'
      - 'Stack*.yaml'
      - '.github/workflows/**'
jobs: {}
";
pub(crate) const IMAGE: &str = "on:\n  push:\n    branches: [main]\n  schedule:\n    - cron: '40 5 * * *'\n  workflow_dispatch:\njobs: {}\n";
const PROBE: &str = "on: [push, pull_request]\njobs: {}\n";

fn file(name: &str, text: &str) -> WorkflowFile {
    WorkflowFile {
        path: format!(".github/workflows/{name}"),
        text: Some(text.into()),
    }
}

fn changed(paths: &[&str]) -> Vec<Changed> {
    let one = |p: &&str| Changed {
        path: p.to_string(),
        was: None,
    };
    paths.iter().map(one).collect()
}

/// A pull request into `main` from `restore-guide` changing `paths`, its
/// repository with `workflows` everywhere.
fn change(paths: &[&str], workflows: &[WorkflowFile]) -> Change {
    Change {
        base: "main".into(),
        head: Some("restore-guide".into()),
        files: changed(paths),
        at_merge: workflows.to_vec(),
        at_head: workflows.to_vec(),
        at_default: workflows.to_vec(),
        listed: vec![],
        required: vec![],
    }
}

/// [`applies`] of a change of `paths` with one workflow, `on` its triggers.
fn with(on: &str, paths: &[&str]) -> Applies {
    applies(&change(
        paths,
        &[file("ci.yml", &format!("on:{on}\njobs: {{}}\n"))],
    ))
}

fn ci() -> Applies {
    Applies::These(vec![".github/workflows/ci.yml".into()])
}

fn unsure(a: Applies) -> String {
    match a {
        Applies::CantTell(why) => why,
        other => panic!("told: {other:?}"),
    }
}

/// DW-1222: a change of a runbook alone starts none of the repository's
/// workflows: those of a pull request leave its path out, those of a push
/// are `main`'s, one is switched off, and GitHub's own is run by hand.
#[test]
fn a_change_of_a_runbook_alone_has_no_check() {
    let mut c = change(
        &["runbooks/restore.md"],
        &[
            file("deploy.yml", DEPLOY),
            file("image.yml", IMAGE),
            file("probe.yml", PROBE),
        ],
    );
    let listed = |path: &str, on| Listed {
        path: path.into(),
        on,
    };
    c.listed = vec![
        listed(".github/workflows/deploy.yml", true),
        listed(".github/workflows/image.yml", true),
        listed(".github/workflows/probe.yml", false),
        listed(
            "dynamic/github-code-scanning/code-security-risk-assessment",
            true,
        ),
    ];
    assert_eq!(applies(&c), Applies::None);

    // One file its filter names is enough.
    c.files = changed(&["runbooks/restore.md", "components/dns.ts"]);
    let deploy = Applies::These(vec![".github/workflows/deploy.yml".into()]);
    assert_eq!(applies(&c), deploy);
    c.files = changed(&[".github/workflows/image.yml"]);
    assert_eq!(applies(&c), deploy);

    // Switched on again, the probe takes any change.
    c.files = changed(&["runbooks/restore.md"]);
    c.listed.clear();
    let probe = Applies::These(vec![".github/workflows/probe.yml".into()]);
    assert_eq!(applies(&c), probe);

    // No workflow at all is none too, unless its base requires a check.
    let mut bare = change(&["runbooks/restore.md"], &[]);
    assert_eq!(applies(&bare), Applies::None);
    bare.required = vec!["CI OK".into()];
    assert_eq!(
        applies(&bare),
        Applies::These(vec!["CI OK (required)".into()])
    );
}

/// Each event reads its own commit's copy of the workflows.
#[test]
fn a_workflow_is_read_where_its_event_runs_it() {
    let any = |on: &str| vec![file("ci.yml", &format!("on: {on}\njobs: {{}}\n"))];
    let none = change(&["a.md"], &[]);
    for (event, merge, head, default) in [
        ("pull_request", true, false, false),
        ("push", false, true, false),
        ("pull_request_target", false, false, true),
    ] {
        let told = |yes| if yes { ci() } else { Applies::None };
        let at = |c: Change| applies(&c);
        let w = any(event);
        assert_eq!(
            at(Change {
                at_merge: w.clone(),
                ..none.clone()
            }),
            told(merge),
            "{event}"
        );
        assert_eq!(
            at(Change {
                at_head: w.clone(),
                ..none.clone()
            }),
            told(head),
            "{event}"
        );
        assert_eq!(
            at(Change {
                at_default: w,
                ..none.clone()
            }),
            told(default),
            "{event}"
        );
    }
    // A push to another repository's branch starts nothing in this one.
    let fork = Change {
        head: None,
        at_head: any("push"),
        ..none
    };
    assert_eq!(applies(&fork), Applies::None);
}

#[test]
fn triggers_are_read_however_they_are_written() {
    let doc = &["a.md"][..];
    assert_eq!(with(" pull_request", doc), ci());
    assert_eq!(with(" [workflow_dispatch, pull_request]", doc), ci());
    assert_eq!(with("\n  pull_request:\n  schedule: []", doc), ci());
    assert_eq!(with(" workflow_dispatch", doc), Applies::None);
    assert_eq!(
        with(" [schedule, workflow_run, release]", doc),
        Applies::None
    );
    let quoted = "\"on\": pull_request\njobs: {}\n";
    assert_eq!(applies(&change(doc, &[file("ci.yml", quoted)])), ci());

    let types = |t: &str| with(&format!("\n  pull_request:\n    types: {t}"), doc);
    assert_eq!(types("[opened, synchronize]"), ci());
    assert_eq!(types("closed"), Applies::None);
    assert!(unsure(types("[labeled]")).contains("when a pull request is labeled"));
}

#[test]
fn branch_filters_are_the_bases_for_a_pull_and_the_heads_for_a_push() {
    let doc = &["a.md"][..];
    let pull = |f: &str| with(&format!("\n  pull_request:\n    {f}"), doc);
    assert_eq!(pull("branches: [main]"), ci());
    assert_eq!(pull("branches: ['release/**']"), Applies::None);
    assert_eq!(pull("branches-ignore: [main]"), Applies::None);
    assert_eq!(pull("branches-ignore: ['release/**']"), ci());
    let push = |f: &str| with(&format!("\n  push:\n    {f}"), doc);
    assert_eq!(push("branches: [main]"), Applies::None);
    assert_eq!(push("branches: ['restore-*']"), ci());
    assert_eq!(push("branches: ['**', '!restore-*']"), Applies::None);
    assert_eq!(push("tags: ['v*']"), Applies::None);
    // What a push changed isn't what the pull request does.
    assert!(unsure(push("paths: ['src/**']")).contains("each push"));
    assert_eq!(push("{branches: [main], paths: ['src/**']}"), Applies::None);
}

#[test]
fn path_filters_take_one_file_named_or_one_not_ignored() {
    let pull = |f: &str, paths: &[&str]| with(&format!("\n  pull_request:\n    {f}"), paths);
    let ignore = "paths-ignore: ['docs/**', '**.md']";
    assert_eq!(pull(ignore, &["docs/a.png", "b/c.md"]), Applies::None);
    assert_eq!(pull(ignore, &["docs/a.png", "src/c.rs"]), ci());
    // The last pattern a path matches says.
    let but = "paths: ['src/**', '!src/docs/**', 'src/docs/api.md']";
    assert_eq!(pull(but, &["src/docs/a.md"]), Applies::None);
    assert_eq!(pull(but, &["src/docs/api.md"]), ci());

    // A renamed file by its old name alone: GitHub doesn't say.
    let mut c = change(
        &["runbooks/dns.md"],
        &[file(
            "ci.yml",
            "on: { pull_request: { paths: ['src/**'] } }\n",
        )],
    );
    c.files[0].was = Some("src/dns.md".into());
    assert!(unsure(applies(&c)).contains("only by its old name"));
    c.files[0].was = Some("docs/dns.md".into());
    assert_eq!(applies(&c), Applies::None);
}

/// Every example of GitHub's own cheat sheet, and what each leaves out.
#[test]
fn patterns_match_as_githubs_cheat_sheet_says() {
    for (pattern, yes, no) in [
        (
            "feature/*",
            &["feature/mine"][..],
            &["feature/a/b", "feature"][..],
        ),
        ("feature/**", &["feature/mine", "feature/a/b"], &["main"]),
        ("*", &["main", "README.md"], &["a/b"]),
        ("**", &["main", "all/the/files.md"], &[]),
        (
            "*feature",
            &["feature", "ver-10-feature"],
            &["feature-2", "a/feature"],
        ),
        ("v2*", &["v2", "v2.0"], &["v1"]),
        (
            "v[12].[0-9]+.[0-9]+",
            &["v1.10.1", "v2.0.0"],
            &["v3.0.0", "v1.10"],
        ),
        (
            "*.jsx?",
            &["page.js", "page.jsx"],
            &["page.jsxx", "a/page.js"],
        ),
        ("**.js", &["index.js", "src/js/app.js"], &["index.jsx"]),
        (
            "docs/**/*.md",
            &["docs/README.md", "docs/a/b/c.md"],
            &["docs.md"],
        ),
        (
            "**/docs/**",
            &["docs/hello.md", "dir/docs/my.txt"],
            &["mydocs/a"],
        ),
        (
            "**/README.md",
            &["README.md", "js/README.md"],
            &["OLDREADME.md"],
        ),
        (
            "**/*src/**",
            &["a/src/app.js", "my-src/code/app.js"],
            &["src2/a"],
        ),
        (
            "**/migrate-*.sql",
            &["migrate-1.sql", "db/sept/migrate-v1.sql"],
            &["migrate.sql"],
        ),
        ("a.b", &["a.b"], &["axb", "A.b"]),
        (r"what\?", &["what?"], &["wha"]),
    ] {
        for name in yes {
            assert_eq!(
                Pattern::of(pattern).matches(name),
                Some(true),
                "{pattern} {name}"
            );
        }
        for name in no {
            assert_eq!(
                Pattern::of(pattern).matches(name),
                Some(false),
                "{pattern} {name}"
            );
        }
    }
    for odd in ["+a", "**?", "a[", "a[^b]", "a]", "a***", "a\\", "a[z-a]"] {
        assert_eq!(Pattern::of(odd).matches("a"), None, "{odd}");
    }
}

/// What Desk can't work out is said, never taken as no check: unless
/// another applies all the same, or what it can't read changes nothing.
#[test]
fn what_cant_be_worked_out_is_said_as_that() {
    let doc = &["a.md"][..];
    let pull = |f: &str| with(&format!("\n  pull_request:\n    {f}"), doc);
    for (told, why) in [
        (
            with(" brand_new_event", doc),
            "doesn't know its trigger brand_new_event",
        ),
        (with("\n  pull_request_review:", doc), "a review"),
        (with(" deployment_status", doc), "a deployment"),
        (with(" 7", doc), "triggers can't be read"),
        (with(" []", doc), "triggers can't be read"),
        (pull("paths: ['a[^b]']"), "can't read its filter a[^b]"),
        (pull("paths: ['!a.md']"), "only leaves names out"),
        (
            pull("paths-ignore: ['!a.md']"),
            "can't read its filter !a.md",
        ),
        (pull("paths: 7"), "its paths filter can't be read"),
        (pull("colours: [red]"), "a filter Desk doesn't know"),
        (
            pull("{branches: [main], branches-ignore: [x]}"),
            "both branches and",
        ),
    ] {
        let said = unsure(told);
        assert!(said.starts_with(".github/workflows/ci.yml: "), "{said}");
        assert!(said.contains(why), "{said}");
    }
    let one = |text: Option<&str>| {
        let mut f = file("ci.yml", "");
        f.text = text.map(Into::into);
        unsure(applies(&change(doc, &[f])))
    };
    assert!(one(None).contains("whole text"));
    assert!(one(Some("on: [")).contains("can't be read as a workflow"));
    assert!(one(Some("jobs: {}\n")).contains("names no trigger"));

    let mut scanned = change(doc, &[]);
    scanned.listed = vec![Listed {
        path: "dynamic/github-code-scanning/codeql".into(),
        on: true,
    }];
    assert!(unsure(applies(&scanned)).contains("code-scanning/codeql itself"));
    scanned.listed[0].on = false;
    assert_eq!(applies(&scanned), Applies::None);

    assert_eq!(pull("paths: ['a[^b]', '**']"), ci());
    assert_eq!(pull("paths: ['**', 'a[^b]']"), ci());
    assert_eq!(pull("{branches: [other], paths: ['a[^b]']}"), Applies::None);
    assert_eq!(with(" [brand_new_event, pull_request]", doc), ci());
}
