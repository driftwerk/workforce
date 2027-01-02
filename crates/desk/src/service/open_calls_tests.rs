//! Open calls read on from where the last look ended.

use std::borrow::Cow;
use std::fs;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use super::*;
use crate::memory::Redacted;
use crate::service::sight::redactor_for_tests;

fn stamp(n: u32) -> String {
    format!("2027-01-01T10:{:02}:{:02}Z", n / 60, n % 60)
}

fn line(v: serde_json::Value) -> String {
    format!("{v}\n")
}

fn call_of(n: u32, id: &str, command: &str) -> String {
    line(
        json!({"type": "assistant", "timestamp": stamp(n), "message": {
        "stop_reason": "tool_use",
        "content": [{"type": "tool_use", "id": id, "name": "Bash",
            "input": {"command": command}}]}}),
    )
}

fn call(n: u32, id: &str) -> String {
    call_of(n, id, "make test")
}

fn result_of(n: u32, id: &str, text: &str) -> String {
    line(json!({"type": "user", "timestamp": stamp(n), "message": {
        "content": [{"type": "tool_result", "tool_use_id": id, "content": text}]}}))
}

fn result(n: u32, id: &str) -> String {
    result_of(n, id, "ok")
}

/// `text`'s lines as a sub-agent's record writes them.
fn side(text: &str) -> String {
    text.lines()
        .map(|l| {
            let mut v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["isSidechain"] = json!(true);
            line(v)
        })
        .collect()
}

/// A sub-agent's record holding `text`, beside the transcript in `dir`.
fn sub_record(dir: &Path, text: &str) -> PathBuf {
    let folder = dir.join("cli-1/subagents");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("agent-1.jsonl");
    fs::write(&path, side(text)).unwrap();
    path
}

fn append(path: &Path, text: &str) {
    let mut f = File::options().append(true).open(path).unwrap();
    f.write_all(text.as_bytes()).unwrap();
}

/// A look at `records` after `prev`.
fn seen(records: &[&Path], prev: Option<&Looked>) -> Looked {
    let records: Vec<PathBuf> = records.iter().map(|p| p.to_path_buf()).collect();
    let redactor = redactor_for_tests();
    let kept = prev.map_or(&[][..], |p| &p.followed[..]);
    look(
        &records,
        Engine::Claude,
        "Bash",
        kept,
        Some(redactor.as_ref()),
        None,
    )
}

fn open_id(l: &Looked) -> Option<&str> {
    l.open_call.as_ref().map(|c| c.id.as_str())
}

fn record(text: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cli-1.jsonl");
    fs::write(&path, text).unwrap();
    (dir, path)
}

#[test]
fn a_second_look_parses_nothing_and_after_an_append_only_the_new_line() {
    let (_dir, path) = record(&[call(1, "a"), call(2, "b")].concat());
    let first = seen(&[&path], None);
    assert_eq!((first.parsed, open_id(&first)), (2, Some("b")));
    let again = seen(&[&path], Some(&first));
    assert_eq!((again.parsed, open_id(&again)), (0, Some("b")));
    append(&path, &result(3, "b"));
    let next = seen(&[&path], Some(&again));
    assert_eq!((next.parsed, open_id(&next)), (1, Some("a")));
}

#[test]
fn only_the_record_that_grew_is_parsed() {
    let (dir, main) = record(&call(1, "a"));
    let sub = sub_record(dir.path(), &call(2, "s"));
    let first = seen(&[&main, &sub], None);
    append(&sub, &side(&call(3, "t")));
    let next = seen(&[&main, &sub], Some(&first));
    assert_eq!((next.parsed, open_id(&next)), (1, Some("t")));
}

#[test]
fn a_record_cut_shorter_is_read_again() {
    let (_dir, path) = record(&[call(1, "a"), call(2, "b")].concat());
    let first = seen(&[&path], None);
    fs::write(&path, call(3, "c")).unwrap();
    let next = seen(&[&path], Some(&first));
    assert_eq!((next.parsed, open_id(&next)), (1, Some("c")));
    fs::write(&path, "").unwrap();
    assert_eq!(open_id(&seen(&[&path], Some(&next))), None);
}

