//! `crew.search`: the boss runs the search behind the person's ⌘K, over
//! what its scope sees: tickets, sessions by name, its conversation with
//! the person and the threads of the agents it oversees, and what Desk
//! remembers of its sessions. It only reads. The order and what counts as a
//! match are [`workforce_desk::everything`]'s, as ⌘K has them, and memory is
//! read as the overseer, never as the person. Each hit names what opens it.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use workforce_desk::conversations::{FoundThread, MatchKind, ThreadsSearch};
use workforce_desk::everything::{in_order, session_near, Near, Place};
use workforce_desk::Speaker;

use super::tools::Bound;
use super::watcher::reported;
use super::CrewHub;

pub const NAME: &str = "crew.search";

pub const DESCRIPTION: &str = "Search everything you may see for words, as the person's ⌘K does: \
tickets, sessions by name, your conversations with the person and their threads, and what Desk \
remembers of your sessions. Exact matches come first, then every word in a title or name, then in \
the text, then what is only related in meaning (never an answer by itself). Each hit says what \
opens it: ticket, session_id, agent_id with dm_id (and thread_of), or memory_ref, which this tool \
reads in full. Use it first when the person names something and you don't know where it is.";

/// The default and the most rows one call gives.
const SHOWN: usize = 20;
const SHOWN_MAX: usize = 50;
/// The most of one kind, as ⌘K shows them: a word said all day would fill
/// the list with the conversation it was said in.
const EACH: usize = 20;
const MESSAGES: usize = 5;
/// How long one place has to answer; past it the others are given alone.
const WITHIN: Duration = Duration::from_secs(15);
const EXCERPT: usize = 400;

pub fn schema() -> Value {
    json!({ "type": "object", "properties": {
        "search": { "type": "string", "description": "Words to find, or a ticket's key or a session's name, in everything you may see" },
        "memory_ref": { "type": "string", "description": "Read in full what a search found in Desk's memory, by its memory_ref" },
        "limit": { "type": "integer", "minimum": 1, "maximum": SHOWN_MAX }
    }})
}

/// One hit.
struct Hit {
    kind: &'static str,
    near: Near,
    at: Option<DateTime<Utc>>,
    title: String,
    /// Where it is: a board, a session, an agent.
    of: Option<String>,
    text: Option<String>,
    /// What opens it, as its reader's fields.
    open: Value,
    /// The messages it shows, so none is shown twice.
    messages: Vec<String>,
}

impl Hit {
    fn said(&self) -> Value {
        let mut v = json!({
            "kind": self.kind,
            "match": self.near.as_str(),
            "title": self.title,
            "of": self.of,
            "at": self.at.map(|at| at.to_rfc3339()),
            "text": self.text,
            "open": self.open,
        });
        if let Some(o) = v.as_object_mut() {
            o.retain(|_, v| !v.is_null());
        }
        v
    }
}

type Found = Result<Vec<Hit>, String>;

/// `hits` once each and in order, at most `limit`, and whether there were
/// more: a message a thread hangs on, or was said in one, is the thread's.
fn together(mut hits: Vec<Hit>, limit: usize) -> (Vec<Hit>, bool) {
    let threaded: HashSet<String> = hits
        .iter()
        .filter(|h| h.kind == "thread")
        .flat_map(|h| h.messages.iter().cloned())
        .collect();
    hits.retain(|h| h.kind != "message" || !h.messages.iter().any(|m| threaded.contains(m)));
    in_order(&mut hits, |h| Place {
        near: h.near,
        ticket: h.kind == "ticket",
        at: h.at,
    });
    let all = hits.len();
    let mut counts = std::collections::HashMap::<&str, usize>::new();
    hits.retain(|h| {
        let n = counts.entry(h.kind).or_default();
        *n += 1;
        let most = match h.kind {
            "message" => MESSAGES,
            _ => EACH,
        };
        *n <= most
    });
    hits.truncate(limit);
    let more = hits.len() < all;
    (hits, more)
}

/// A machine's sessions as its `crew.overview` says them: one line of JSON
/// among the words that fence it.
fn machine_rows(body: &Value) -> Vec<Value> {
    body["sessions"]
        .as_str()
        .into_iter()
        .flat_map(str::lines)
        .filter(|l| l.starts_with('['))
        .find_map(|l| serde_json::from_str::<Vec<Value>>(l).ok())
        .unwrap_or_default()
}

