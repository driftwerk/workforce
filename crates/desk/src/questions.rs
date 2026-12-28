//! A form: several questions the boss puts to the person on one card
//! (`crew.ask_person` with `questions`, DW-1302 §5). The person answers
//! them all at once, by each question's key, and the answers go to the boss
//! as one message of `key: answer` lines.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crew::clip;
use crate::open_item::{matching_option, QUESTION_CHARS};

/// The most questions one form asks.
pub const MOST: usize = 12;
/// The most characters a question's key has.
pub const KEY_CHARS: usize = 40;
/// The most characters one answer has.
pub const ANSWER_CHARS: usize = 600;
/// What a question the person left blank says in their answers.
pub const UNANSWERED: &str = "(not answered)";

/// One question of a form, as its card draws it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// What its answer comes back by.
    pub key: String,
    pub question: String,
    /// The answers it offers; none takes the person's own words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// Several of its options may be picked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multi: bool,
    /// The person's answer, once they answered the form: read from what
    /// they said, never kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

/// The person's answer to one question of a form, by its key.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Given {
    pub key: String,
    #[serde(default)]
    pub answer: Option<Picked>,
}

/// One answer, or the several a question with `multi` takes; anything
/// else is refused in words.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum Picked {
    One(String),
    Many(Vec<String>),
    Other(Value),
}

/// `text` on one line: every run of whitespace, line breaks too, one space.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The string at `v[k]` on one line, when it says anything.
fn said(v: &Value, k: &str) -> Option<String> {
    v[k].as_str().map(flat).filter(|s| !s.is_empty())
}

/// A form's questions as the boss gives them: 1 to [`MOST`], each with a
/// key of its own and its question, and options, when given, that name at
/// least one answer. Why not, in words that say what to fix.
pub fn parsed(v: &Value) -> Result<Vec<Question>, String> {
    let all = v
        .as_array()
        .ok_or("questions is a list of {key, question, options, multi}.")?;
    if !(1..=MOST).contains(&all.len()) {
        return Err(format!(
            "A form asks 1 to {MOST} questions; this one has {}.",
            all.len()
        ));
    }
    let questions = all
        .iter()
        .enumerate()
        .map(|(n, q)| question(n + 1, q))
        .collect::<Result<Vec<_>, _>>()?;
    let mut keys = HashSet::new();
    match questions
        .iter()
        .find(|q| !keys.insert(q.key.to_lowercase()))
    {
        Some(q) => Err(format!(
            "Each question has a key of its own: “{}” is given twice.",
            q.key
        )),
        None => Ok(questions),
    }
}

/// Question `n` (from 1) of a form, from `v`.
fn question(n: usize, v: &Value) -> Result<Question, String> {
    let key = said(v, "key").map(|k| clip(&k, KEY_CHARS)).ok_or_else(|| {
        format!("Question {n} needs a key: a short name its answer comes back by.")
    })?;
    let question =
        said(v, "question").ok_or_else(|| format!("Question {n} ({key}) needs its question."))?;
    if question.chars().count() > QUESTION_CHARS {
        return Err(format!(
            "Question {n} ({key}) is at most {QUESTION_CHARS} characters: shorten it."
        ));
    }
    let options = match &v["options"] {
        Value::Null => Vec::new(),
        Value::Array(given) => {
            let options: Vec<String> = given
                .iter()
                .filter_map(Value::as_str)
                .map(flat)
                .filter(|o| !o.is_empty())
                .collect();
            if options.is_empty() {
                return Err(format!(
                    "Question {n} ({key}): options name at least one answer; leave them out for the person's own words."
                ));
            }
            options
        }
        _ => {
            return Err(format!(
                "Question {n} ({key}): options is a list of answers."
            ))
        }
    };
    let multi = v["multi"].as_bool().unwrap_or(false);
    if multi && options.is_empty() {
        return Err(format!(
            "Question {n} ({key}): multi picks several of its options, so give options."
        ));
    }
    Ok(Question {
        key,
        question,
        options,
        multi,
        answer: None,
    })
}

