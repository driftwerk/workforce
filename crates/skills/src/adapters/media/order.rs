//! A paid request made ready before anything is sent: where it goes, the
//! model chosen and the whole body. That is what tells it from every other,
//! so that however it was asked for, what is sent alike is one request, and
//! whatever is sent otherwise is another.

use std::time::Duration;

use eyre::Result;
use futures::future::BoxFuture;
use reqwest::{Method, RequestBuilder};
use serde_json::{json, Map, Value};
use workforce_agent::runner::{CURRENT_AGENT_ID, CURRENT_USER_ID};

use super::account::Access;
use super::ledger;

pub struct Order {
    pub access: Access,
    pub tool: &'static str,
    pub model: String,
    pub path: String,
    /// What its address asks beside the path.
    pub query: Map<String, Value>,
    pub body: Map<String, Value>,
    /// What the provider publishes that leaving something out of `query` or
    /// `body` means, in their shape: `{"body": {"loop": false}}`. Only for
    /// telling requests apart: it isn't sent.
    pub usual: Value,
    /// How long it may take.
    pub patience: Duration,
    /// What was asked for in words, to name the file by.
    pub asked: String,
    /// Sends it, and keeps and answers for what comes back; the input is the
    /// call's.
    pub send: fn(Order, Value) -> BoxFuture<'static, Result<Value>>,
}

impl Order {
    /// The request itself, signed.
    pub fn request(&self) -> RequestBuilder {
        self.access
            .request(Method::POST, &self.path)
            .query(&self.query)
            .json(&self.body)
    }

    pub fn print(&self) -> String {
        let sent = json!({
            // Which of the provider's hosts, as the account's name may be
            // given to one kept in another region.
            "region": self.access.region(),
            "path": self.path,
            "model": self.model,
            "query": self.query,
            "body": self.body,
        });
        print_of(self.tool, &self.access.account, sent, &self.usual)
    }
}

/// What tells the current person's request through the current agent from
/// every other, for [`ledger`]: the tool, the account and what is `sent`,
/// with what the provider takes a thing left out to mean, its `usual`,
/// filled in. More spaces or tabs than one make no other request, nor do
/// any beside a line break; the line break does, as it can be heard.
pub fn print_of(tool: &str, account: &str, mut sent: Value, usual: &Value) -> String {
    fill(&mut sent, usual);
    let who = |local: &'static tokio::task::LocalKey<String>| {
        local.try_with(Clone::clone).unwrap_or_default()
    };
    let (agent, person) = (who(&CURRENT_AGENT_ID), who(&CURRENT_USER_ID));
    ledger::print_of(&[&agent, &person, tool, account], &one_spaced(sent))
}

/// Puts what `usual` holds where `sent` holds nothing.
fn fill(sent: &mut Value, usual: &Value) {
    let (Some(sent), Some(usual)) = (sent.as_object_mut(), usual.as_object()) else {
        return;
    };
    for (key, value) in usual {
        match sent.get_mut(key) {
            Some(there) => fill(there, value),
            None => {
                sent.insert(key.clone(), value.clone());
            }
        }
    }
}

fn one_spaced(value: Value) -> Value {
    match value {
        Value::String(s) => {
            let mut words = String::with_capacity(s.len());
            for c in s.chars() {
                match c {
                    ' ' | '\t' if words.ends_with([' ', '\n', '\r']) => {}
                    ' ' | '\t' => words.push(' '),
                    '\n' | '\r' => {
                        if words.ends_with(' ') {
                            words.pop();
                        }
                        words.push(c);
                    }
                    c => words.push(c),
                }
            }
            Value::String(words)
        }
        Value::Array(all) => all.into_iter().map(one_spaced).collect(),
        Value::Object(map) => map.into_iter().map(|(k, v)| (k, one_spaced(v))).collect(),
        plain => plain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print(sent: Value) -> String {
        let usual = json!({ "body": { "loop": false, "prosody": { "speed": 1 } } });
        print_of("x.speech", "studio", sent, &usual)
    }

    #[test]
    fn a_print_turns_on_all_that_is_sent() {
        let sent = json!({
            "region": "us", "path": "/say/v1", "model": "m1", "query": { "format": "mp3" },
            "body": { "text": "Hello there\nyou" },
        });
        let first = print(sent.clone());
        for (at, value) in [
            ("/region", json!("eu")),
            ("/path", json!("/say/v2")),
            ("/model", json!("m2")),
            ("/query/format", json!("wav")),
            ("/body/text", json!("Hello there you")),
            ("/body/text", json!("Hello there\n\nyou")),
        ] {
            let mut other = sent.clone();
            *other.pointer_mut(at).unwrap() = value;
            assert_ne!(print(other), first, "{at}");
        }
        assert_ne!(
            print_of("x.music", "studio", sent.clone(), &json!({})),
            first
        );
        assert_ne!(print_of("x.speech", "games", sent, &json!({})), first);
    }

    #[test]
    fn a_print_doesnt_turn_on_spacing_or_a_usual_value_named() {
        let first = print(json!({ "body": { "text": "Hello there" } }));
        for body in [
            json!({ "text": "Hello \t  there" }),
            json!({ "text": "Hello there", "loop": false }),
            json!({ "text": "Hello there", "prosody": { "speed": 1.0 } }),
            json!({ "text": "Hello there", "prosody": {} }),
        ] {
            assert_eq!(print(json!({ "body": body })), first, "{body}");
        }
        let lines = print(json!({ "body": { "text": "Hello\nthere\n\nyou" } }));
        for text in [
            "Hello \nthere\n\nyou",
            "Hello\n\t there\n\nyou",
            "Hello \t\n there\n \nyou",
        ] {
            assert_eq!(
                print(json!({ "body": { "text": text } })),
                lines,
                "{text:?}"
            );
        }
        for body in [
            json!({ "text": "Hello there", "loop": true }),
            json!({ "text": "Hello there", "prosody": { "speed": 1.1 } }),
        ] {
            assert_ne!(print(json!({ "body": body })), first, "{body}");
        }
    }
}
