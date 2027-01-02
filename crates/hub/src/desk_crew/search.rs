//! `crew.search`: the boss runs the search behind the person's ⌘K, over
//! what its scope sees: tickets, sessions by name, its conversation with
//! the person and the threads of the agents it oversees, and what Desk
//! remembers of its sessions. It only reads. The order and what counts as a
//! match are [`workforce_desk::everything`]'s, as ⌘K has them, and memory is
//! read as the overseer, never as the person. Each hit names what opens it.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use crate::serve::AgentService;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use workforce_common::oversight::Oversight;
use workforce_desk::conversations::{FoundThread, MatchKind, ThreadsSearch};
use workforce_desk::everything::{in_order, session_near, Near, Place};
use workforce_desk::scope::Seen;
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
/// How long one machine has, so the rest are given before [`WITHIN`] ends.
const MACHINE_WITHIN: Duration = Duration::from_secs(10);
/// The threads read, as ⌘K reads them: the store gives the best match
/// first, and the nearest and newest of these are shown.
const THREADS_READ: usize = 50;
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

/// What one place answered.
#[derive(Default)]
struct Answer {
    hits: Vec<Hit>,
    /// It has more than it gave.
    more: bool,
    /// What of it couldn't be searched.
    missing: Vec<String>,
    /// What it says of its own search.
    notice: Option<&'static str>,
}

impl From<Vec<Hit>> for Answer {
    fn from(hits: Vec<Hit>) -> Self {
        Answer {
            hits,
            ..Answer::default()
        }
    }
}

type Found = Result<Answer, String>;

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
        at: Some(m.at),
        title: t.name.clone().unwrap_or_else(|| "A thread".into()),
        of: Some(format!("{}, said by {}", t.agent, m.who.name)),
        text: Some(m.excerpt.clone()),
        open,
        messages: t.matches.iter().map(|m| m.id.clone()).collect(),
    })
}

/// What `place` found, or that it couldn't be searched. On a task of its
/// own: a store that holds its thread holds up no other place, nor the time
/// this one has.
/// Past its time it is dropped, so none pile up on a store that hangs.
async fn within(
    limit: Duration,
    place: &'static str,
    found: impl std::future::Future<Output = Found> + Send + 'static,
) -> Answer {
    let reading = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(found));
    let why = match tokio::time::timeout(limit, reading).await {
        Ok(Ok(Ok(answer))) => return answer,
        Ok(Ok(Err(why))) => why,
        Ok(Err(e)) => {
            tracing::error!(place, error = %e, "a place crew.search reads failed");
            "something went wrong".into()
        }
        Err(_) => "it took too long".into(),
    };
    Answer {
        missing: vec![format!("{place} couldn't be searched: {why}")],
        ..Answer::default()
    }
}