/// What one answer to `q` says: an option named as it is offered, else the
/// person's own words, on one line. Several are refused unless `q` takes
/// them (`multi`).
fn answer_to(q: &Question, picked: &Picked) -> Result<String, String> {
    let one = |a: &str| {
        let a = flat(a);
        matching_option(&q.options, &a).map_or(a, str::to_string)
    };
    let picks: Vec<String> = match picked {
        Picked::One(a) => vec![one(a)],
        Picked::Many(all) => all.iter().map(String::as_str).map(one).collect(),
        Picked::Other(_) => {
            return Err(format!(
                "“{}” is answered in words, or with a list of its options.",
                q.key
            ))
        }
    };
    let picks: Vec<String> = picks.into_iter().filter(|a| !a.is_empty()).collect();
    if picks.len() > 1 && !q.multi {
        return Err(format!("“{}” takes one answer.", q.key));
    }
    Ok(clip(&picks.join(", "), ANSWER_CHARS))
}

/// The person's answers to a form of `questions`, as its boss reads them:
/// one `key: answer` line for each question, in the form's order, a blank
/// one said as [`UNANSWERED`]. Refused when an answer names no question of
/// it, two answer one, or none is answered.
pub fn answered(questions: &[Question], given: &[Given]) -> Result<String, String> {
    if let Some(g) = given
        .iter()
        .find(|g| !questions.iter().any(|q| q.key == g.key))
    {
        return Err(format!("“{}” isn't a question of this form.", g.key));
    }
    let mut keys = HashSet::new();
    if let Some(g) = given.iter().find(|g| !keys.insert(g.key.as_str())) {
        return Err(format!("“{}” is answered twice.", g.key));
    }
    let answers: Vec<(&str, Option<String>)> = questions
        .iter()
        .map(|q| {
            let a = given
                .iter()
                .find(|g| g.key == q.key)
                .and_then(|g| g.answer.as_ref())
                .map(|picked| answer_to(q, picked))
                .transpose()?
                .filter(|a| !a.is_empty());
            Ok((q.key.as_str(), a))
        })
        .collect::<Result<_, String>>()?;
    if answers.iter().all(|(_, a)| a.is_none()) {
        return Err("Answer at least one of its questions.".into());
    }
    Ok(answers
        .into_iter()
        .map(|(key, a)| format!("{key}: {}", a.as_deref().unwrap_or(UNANSWERED)))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// `questions` with each one's answer in `said`, the person's answers as
/// [`answered`] made them; as they are when `said` isn't those answers.
pub fn with_answers(questions: &[Question], said: Option<&str>) -> Vec<Question> {
    let lines: Vec<&str> = said.map_or_else(Vec::new, |s| s.lines().collect());
    let answers = (!questions.is_empty() && lines.len() == questions.len())
        .then(|| {
            questions
                .iter()
                .zip(&lines)
                .map(|(q, line)| line.strip_prefix(q.key.as_str())?.strip_prefix(": "))
                .collect::<Option<Vec<&str>>>()
        })
        .flatten();
    match answers {
        Some(answers) => questions
            .iter()
            .zip(answers)
            .map(|(q, a)| Question {
                answer: (a != UNANSWERED).then(|| a.to_string()),
                ..q.clone()
            })
            .collect(),
        None => questions.to_vec(),
    }
}

/// A form's questions in words, one to a line, for wherever its card isn't
/// drawn: each with the answers it offers.
pub fn listed(questions: &[Question]) -> String {
    listed_within(questions, usize::MAX)
}

/// [`listed`] within `max` characters: the most whole lines that fit, then
/// how many more questions Desk shows.
pub fn listed_within(questions: &[Question], max: usize) -> String {
    let lines: Vec<String> = questions
        .iter()
        .enumerate()
        .map(|(n, q)| match q.options.as_slice() {
            [] => format!("{}. {}", n + 1, q.question),
            options => format!(
                "{}. {} ({}{})",
                n + 1,
                q.question,
                options.join(" / "),
                if q.multi { ", any of them" } else { "" }
            ),
        })
        .collect();
    let shown = |kept: usize| {
        let more = lines.len() - kept;
        let tail = match more {
            0 => None,
            1 => Some("…and 1 more question in Desk".to_string()),
            n => Some(format!("…and {n} more questions in Desk")),
        };
        lines[..kept]
            .iter()
            .cloned()
            .chain(tail)
            .collect::<Vec<_>>()
            .join("\n")
    };
    (0..=lines.len())
        .rev()
        .map(shown)
        .find(|s| s.chars().count() <= max)
        .unwrap_or_else(|| shown(0))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn form() -> Vec<Question> {
        parsed(&json!([
            { "key": "region", "question": "Which region?", "options": ["EU", "US"] },
            { "key": "name", "question": "What is it called?" },
            { "key": "extras", "question": "Which extras?", "options": ["Backups", "Alerts"], "multi": true },
        ]))
        .unwrap()
    }

    fn given(v: Value) -> Vec<Given> {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_form_is_parsed_with_each_question_on_one_line() {
        let q = parsed(&json!([
            { "key": " region ", "question": "Which\nregion?", "options": [" EU ", "", "US"] },
            { "key": "name", "question": "What is it called?", "multi": false },
        ]))
        .unwrap();
        assert_eq!(
            q,
            vec![
                Question {
                    key: "region".into(),
                    question: "Which region?".into(),
                    options: vec!["EU".into(), "US".into()],
                    multi: false,
                    answer: None,
                },
                Question {
                    key: "name".into(),
                    question: "What is it called?".into(),
                    options: vec![],
                    multi: false,
                    answer: None,
                },
            ]
        );
    }

    #[test]
    fn a_form_says_what_to_fix() {
        let q = |n: usize| json!({ "key": format!("k{n}"), "question": "Why?" });
        let refused = |v: Value| parsed(&v).unwrap_err();
        assert!(refused(json!("Which?")).contains("is a list"));
        assert!(refused(json!([])).contains("1 to 12"));
        assert!(refused(Value::Array((0..13).map(q).collect())).contains("this one has 13"));
        assert_eq!(
            parsed(&Value::Array((0..12).map(q).collect()))
                .unwrap()
                .len(),
            12
        );
        assert!(refused(json!([{ "question": "Why?" }])).contains("Question 1 needs a key"));
        assert!(refused(json!([q(0), { "key": " ", "question": "Why?" }]))
            .contains("Question 2 needs a key"));
        assert!(refused(json!([{ "key": "a" }])).contains("needs its question"));
        assert!(
            refused(json!([{ "key": "a", "question": "w".repeat(QUESTION_CHARS + 1) }]))
                .contains("shorten it")
        );
        assert!(
            refused(json!([{ "key": "a", "question": "Why?", "options": [] }]))
                .contains("options name at least one answer")
        );
        assert!(
            refused(json!([{ "key": "a", "question": "Why?", "options": [" "] }]))
                .contains("options name at least one answer")
        );
        assert!(
            refused(json!([{ "key": "a", "question": "Why?", "options": "Yes" }]))
                .contains("options is a list")
        );
        assert!(
            refused(json!([{ "key": "a", "question": "Why?", "multi": true }]))
                .contains("give options")
        );
        assert!(
            refused(json!([q(1), { "key": "K1", "question": "Again?" }]))
                .contains("“K1” is given twice")
        );
    }

    #[test]
    fn the_answers_are_one_line_for_each_question_in_the_forms_order() {
        let said = answered(
            &form(),
            &given(json!([
                { "key": "extras", "answer": ["alerts", "Backups"] },
                { "key": "region", "answer": "eu" },
                { "key": "name", "answer": "Billing\nexport" },
            ])),
        )
        .unwrap();
        assert_eq!(
            said,
            "region: EU\nname: Billing export\nextras: Alerts, Backups"
        );
    }

    #[test]
    fn a_blank_answer_is_said_and_own_words_stand_beside_options() {
        let said = answered(
            &form(),
            &given(json!([
                { "key": "region", "answer": "Both, for now" },
                { "key": "name", "answer": "  " },
                { "key": "extras" },
            ])),
        )
        .unwrap();
        assert_eq!(
            said,
            format!("region: Both, for now\nname: {UNANSWERED}\nextras: {UNANSWERED}")
        );
    }

    #[test]
    fn an_answer_cant_forge_another_questions_line() {
        let said = answered(
            &form(),
            &given(json!([{ "key": "name", "answer": "x\nregion: US" }])),
        )
        .unwrap();
        assert_eq!(said.lines().count(), 3);
        assert!(said.contains("name: x region: US"), "{said}");
    }

    #[test]
    fn answers_that_name_no_question_twice_or_none_are_refused() {
        let refused = |v: Value| answered(&form(), &given(v)).unwrap_err();
        assert!(refused(json!([{ "key": "colour", "answer": "Red" }])).contains("“colour” isn't"));
        assert!(refused(json!([
            { "key": "name", "answer": "A" },
            { "key": "name", "answer": "B" },
        ]))
        .contains("answered twice"));
        assert!(refused(json!([])).contains("at least one"));
        assert!(refused(json!([{ "key": "name", "answer": "" }])).contains("at least one"));
    }

    #[test]
    fn the_answers_read_back_onto_their_questions_and_anything_else_reads_none() {
        let said = answered(
            &form(),
            &given(json!([
                { "key": "region", "answer": "EU" },
                { "key": "extras", "answer": ["Alerts"] },
            ])),
        )
        .unwrap();
        let read: Vec<Option<String>> = with_answers(&form(), Some(&said))
            .into_iter()
            .map(|q| q.answer)
            .collect();
        assert_eq!(read, [Some("EU".into()), None, Some("Alerts".into())]);
        for not_answers in [None, Some("EU"), Some("a: 1\nb: 2\nc: 3")] {
            assert_eq!(
                with_answers(&form(), not_answers),
                form(),
                "{not_answers:?}"
            );
        }
    }

    #[test]
    fn several_answers_go_only_to_a_question_that_takes_them_and_odd_ones_are_refused() {
        let refused = |v: Value| answered(&form(), &given(v)).unwrap_err();
        assert_eq!(
            refused(json!([{ "key": "region", "answer": ["EU", "US"] }])),
            "“region” takes one answer."
        );
        assert!(refused(json!([{ "key": "name", "answer": 7 }])).contains("in words"));
        assert!(refused(json!([{ "key": "extras", "answer": [true] }])).contains("in words"));
        assert_eq!(
            answered(
                &form(),
                &given(json!([{ "key": "region", "answer": ["us"] }]))
            )
            .unwrap(),
            format!("region: US\nname: {UNANSWERED}\nextras: {UNANSWERED}")
        );
    }

    #[test]
    fn a_long_form_in_words_keeps_whole_lines_and_counts_the_rest() {
        let all = listed(&form());
        let first = all.lines().next().unwrap();
        let cut = listed_within(&form(), first.chars().count() + 40);
        assert_eq!(cut, format!("{first}\n…and 2 more questions in Desk"));
        assert!(cut.chars().count() <= first.chars().count() + 40);
        assert_eq!(listed_within(&form(), all.chars().count()), all);
        assert_eq!(listed_within(&form(), 5), "…and 3 more questions in Desk");
    }

    #[test]
    fn a_form_in_words_lists_each_question_with_its_answers() {
        assert_eq!(
            listed(&form()),
            "1. Which region? (EU / US)\n2. What is it called?\n3. Which extras? (Backups / Alerts, any of them)"
        );
    }
}