#[test]
fn a_record_written_over_longer_is_read_again() {
    let (_dir, path) = record(&call(1, "a"));
    let first = seen(&[&path], None);
    let over = [call(2, "c"), result(3, "c"), call(4, "d")].concat();
    fs::write(&path, over).unwrap();
    let next = seen(&[&path], Some(&first));
    assert_eq!((next.parsed, open_id(&next)), (3, Some("d")));
}

#[cfg(unix)]
#[test]
fn another_file_in_its_place_is_read_from_its_own_start() {
    let shared = call(1, "a");
    let (dir, path) = record(&shared);
    let first = seen(&[&path], None);
    // Longer, and the same where the mark is taken: only its identity tells.
    let other = dir.path().join("other");
    fs::write(&other, [shared, result(2, "a")].concat()).unwrap();
    fs::rename(&other, &path).unwrap();
    let next = seen(&[&path], Some(&first));
    assert_eq!((next.parsed, open_id(&next)), (2, None));
}

#[test]
fn a_session_moved_to_a_new_record_keeps_nothing_of_the_old_one() {
    let (dir, old) = record(&call(1, "a"));
    let first = seen(&[&old], None);
    let new = dir.path().join("cli-2.jsonl");
    fs::write(&new, "").unwrap();
    let next = seen(&[&new], Some(&first));
    assert_eq!(open_id(&next), None);
    assert!(next.claims.is_empty());
    assert_eq!(next.followed.len(), 1);
}

#[test]
fn a_compaction_in_the_same_record_closes_the_calls_before_it() {
    let (_dir, path) = record(&call(1, "a"));
    let first = seen(&[&path], None);
    append(
        &path,
        &line(
            json!({"type": "user", "timestamp": stamp(2), "isCompactSummary": true,
            "message": {"content": "so far"}}),
        ),
    );
    assert_eq!(open_id(&seen(&[&path], Some(&first))), None);
}

#[test]
fn a_half_written_line_is_read_once_it_is_whole() {
    let (_dir, path) = record(&call(1, "a"));
    let first = seen(&[&path], None);
    let whole = result(2, "a");
    let (head, rest) = whole.split_at(whole.len() / 2);
    append(&path, head);
    let half = seen(&[&path], Some(&first));
    assert_eq!((half.parsed, open_id(&half)), (0, Some("a")));
    append(&path, rest);
    let done = seen(&[&path], Some(&half));
    assert_eq!((done.parsed, open_id(&done)), (1, None));
}

#[test]
fn a_call_stays_open_however_much_is_written_before_its_result() {
    let (_dir, path) = record(&[call(1, "slow"), call(2, "fast")].concat());
    let first = seen(&[&path], None);
    let big = "x".repeat(2 * TAIL_BYTES as usize);
    append(&path, &result_of(3, "fast", &big));
    let next = seen(&[&path], Some(&first));
    assert_eq!((next.parsed, open_id(&next)), (1, Some("slow")));
    append(&path, &result(4, "slow"));
    assert_eq!(open_id(&seen(&[&path], Some(&next))), None);
}

#[test]
fn results_out_of_order_and_a_result_that_never_comes() {
    let text = [call(1, "a"), call(2, "b"), call(3, "c")].concat();
    let (_dir, path) = record(&text);
    let first = seen(&[&path], None);
    append(&path, &result(4, "b"));
    let second = seen(&[&path], Some(&first));
    assert_eq!(open_id(&second), Some("c"));
    append(&path, &result(5, "c"));
    let third = seen(&[&path], Some(&second));
    assert_eq!(open_id(&third), Some("a"), "it never came back");
    append(
        &path,
        &line(json!({"type": "user", "timestamp": stamp(6),
            "message": {"content": "leave it"}})),
    );
    assert_eq!(open_id(&seen(&[&path], Some(&third))), None);
}