/// What `machines` answered of their sessions named `q`, each with its
/// rows, or none when it didn't answer.
fn on_machines(q: &str, machines: Vec<(String, Option<Vec<Value>>)>) -> Answer {
    let mut out = Answer::default();
    for (machine, rows) in machines {
        let Some(rows) = rows else {
            out.missing.push(format!(
                "Sessions on {machine} couldn't be searched: it didn't answer"
            ));
            continue;
        };
        out.hits.extend(rows.iter().filter_map(|row| {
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
    out
}

/// The boss a search is for, as each place's own task holds it.
#[derive(Clone)]
struct For {
    crew: Arc<CrewHub>,
    service: Arc<AgentService>,
    oversight: Oversight,
    seen: Seen,
    q: String,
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
        let by = For {
            crew: Arc::clone(self),
            service: Arc::clone(&b.service),
            oversight: b.oversight.clone(),
            seen: b.seen.clone(),
            q: q.to_string(),
        };
        let (b1, b2, b3, b4, b5, b6) = (
            by.clone(),
            by.clone(),
            by.clone(),
            by.clone(),
            by.clone(),
            by,
        );
        let (tickets, sessions, machines, said, threads, memory) = tokio::join!(
            within(WITHIN, "Tickets", async move { b1.tickets().await }),
            within(WITHIN, "Sessions", async move { Ok(b2.sessions()) }),
            within(WITHIN, "Your machines' sessions", async move {
                Ok(b3.machine_sessions().await)
            }),
            within(WITHIN, "Your conversation with the person", async move {
                b4.said().await
            }),
            within(WITHIN, "Threads", async move { b5.threads().await }),
            within(
                WITHIN,
                "What Desk remembers",
                async move { b6.memory().await }
            ),
        );
        let (mut hits, mut missing, mut notes) = (Vec::new(), Vec::new(), Vec::new());
        let mut more = false;
        for found in [tickets, sessions, machines, said, threads, memory] {
            hits.extend(found.hits);
            missing.extend(found.missing);
            notes.extend(found.notice);
            more |= found.more;
        }
        let (hits, cut) = together(hits, limit);
        more |= cut;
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
}

impl For {
    async fn tickets(&self) -> Found {
        let q = self.q.as_str();
        let found = self
            .crew
            .desk
            .tickets_near(q, |g| self.seen.sees(g))
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "reading the boards for crew.search failed");
                "the boards could not be read just now".to_string()
            })?;
        let hits: Vec<Hit> = found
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
            .collect();
        Ok(hits.into())
    }

    fn sessions(&self) -> Answer {
        let hits: Vec<Hit> = self
            .crew
            .desk
            .list()
            .into_iter()
            .filter(|v| self.seen.sees(v.group.as_ref().map(|g| g.id.as_str())))
            .filter_map(|v| {
                Some(Hit {
                    kind: "session",
                    near: session_near(&self.q, v.label(), &v.name)?,
                    at: Some(v.updated_at),
                    title: v.label().to_string(),
                    of: Some(v.engine.title().to_string()),
                    text: None,
                    open: json!({ "session_id": v.id }),
                    messages: Vec::new(),
                })
            })
            .collect();
        hits.into()
    }

    /// The sessions of that name on the person's machines, each machine
    /// asked for what its grant lets this boss see.
    async fn machine_sessions(&self) -> Answer {
        let boss = self.service.agent_id.as_str();
        let ceiling = self.crew.ceiling_now(boss, &self.oversight);
        let asks = self
            .crew
            .machine_grants_of(boss, &self.oversight)
            .into_iter()
            .map(|(machine, grant)| {
                let ceiling = &ceiling;
                async move {
                    let asked = self.crew.relay_within(
                        &machine,
                        &grant,
                        super::tools::OVERVIEW,
                        json!({}),
                        (boss, ceiling),
                        MACHINE_WITHIN,
                    );
                    let rows = match tokio::time::timeout(MACHINE_WITHIN, asked).await {
                        Ok(Ok(a)) if a.status == super::served::ServedStatus::Ok => {
                            Some(machine_rows(&a.body))
                        }
                        _ => None,
                    };
                    (machine, rows)
                }
            });
        on_machines(&self.q, futures::future::join_all(asks).await)
    }

    /// The boss's own conversation with the person.
    async fn said(&self) -> Found {
        let Some(owner) = self.crew.person(Some(&self.service)) else {
            return Ok(Answer::default());
        };
        let agent = self.service.agent_id.as_str();
        let store = self.service.sessions.as_ref();
        let speaker = Speaker::agent(agent, &super::name_of(&self.service));
        let inward =
            crate::desk_conversations::inward_of(&self.crew.state, store, &owner, agent).await;
        let found = crate::desk_conversations::search(
            store, &speaker, &owner, &self.q, None, EACH, &inward,
        )
        .map_err(|e| e.to_string())?;
        let more = found.more;
        let hits = found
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
            .collect();
        Ok(Answer {
            hits,
            more,
            ..Answer::default()
        })
    }

    /// The person's threads with this boss and the agents it oversees.
    async fn threads(&self) -> Found {
        let Some(owner) = self.crew.person(Some(&self.service)) else {
            return Ok(Answer::default());
        };
        let own = self.service.agent_id.as_str();
        let agents: Vec<_> = self
            .crew
            .services()
            .into_iter()
            .filter(|s| {
                let id = s.agent_id.as_str();
                id == own || self.crew.agent_in(id, &self.seen)
            })
            .map(|s| {
                let speaker = Speaker::agent(s.agent_id.as_str(), &super::name_of(&s));
                (speaker, Arc::clone(&s.sessions))
            })
            .collect();
        let search = ThreadsSearch {
            query: self.q.clone(),
            agent: None,
            by: None,
            thread: None,
            before: None,
            after: None,
            finished: true,
            notes: false,
            limit: THREADS_READ,
            cursor: None,
        };
        let found =
            crate::desk_conversations::threads_found(&self.crew.state, &owner, agents, &search)
                .await
                .map_err(|e| e.to_string())?;
        Ok(Answer {
            hits: found
                .threads
                .iter()
                .filter_map(|t| thread_hit(&self.q, t))
                .collect(),
            more: found.more,
            ..Answer::default()
        })
    }

    async fn memory(&self) -> Found {
        let (found, notice) = self
            .crew
            .desk
            .overseer_recall(&self.seen, &self.q, EACH)
            .await?;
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
        Ok(Answer {
            hits,
            notice,
            ..Answer::default()
        })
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
        // It is as old as its best match, whatever was said in it since.
        let mut since = found(MatchKind::Reply, "answer");
        let mut later = since.matches[0].clone();
        later.at += chrono::Duration::hours(1);
        since.matches.push(later);
        let best = since.matches[0].at;
        assert_eq!(thread_hit("checklist", &since).unwrap().at, Some(best));
        let asked = thread_hit("northwind", &found(MatchKind::Anchor, "asked")).unwrap();
        assert_eq!(asked.open, json!({ "agent_id": "scout", "dm_id": "asked" }));
        assert_eq!(asked.near, Near::Title);
    }

    #[test]
    fn a_machine_that_doesnt_answer_loses_only_its_own_sessions() {
        let rows = vec![json!({ "id": "1", "name": "invoice import" })];
        let found = on_machines(
            "invoice",
            vec![("devbox".into(), Some(rows)), ("attic".into(), None)],
        );
        assert_eq!(found.hits[0].open, json!({ "session_id": "devbox/1" }));
        assert_eq!(found.missing.len(), 1);
        assert!(found.missing[0].contains("attic"), "{:?}", found.missing);
    }

    /// One that holds its thread, as a store read made synchronously does,
    /// ends in its time too; what is dropped doesn't go on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_place_that_fails_or_hangs_says_so_and_ends() {
        let short = Duration::from_millis(200);
        let failed = within(WITHIN, "Tickets", async { Err("no boards".into()) }).await;
        assert_eq!(failed.missing, ["Tickets couldn't be searched: no boards"]);
        let began = std::time::Instant::now();
        let held = within(short, "Threads", async {
            std::thread::sleep(Duration::from_secs(2));
            Ok(Answer::default())
        })
        .await;
        assert!(held.missing[0].contains("too long"), "{:?}", held.missing);
        assert!(began.elapsed() < Duration::from_secs(1));
        let going = Arc::new(());
        let on = Arc::clone(&going);
        within(short, "What Desk remembers", async move {
            std::future::pending::<()>().await;
            drop(on);
            Ok(Answer::default())
        })
        .await;
        for _ in 0..100 {
            if Arc::strong_count(&going) == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it goes on");
    }

    #[test]
    fn a_machines_sessions_are_read_from_its_overview() {
        let rows = json!([{ "id": "1", "name": "invoice import" }]).to_string();
        let body = json!({ "sessions": reported(&rows, "the group's sessions here") });
        assert_eq!(machine_rows(&body)[0]["name"], "invoice import");
        assert!(machine_rows(&json!({})).is_empty());
    }
}