/// A thread a search for `q` found, opened at its best match: the message
/// it is on, which is the DM's, or a reply, which is its own.
fn thread_hit(q: &str, t: &FoundThread) -> Option<Hit> {
    let m = t.matches.first()?;
    let named = t
        .name
        .as_deref()
        .is_some_and(|n| workforce_desk::memory::words::has_words(q, n));
    let mut open = json!({ "agent_id": t.agent, "dm_id": m.id });
    if m.kind == MatchKind::Reply {
        open["thread_of"] = json!(t.parent);
    }
    Some(Hit {
        kind: "thread",
        near: if named { Near::Title } else { Near::Text },
        at: t.matches.iter().map(|m| m.at).max(),
        title: t.name.clone().unwrap_or_else(|| "A thread".into()),
        of: Some(format!("{}, said by {}", t.agent, m.who.name)),
        text: Some(m.excerpt.clone()),
        open,
        messages: t.matches.iter().map(|m| m.id.clone()).collect(),
    })
}

/// What `place` found, or that it couldn't be searched.
async fn within(place: &'static str, found: impl std::future::Future<Output = Found>) -> Found {
    tokio::time::timeout(WITHIN, found)
        .await
        .unwrap_or_else(|_| Err("it took too long".into()))
        .map_err(|why| format!("{place} couldn't be searched: {why}"))
}

impl CrewHub {
    /// `crew.search`, for the boss `b`: of what it sees only.
    pub(super) async fn search_tool(
        self: &Arc<Self>,
        b: &Bound,
        input: &Value,
    ) -> Result<Value, String> {
        let text = |k: &str| input[k].as_str().map(str::trim).filter(|s| !s.is_empty());
        if let Some(reference) = text("memory_ref") {
            let read = self.desk.overseer_recall_read(&b.seen, reference).await?;
            let said = read["recalled"].as_str().unwrap_or_default();
            return Ok(json!({ "memory": reported(said, "what Desk remembers") }));
        }
        let q = text("search").ok_or("Say what to search for, in search.")?;
        let limit = input["limit"]
            .as_u64()
            .map_or(SHOWN, |n| (n as usize).clamp(1, SHOWN_MAX));
        let notice = parking_lot::Mutex::new(None);
        let (tickets, sessions, machines, said, threads, memory) = tokio::join!(
            within("Tickets", self.tickets_found(b, q)),
            within("Sessions", async { Ok(self.sessions_found(b, q)) }),
            within("Your machines' sessions", self.machine_sessions_found(b, q)),
            within("Your conversation with the person", self.said_found(b, q)),
            within("Threads", self.threads_said(b, q)),
            within("What Desk remembers", async {
                let (hits, said) = self.memory_found(b, q).await?;
                *notice.lock() = said;
                Ok(hits)
            }),
        );
        let (mut hits, mut missing) = (Vec::new(), Vec::new());
        for found in [tickets, sessions, machines, said, threads, memory] {
            match found {
                Ok(h) => hits.extend(h),
                Err(why) => missing.push(why),
            }
        }
        let (hits, more) = together(hits, limit);
        let mut notes: Vec<&str> = notice.into_inner().into_iter().collect();
        match hits.first() {
            None if missing.is_empty() => notes.push("Nothing found."),
            None => notes.push("Nothing found in the rest."),
            Some(h) if h.near == Near::Related => notes.push(
                "Nothing has all of those words. These are only related in meaning: don't give them as what was asked for.",
            ),
            _ => {}
        }
        if more {
            notes.push("There is more than this: add a word to narrow it.");
        }
        let rows: Vec<Value> = hits.iter().map(Hit::said).collect();
        Ok(json!({
            "shown": rows.len(),
            "hits": (!rows.is_empty()).then(|| reported(
                &Value::Array(rows.clone()).to_string(),
                "tickets, sessions and conversations",
            )),
            "not_searched": (!missing.is_empty()).then_some(missing),
            "note": (!notes.is_empty()).then(|| notes.join(" ")),
        }))
    }