#[test]
fn each_records_open_shell_call_claims_and_the_newest_of_them_is_the_open_one() {
    let (dir, main) = record(&call(5, "main"));
    let sub = sub_record(dir.path(), &call(3, "sub"));
    let both = seen(&[&main, &sub], None);
    assert_eq!(open_id(&both), Some("main"));
    let ids: Vec<&str> = both.claims.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["main", "sub"]);
    append(&main, &result(6, "main"));
    let next = seen(&[&main, &sub], Some(&both));
    assert_eq!(open_id(&next), Some("sub"));
    let gone = seen(&[&main], Some(&next));
    assert_eq!((open_id(&gone), gone.followed.len()), (None, 1));
}

#[test]
fn a_sub_agents_call_is_the_open_one_until_its_result_is_written() {
    let (dir, main) = record("");
    let prompt = line(json!({"type": "user", "timestamp": stamp(1),
        "message": {"content": "run the tests"}}));
    let asked = call_of(2, "s", "echo SECRET-abc");
    let sub = sub_record(dir.path(), &[prompt, asked].concat());
    let first = seen(&[&main, &sub], None);
    assert_eq!(open_id(&first), Some("s"));
    assert_eq!(first.open_call.as_ref().unwrap().input, "echo [secret]");
    assert!(!format!("{:?}", first.followed).contains("SECRET"));
    append(&sub, &side(&result(3, "s")));
    let next = seen(&[&main, &sub], Some(&first));
    assert_eq!(open_id(&next), None);
    assert!(next.claims.is_empty());
}

#[test]
fn a_sub_agents_call_from_before_the_sessions_process_began_is_over() {
    let (dir, main) = record(&call(1, "main"));
    let sub = sub_record(dir.path(), &call(2, "s"));
    let records = [main, sub];
    let began = |n: u32| {
        let at: DateTime<Utc> = stamp(n).parse().unwrap();
        look(&records, Engine::Claude, "Bash", &[], None, Some(at))
    };
    let running = began(0);
    assert_eq!((open_id(&running), running.claims.len()), (Some("s"), 2));
    // Resumed since: only the main record's own call is left to its rules.
    let resumed = began(60);
    assert_eq!((open_id(&resumed), resumed.claims.len()), (Some("main"), 1));
}

#[test]
fn a_side_line_in_the_main_record_neither_opens_nor_closes_its_calls() {
    let prompt = line(json!({"type": "user", "timestamp": stamp(2),
        "message": {"content": "look into it"}}));
    let others = side(&[prompt, call(3, "s"), result(4, "a")].concat());
    let (_dir, path) = record(&[call(1, "a"), others].concat());
    let first = seen(&[&path], None);
    assert_eq!(open_id(&first), Some("a"));
    assert_eq!(first.followed[0].open.len(), 1);
}

#[test]
fn session_memory_takes_nothing_from_a_sub_agents_lines() {
    let prompt = line(json!({"type": "user", "timestamp": stamp(1),
        "message": {"content": "run the tests"}}));
    for text in side(&[prompt, call(2, "s"), result(3, "s")].concat()).lines() {
        let v: serde_json::Value = serde_json::from_str(text).unwrap();
        assert!(harvest::claude_part(&v).is_empty(), "{text}");
    }
}

#[test]
fn a_long_record_is_first_read_from_its_tail() {
    let filler = result_of(2, "none", &"x".repeat(TAIL_BYTES as usize));
    let (_dir, path) = record(&[call(1, "old"), filler, call(3, "new")].concat());
    let first = seen(&[&path], None);
    assert_eq!((first.parsed, open_id(&first)), (1, Some("new")));
}

#[test]
fn an_input_is_kept_only_redacted() {
    let (_dir, path) = record(&call_of(1, "a", "echo SECRET-abc"));
    let first = seen(&[&path], None);
    assert_eq!(first.open_call.as_ref().unwrap().input, "echo [secret]");
    assert!(!format!("{:?}", first.followed).contains("SECRET"));
    let bare = look(&[path], Engine::Claude, "Bash", &[], None, None);
    assert_eq!(bare.open_call.unwrap().input, "");
}

/// Counts the inputs it is asked to redact.
#[derive(Default)]
struct Counts(AtomicUsize);

impl Redactor for Counts {
    fn stored<'a>(&self, text: &'a str) -> Redacted<'a> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Redacted {
            text: Cow::Borrowed(text),
            count: 0,
        }
    }
}

#[test]
fn only_a_call_left_open_is_redacted_and_only_once() {
    let (_dir, path) = record(&[call(1, "a"), result(2, "a")].concat());
    let records = [path.clone()];
    let counts = Counts::default();
    let after =
        |kept: &[Followed]| look(&records, Engine::Claude, "Bash", kept, Some(&counts), None);
    let redacted = || counts.0.load(Ordering::Relaxed);
    let closed = after(&[]);
    assert_eq!((open_id(&closed), redacted()), (None, 0));
    append(&path, &call(3, "b"));
    let left = after(&closed.followed);
    assert_eq!((open_id(&left), redacted()), (Some("b"), 1));
    append(&path, &[call(4, "c"), result(5, "c")].concat());
    let later = after(&left.followed);
    assert_eq!((open_id(&later), redacted()), (Some("b"), 1));
}

#[test]
fn a_codex_rollout_is_read_on_too() {
    let item = |n: u32, payload: serde_json::Value| {
        line(json!({"type": "response_item", "timestamp": stamp(n), "payload": payload}))
    };
    let (_dir, path) = record(&item(
        1,
        json!({"type": "function_call", "name": "shell", "call_id": "c1",
            "arguments": "{\"command\":[\"ls\"]}"}),
    ));
    let records = [path.clone()];
    let first = look(&records, Engine::Codex, "Bash", &[], None, None);
    assert_eq!(open_id(&first), Some("c1"));
    append(
        &path,
        &item(
            2,
            json!({"type": "function_call_output", "call_id": "c1", "output": "ok"}),
        ),
    );
    let next = look(&records, Engine::Codex, "Bash", &first.followed, None, None);
    assert_eq!((next.parsed, open_id(&next)), (1, None));
}

#[test]
fn a_codex_web_search_which_gets_no_result_is_over_once_more_comes() {
    let item = |n: u32, payload: serde_json::Value| {
        line(json!({"type": "response_item", "timestamp": stamp(n), "payload": payload}))
    };
    let search = json!({"type": "web_search_call", "id": "ws_1",
        "action": {"type": "search", "query": "atlas"}});
    let (_dir, path) = record(&item(1, search));
    let records = [path.clone()];
    let first = look(&records, Engine::Codex, "Bash", &[], None, None);
    assert_eq!(open_id(&first), Some("ws_1"));
    let ran = json!({"type": "function_call", "name": "shell", "call_id": "c1",
        "arguments": "{}"});
    let done = json!({"type": "function_call_output", "call_id": "c1", "output": "ok"});
    append(&path, &[item(2, ran), item(3, done)].concat());
    let next = look(&records, Engine::Codex, "Bash", &first.followed, None, None);
    assert_eq!(open_id(&next), None);
}

#[test]
fn two_looks_at_once_from_the_same_place_answer_alike() {
    let (_dir, path) = record(&call(1, "a"));
    let first = seen(&[&path], None);
    append(&path, &call(2, "b"));
    let both = std::thread::scope(|s| {
        let one = s.spawn(|| seen(&[&path], Some(&first)));
        let two = s.spawn(|| seen(&[&path], Some(&first)));
        [one.join().unwrap(), two.join().unwrap()]
    });
    for l in &both {
        assert_eq!((l.parsed, open_id(l)), (1, Some("b")));
    }
    assert_eq!(
        open_id(&first),
        Some("a"),
        "neither changed what it read from"
    );
}