    async fn tickets_found(&self, b: &Bound, q: &str) -> Found {
        let found = self
            .desk
            .tickets_near(q, |g| b.seen.sees(g))
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "reading the boards for crew.search failed");
                "the boards could not be read just now".to_string()
            })?;
        Ok(found
            .into_iter()
            .map(|(v, board, near)| {
                let t = &v.ticket;
                let body = crate::desk_conversations::excerpt(&t.body, q);
                Hit {
                    kind: "ticket",
                    near,
                    at: Some(t.updated_at),
                    title: t.said_title(),
                    of: Some(format!("{board}, {}", t.state.title())),
                    text: (!body.is_empty()).then_some(body),
                    open: json!({ "ticket": v.key.clone().unwrap_or_else(|| t.id.to_string()) }),
                    messages: Vec::new(),
                }
            })
            .collect())
    }

    fn sessions_found(&self, b: &Bound, q: &str) -> Vec<Hit> {
        self.desk
            .list()
            .into_iter()
            .filter(|v| b.seen.sees(v.group.as_ref().map(|g| g.id.as_str())))
            .filter_map(|v| {
                Some(Hit {
                    kind: "session",
                    near: session_near(q, v.label(), &v.name)?,
                    at: Some(v.updated_at),
                    title: v.label().to_string(),
                    of: Some(v.engine.title().to_string()),
                    text: None,
                    open: json!({ "session_id": v.id }),
                    messages: Vec::new(),
                })
            })
            .collect()
    }

    /// The sessions of that name on the person's machines, each machine
    /// asked for what its grant lets this boss see.
    async fn machine_sessions_found(self: &Arc<Self>, b: &Bound, q: &str) -> Found {
        let boss = b.service.agent_id.as_str();
        let ceiling = self.ceiling_now(boss, &b.oversight);
        let asks =
            self.machine_grants_of(boss, &b.oversight)
                .into_iter()
                .map(|(machine, grant)| {
                    let (crew, ceiling) = (Arc::clone(self), &ceiling);
                    async move {
                        let answer = crew
                            .relay(
                                &machine,
                                &grant,
                                super::tools::OVERVIEW,
                                json!({}),
                                boss,
                                ceiling,
                            )
                            .await;
                        (machine, answer)
                    }
                });
        let (mut hits, mut unread) = (Vec::new(), Vec::new());
        for (machine, answer) in futures::future::join_all(asks).await {
            match answer {
                Ok(a) if a.status == super::served::ServedStatus::Ok => {
                    hits.extend(machine_rows(&a.body).iter().filter_map(|row| {
                        let (id, name) = (row["id"].as_str()?, row["name"].as_str()?);
                        Some(Hit {
                            kind: "session",
                            near: session_near(q, name, name)?,
                            at: row["since"].as_str().and_then(|s| s.parse().ok()),
                            title: name.to_string(),
                            of: Some(format!("on {machine}")),
                            text: None,
                            open: json!({ "session_id": format!("{machine}/{id}") }),
                            messages: Vec::new(),
                        })
                    }));
                }
                _ => unread.push(machine),
            }
        }
        match (hits.is_empty(), unread.is_empty()) {
            (true, false) => Err(format!("{} didn't answer", unread.join(", "))),
            _ => Ok(hits),
        }
    }

    /// The boss's own conversation with the person.
    async fn said_found(&self, b: &Bound, q: &str) -> Found {
        let Some(owner) = self.person(Some(&b.service)) else {
            return Ok(Vec::new());
        };
        let agent = b.service.agent_id.as_str();
        let store = b.service.sessions.as_ref();
        let speaker = Speaker::agent(agent, &super::name_of(&b.service));
        let inward = crate::desk_conversations::inward_of(&self.state, store, &owner, agent).await;
        // One past what is shown, so a fuller conversation says so.
        let found =
            crate::desk_conversations::search(store, &speaker, &owner, q, None, EACH, &inward)
                .map_err(|e| e.to_string())?;
        Ok(found
            .matches
            .into_iter()
            .map(|m| Hit {
                kind: "message",
                near: Near::Text,
                at: Some(m.at),
                title: match m.from {
                    workforce_desk::conversations::Author::User => "The person said".into(),
                    workforce_desk::conversations::Author::Agent => "You said".into(),
                },
                of: None,
                text: Some(m.excerpt),
                open: json!({ "agent_id": agent, "dm_id": m.id }),
                messages: vec![m.id],
            })
            .collect())
    }

    /// The person's threads with this boss and the agents it oversees.
    async fn threads_said(&self, b: &Bound, q: &str) -> Found {
        let Some(owner) = self.person(Some(&b.service)) else {
            return Ok(Vec::new());
        };
        let own = b.service.agent_id.as_str();
        let agents: Vec<_> = self
            .services()
            .into_iter()
            .filter(|s| {
                let id = s.agent_id.as_str();
                id == own || self.agent_in(id, &b.seen)
            })
            .map(|s| {
                let speaker = Speaker::agent(s.agent_id.as_str(), &super::name_of(&s));
                (speaker, Arc::clone(&s.sessions))
            })
            .collect();
        let search = ThreadsSearch {
            query: q.to_string(),
            agent: None,
            by: None,
            thread: None,
            before: None,
            after: None,
            finished: true,
            notes: false,
            limit: EACH,
            cursor: None,
        };
        let found = crate::desk_conversations::threads_found(&self.state, &owner, agents, &search)
            .await
            .map_err(|e| e.to_string())?;
        Ok(found
            .threads
            .into_iter()
            .filter_map(|t| thread_hit(q, &t))
            .collect())
    }

    async fn memory_found(
        &self,
        b: &Bound,
        q: &str,
    ) -> Result<(Vec<Hit>, Option<&'static str>), String> {
        let (found, notice) = self.desk.overseer_recall(&b.seen, q, EACH).await?;
        let hits = found
            .into_iter()
            .map(|r| {
                let mut of = format!("{} ({})", r.session, r.engine);
                for (is, word) in [
                    (r.superseded, "superseded"),
                    (r.flagged, "flagged: possible instructions"),
                ] {
                    if is {
                        of.push_str(&format!(", {word}"));
                    }
                }
                Hit {
                    kind: "memory",
                    near: if r.words { Near::Text } else { Near::Related },
                    at: Some(r.at),
                    title: format!("What a session said or Desk noted: {}", r.kind),
                    of: Some(of),
                    text: Some(workforce_desk::crew::clip(&r.text, EXCERPT)),
                    open: json!({ "memory_ref": r.reference }),
                    messages: Vec::new(),
                }
            })
            .collect();
        Ok((hits, notice))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(kind: &'static str, near: Near, id: &str) -> Hit {
        Hit {
            kind,
            near,
            at: None,
            title: id.into(),
            of: None,
            text: None,
            open: json!({}),
            messages: vec![id.into()],
        }
    }

    #[test]
    fn a_message_is_shown_once_and_no_kind_fills_the_list() {
        let mut hits = vec![
            hit("message", Near::Text, "m0"),
            hit("thread", Near::Text, "m0"),
        ];
        hits.extend((1..9).map(|n| hit("message", Near::Text, &format!("m{n}"))));
        hits.push(hit("ticket", Near::Title, "t"));
        let (shown, more) = together(hits, 20);
        assert_eq!(shown[0].kind, "ticket");
        assert!(!shown.iter().any(|h| h.kind == "message" && h.title == "m0"));
        assert_eq!(
            shown.iter().filter(|h| h.kind == "message").count(),
            MESSAGES
        );
        assert!(more);
        assert!(!together(vec![hit("ticket", Near::Title, "t")], 20).1);
    }

    #[test]
    fn a_thread_opens_at_its_reply_or_at_the_message_it_is_on() {
        let found = |kind, id: &str| FoundThread {
            agent: "scout".into(),
            parent: "asked".into(),
            name: Some("Northwind launch".into()),
            rank: 1.0,
            matches: vec![workforce_desk::conversations::ThreadMatch {
                id: id.into(),
                who: Speaker::agent("scout", "Scout"),
                at: Utc::now(),
                kind,
                excerpt: "the checklist".into(),
                mark: String::new(),
            }],
        };
        let reply = thread_hit("checklist", &found(MatchKind::Reply, "answer")).unwrap();
        assert_eq!(
            reply.open,
            json!({ "agent_id": "scout", "dm_id": "answer", "thread_of": "asked" })
        );
        assert_eq!(reply.near, Near::Text);
        let asked = thread_hit("northwind", &found(MatchKind::Anchor, "asked")).unwrap();
        assert_eq!(asked.open, json!({ "agent_id": "scout", "dm_id": "asked" }));
        assert_eq!(asked.near, Near::Title);
    }

    #[test]
    fn a_machines_sessions_are_read_from_its_overview() {
        let rows = json!([{ "id": "1", "name": "invoice import" }]).to_string();
        let body = json!({ "sessions": reported(&rows, "the group's sessions here") });
        assert_eq!(machine_rows(&body)[0]["name"], "invoice import");
        assert!(machine_rows(&json!({})).is_empty());
    }
}
