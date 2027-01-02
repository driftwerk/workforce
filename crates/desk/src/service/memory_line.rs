//! Session recall on Desk's line: `recall` and `recall_read`, for a session
//! to search what Desk remembers within its own reach.
//!
//! Its reader is built here from the line's caller and the registry's
//! record, never from the tool's input: its group (as the harvest stamps
//! it), its project (its repository's main folder, as the harvest stamps
//! it) and its work (the sessions handoff made one lineage of it). What
//! it asks can only narrow that, and the person's `memory.session_reach`
//! can only narrow the install's.
//!
//! The memory switches govern what is kept, not what is read: a session
//! whose own memory is off, in a group whose harvest is off, or recalling
//! while memory is paused still searches what was kept within its reach.
//! Forgetting is what takes rows out of reach.
//!
//! On a hub that may be a machine's both are carried to the person's own
//! computer ([`crate::memory::carried`]), which keeps the groups that bound
//! a session's reach, and answered there; with nothing to carry them, they
//! are refused. It fails closed: only a hub
//! Desk's helper wrote `[desk] machine = false` for, with nothing else of a
//! machine's about it (`agents = false`, `restore = "auto"`), is the
//! person's own computer (`MemoryOptions::machine`, set by the hub).
//!
//! A `recall_read` refused (a ref outside its reach, unknown, or malformed)
//! is logged and kept in `memory_reads` as a read with no hits, as a
//! search that found nothing is; a reach it can't name is refused before
//! anything is searched, and logged.
//!
//! Every answer reaches the model wrapped as untrusted content
//! ([`crate::memory::render`]); nothing of what was recalled is outside
//! the wrapping. Every read is kept in `memory_reads` as `session:<id>`.

use serde_json::{json, Value};
use uuid::Uuid;

use super::memory_recall::Recall;
use super::{session_item, Desk, DeskError, UNGROUPED};
use crate::memory::passage::PassageKind;
use crate::memory::reach::{bound, may_see, one_group, Reach, Reader, Row};
use crate::memory::record::Asker;
use crate::memory::render::{render, Rendered};
use crate::memory_index_store::RecallRow;
use crate::memory_store::KeptExchange;

/// How much of a hit `recall` shows, in characters.
pub const EXCERPT: usize = 400;

/// What a session reads for a ref it may not read, whether the ref is
/// malformed, unknown, or another's: the same words, so nothing can be
/// learnt by trying.
fn not_yours(reference: &str) -> String {
    format!("Nothing you may read has the ref {reference:?}; use a ref recall gave you.")
}

/// What a ref that doesn't parse is kept, logged and answered as.
const MALFORMED: &str = "<malformed>";

/// How many refused reads of one session are kept in `memory_reads` an
/// hour; past it they are only logged.
pub const REFUSALS_KEPT_PER_HOUR: u32 = 30;

/// Each session's refused reads kept this hour: since when, and how many.
static REFUSALS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<Uuid, (std::time::Instant, u32)>>,
> = std::sync::LazyLock::new(Default::default);

/// Whether `session`'s refused read at `now` is kept, within its hour's
/// [`REFUSALS_KEPT_PER_HOUR`].
fn refusal_kept(session: Uuid, now: std::time::Instant) -> bool {
    const HOUR: std::time::Duration = std::time::Duration::from_secs(60 * 60);
    let mut kept = REFUSALS.lock();
    kept.retain(|_, (since, _)| now.saturating_duration_since(*since) < HOUR);
    let (_, n) = kept.entry(session).or_insert((now, 0));
    *n += 1;
    *n <= REFUSALS_KEPT_PER_HOUR
}

const UNREACHABLE: &str = "Desk can't be reached right now; carry on without it.";

/// How `recall`'s answer names a reach.
fn reach_word(r: Reach) -> &'static str {
    match r {
        Reach::Work => "work",
        Reach::Project => "project",
        Reach::Group => "group",
    }
}

/// `text` cut to `max` characters, ending with "…" when it was cut.
fn excerpt(text: &str, max: usize) -> String {
    match text.chars().count() > max {
        true => format!(
            "{}…",
            text.chars().take(max.saturating_sub(1)).collect::<String>()
        ),
        false => text.to_string(),
    }
}

/// A recalled row's kind, as a model reads it.
fn kind_word(row: &RecallRow) -> &'static str {
    match (&row.item, row.compaction) {
        (Some(i), _) => i.kind.as_str(),
        (None, true) => "compaction",
        (None, false) => "exchange",
    }
}

/// What a recalled row says, in one block.
fn row_text(row: &RecallRow) -> String {
    match (&row.item, row.compaction) {
        (Some(_), _) => row.answer.clone(),
        (None, true) => format!("Summary: {}", row.answer),
        (None, false) => format!("Asked: {}  Answered: {}", row.ask, row.answer),
    }
}

/// Who asked, as a full exchange says it.
fn asked_by(a: Asker) -> &'static str {
    match a {
        Asker::Person => "Asked by the person",
        Asker::Desk => "Asked by Desk",
        Asker::Session => "Asked by another session",
        Asker::Unknown => "Asked",
    }
}

/// An exchange in full, as `recall_read` gives it.
fn full_text(x: &KeptExchange) -> String {
    let mut out = format!("{}: {}\n", asked_by(x.asker), x.ask);
    if !x.steps.is_empty() {
        out.push_str("Steps:\n");
        for s in &x.steps {
            let failed = if s.failed { " (failed)" } else { "" };
            out.push_str(&format!(
                "- {} {} → {}{failed}\n",
                s.tool, s.input, s.result
            ));
        }
    }
    for (what, list) in [
        ("Files", &x.files),
        ("Commands", &x.commands),
        ("Errors", &x.errors),
    ] {
        if !list.is_empty() {
            out.push_str(&format!("{what}: {}\n", list.join(", ")));
        }
    }
    match x.compaction {
        true => out.push_str(&format!("Summary: {}", x.answer)),
        false => out.push_str(&format!("Answered: {}", x.answer)),
    }
    if x.redacted > 0 {
        out.push_str(&format!("\n({} secrets hidden)", x.redacted));
    }
    out
}

/// A fresh nonce for one answer's wrapping.
fn nonce() -> String {
    Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// A session and engine's names, by session.
type Names = std::collections::HashMap<Uuid, (String, String)>;

/// Something Desk remembers, as an overseer's search finds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Recollection {
    /// What [`Desk::overseer_recall_read`] takes.
    pub reference: String,
    /// It holds every word searched for, rather than being only near.
    pub words: bool,
    /// `exchange`, `compaction`, `decision`, `todo` or `fact`.
    pub kind: &'static str,
    pub session: String,
    pub engine: String,
    pub at: chrono::DateTime<chrono::Utc>,
    pub text: String,
    pub flagged: bool,
    pub superseded: bool,
}

impl Desk {
    /// The session `caller` as a reader of session memory, from the
    /// registry: its group and project as the harvest stamps them, and its
    /// work. The hub's own runs read none.
    pub(super) async fn session_reader(&self, caller: Uuid) -> Result<Reader, String> {
        // On a machine's engine every session looks ungrouped (their groups
        // are kept by the Desk that drives it), so a group bound here would
        // be no client boundary.
        if self.0.opts.memory.machine {
            return Err(crate::memory::MACHINE_RECALL.into());
        }
        let r = self
            .0
            .state
            .lock()
            .records
            .get(&caller)
            .cloned()
            .ok_or_else(|| "Desk doesn't know this session.".to_string())?;
        if self.0.opts.hub_internal.holds(std::path::Path::new(&r.cwd))
            || crate::ledger::agent_turn(&r.cwd, &r.name)
        {
            return Err("What Desk remembers of sessions isn't open to Desk's own runs.".into());
        }
        let group = self
            .group_of_member(&session_item(caller))
            .filter(|g| g != UNGROUPED);
        let project = self.project_of(&r).await;
        Ok(Reader::Session {
            id: caller,
            group,
            project,
            // Its lineage: every session of its work, itself among them.
            work: self.work_sessions(caller),
        })
    }

    /// The names of `sessions` and their engines, as a hit shows them.
    async fn hit_names(&self, sessions: &[Uuid]) -> Result<Names, DeskError> {
        Ok(self
            .0
            .store
            .memory_names(sessions)
            .await?
            .into_iter()
            .map(|(id, name, engine)| (id, (name, engine.title().to_string())))
            .collect())
    }

    /// `recall`, for the session `caller`.
    pub(super) async fn recall_call(
        &self,
        caller: Uuid,
        query: String,
        reach: Option<Reach>,
        kinds: Option<Vec<PassageKind>>,
        limit: usize,
    ) -> Result<Value, String> {
        let reader = self.session_reader(caller).await?;
        self.recall_as(caller, &reader, query, reach, kinds, limit)
            .await
    }

    /// `recall` for the session `caller` read as `reader`: one on this
    /// computer, or one on a machine whose call Desk carried here.
    pub(super) async fn recall_as(
        &self,
        caller: Uuid,
        reader: &Reader,
        query: String,
        reach: Option<Reach>,
        kinds: Option<Vec<PassageKind>>,
        limit: usize,
    ) -> Result<Value, String> {
        let found = self
            .memory_recall(
                reader,
                &Recall {
                    q: query,
                    reach,
                    kinds,
                    limit,
                    tool: "recall",
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| self.line_memory_failed(caller, e))?;
        // The most it may cover, as this recall read it.
        let setting = found.session_reach;
        let used = reach.map_or(setting, |a| a.min(setting));
        let mut notes: Vec<String> = Vec::new();
        if reach.is_some_and(|a| a > setting) {
            notes.push(format!(
                "You asked to look across your {}; Desk lets you look only as far as your {}, so that is what was searched.",
                reach.map_or("", reach_word),
                reach_word(setting)
            ));
        }
        notes.extend(found.notice.map(str::to_string));
        let reach = reach_word(used);
        if found.hits.is_empty() {
            notes.push(format!(
                "Nothing Desk remembers within your {reach} matches."
            ));
            return Ok(json!({ "found": 0, "reach": reach, "note": notes.join(" ") }));
        }
        let mut sessions: Vec<Uuid> = found.hits.iter().map(|(r, _)| r.session).collect();
        sessions.sort();
        sessions.dedup();
        let names = self
            .hit_names(&sessions)
            .await
            .map_err(|e| self.line_memory_failed(caller, e))?;
        let refs: Vec<String> = found.hits.iter().map(|(r, _)| reference_of(r)).collect();
        let texts: Vec<String> = found
            .hits
            .iter()
            .map(|(r, _)| excerpt(&row_text(r), EXCERPT))
            .collect();
        let hits: Vec<Rendered> = found
            .hits
            .iter()
            .zip(refs.iter().zip(&texts))
            .map(|((r, _), (reference, text))| rendered(r, &names, reference, text))
            .collect();
        Ok(json!({
            "recalled": render(&hits, &nonce()),
            "found": hits.len(),
            "reach": reach,
            "note": (!notes.is_empty()).then(|| notes.join(" ")),
        }))
    }

    /// `recall_read`, for the session `caller`: the exchange or the note
    /// `reference` names, when it is within the session's reach. A ref
    /// refused is kept as a read of nothing, and logged.
    pub(super) async fn recall_read_call(
        &self,
        caller: Uuid,
        reference: String,
    ) -> Result<Value, String> {
        let reader = self.session_reader(caller).await?;
        self.recall_read_as(caller, &reader, reference).await
    }

    /// `recall_read` for the session `caller` read as `reader`.
    pub(super) async fn recall_read_as(
        &self,
        caller: Uuid,
        reader: &Reader,
        reference: String,
    ) -> Result<Value, String> {
        // The ref as it parsed, never the caller's own text: that is a
        // model's, of any length, and may hold anything.
        let reference = match parse_reference(&reference) {
            Some((true, id)) => format!("i-{id}"),
            Some((false, id)) => format!("x-{id}"),
            None => MALFORMED.to_string(),
        };
        match self.recall_read_in(caller, reader, &reference).await {
            Ok(read) => Ok(read),
            Err(Some(said)) => Err(said),
            Err(None) => {
                let kept = refusal_kept(caller, std::time::Instant::now());
                tracing::info!(
                    session = %caller,
                    reference = %reference,
                    kept,
                    "a session asked to read a ref outside its reach, or none; refused"
                );
                if kept {
                    if let Err(e) = self
                        .0
                        .store
                        .memory_read(&reader.label(), "recall_read", Some(&reference), &[], None)
                        .await
                    {
                        tracing::warn!(session = %caller, error = format!("{e:#}"), "couldn't keep a refused read of session memory");
                    }
                }
                Err(not_yours(&reference))
            }
        }
    }

    /// What `recall_read` reads for `reader`; `Err(None)` when the ref is
    /// none it may read.
    async fn recall_read_in(
        &self,
        caller: Uuid,
        reader: &Reader,
        reference: &str,
    ) -> Result<Value, Option<String>> {
        let reference = reference.to_string();
        let known = self
            .0
            .store
            .memory_groups()
            .await
            .map_err(|e| Some(self.line_memory_failed(caller, e.into())))?;
        let b = bound(reader, self.session_reach().await, None, &known);
        let Some((is_item, id)) = parse_reference(&reference) else {
            return Err(None);
        };
        let sees = |group: Option<&str>, session: Uuid, project: &str, at| {
            may_see(
                reader,
                &b,
                &Row {
                    group,
                    session,
                    project,
                    at,
                },
            )
        };
        let failed = |e: eyre::Report| Some(self.line_memory_failed(caller, e.into()));
        // What is shown, first the one asked for: each a row's facts, its
        // kind, flags and text.
        struct Shown {
            id: Uuid,
            reference: String,
            session: Uuid,
            group: Option<String>,
            at: chrono::DateTime<chrono::Utc>,
            kind: &'static str,
            noted: bool,
            flagged: bool,
            superseded: bool,
            text: String,
        }
        let mut shown: Vec<Shown> = Vec::new();
        if is_item {
            let item = self
                .0
                .store
                .memory_item(id)
                .await
                .map_err(failed)?
                .filter(|i| sees(i.group.as_deref(), i.session, &i.project, i.valid_from))
                .ok_or(None)?;
            let mut text = item.text.clone();
            if !item.source_kept {
                text.push_str("\n(The conversation it came from is no longer kept.)");
            }
            shown.push(Shown {
                id: item.id,
                reference: reference.clone(),
                session: item.session,
                group: item.group.clone(),
                at: item.valid_from,
                kind: item.kind.as_str(),
                noted: item.by != "person",
                flagged: false,
                superseded: item.valid_to.is_some(),
                text,
            });
            let sources = self
                .0
                .store
                .recall_rows(&item.sources)
                .await
                .map_err(failed)?;
            for s in sources
                .into_iter()
                .filter(|s| s.item.is_none())
                .filter(|s| sees(s.group.as_deref(), s.session, &s.project, s.at))
            {
                shown.push(Shown {
                    id: s.id,
                    reference: reference_of(&s),
                    session: s.session,
                    group: s.group.clone(),
                    at: s.at,
                    kind: kind_word(&s),
                    noted: false,
                    flagged: s.flagged,
                    superseded: false,
                    text: format!("Source. {}", row_text(&s)),
                });
            }
        } else {
            let x = self
                .0
                .store
                .memory_exchange(id)
                .await
                .map_err(failed)?
                .filter(|x| sees(x.group.as_deref(), x.session, &x.project, x.exchange.at))
                .ok_or(None)?;
            shown.push(Shown {
                id: x.id,
                reference: reference.clone(),
                session: x.session,
                group: x.group.clone(),
                at: x.exchange.at,
                kind: match x.exchange.compaction {
                    true => "compaction",
                    false => "exchange",
                },
                noted: false,
                flagged: x.flagged,
                superseded: false,
                text: full_text(&x.exchange),
            });
        }
        if matches!(reader, Reader::Overseer(_)) {
            let of: Vec<_> = shown.iter().map(|s| (s.session, s.group.clone())).collect();
            let off = self
                .memory_off(&of)
                .await
                .map_err(|e| Some(self.line_memory_failed(caller, e)))?;
            let asked = shown.first().map(|s| s.id);
            shown.retain(|s| !off.holds(s.session, s.group.as_deref()));
            // A note whose session is off, whatever its sources are of.
            if shown.first().map(|s| s.id) != asked {
                return Err(None);
            }
        }
        let mut sessions: Vec<Uuid> = shown.iter().map(|s| s.session).collect();
        sessions.sort();
        sessions.dedup();
        let names = self
            .hit_names(&sessions)
            .await
            .map_err(|e| Some(self.line_memory_failed(caller, e)))?;
        let ids: Vec<Uuid> = shown.iter().map(|s| s.id).collect();
        let group = one_group(shown.iter().map(|s| s.group.as_deref()));
        self.0
            .store
            .memory_read(
                &reader.label(),
                "recall_read",
                Some(&reference),
                &ids,
                group.as_deref(),
            )
            .await
            .map_err(failed)?;
        let hits: Vec<Rendered> = shown
            .iter()
            .map(|s| {
                let (session, engine) = name_of(&names, s.session);
                Rendered {
                    kind: s.kind,
                    noted: s.noted,
                    session,
                    engine,
                    at: s.at,
                    reference: &s.reference,
                    flagged: s.flagged,
                    superseded: s.superseded,
                    text: &s.text,
                }
            })
            .collect();
        Ok(json!({ "recalled": render(&hits, &nonce()) }))
    }

    /// What Desk remembers of `q` for an overseer that sees `seen`, at most
    /// `limit`, what holds every word first, and what to say of the search
    /// itself; kept as the overseer's read.
    pub async fn overseer_recall(
        &self,
        seen: &crate::scope::Seen,
        q: &str,
        limit: usize,
    ) -> Result<(Vec<Recollection>, Option<&'static str>), String> {
        // A machine's engine doesn't keep the groups that bound a reader.
        if self.0.opts.memory.machine {
            return Err(crate::memory::MACHINE_RECALL.into());
        }
        let failed = |e| self.line_memory_failed(Uuid::nil(), e);
        let r = Recall {
            q: q.to_string(),
            limit,
            tool: "crew.search",
            ..Default::default()
        };
        let found = self
            .memory_recall(&Reader::Overseer(seen.clone()), &r)
            .await
            .map_err(failed)?;
        let mut sessions: Vec<Uuid> = found.hits.iter().map(|(r, _)| r.session).collect();
        sessions.sort();
        sessions.dedup();
        let names = self.hit_names(&sessions).await.map_err(failed)?;
        let hits = found
            .hits
            .iter()
            .map(|(r, _)| {
                let (session, engine) = name_of(&names, r.session);
                Recollection {
                    reference: reference_of(r),
                    words: found.words.contains(&r.id),
                    kind: kind_word(r),
                    session: session.to_string(),
                    engine: engine.to_string(),
                    at: r.at,
                    text: excerpt(&row_text(r), EXCERPT),
                    flagged: r.flagged,
                    superseded: r.item.as_ref().is_some_and(|i| i.superseded),
                }
            })
            .collect();
        Ok((hits, found.notice))
    }

    /// The exchange or note `reference` names, in full, for an overseer that
    /// sees `seen`; refused in the same words whether it is another's or
    /// none. Kept as the overseer's read.
    pub async fn overseer_recall_read(
        &self,
        seen: &crate::scope::Seen,
        reference: &str,
    ) -> Result<Value, String> {
        if self.0.opts.memory.machine {
            return Err(crate::memory::MACHINE_RECALL.into());
        }
        let reader = Reader::Overseer(seen.clone());
        self.recall_read_as(Uuid::nil(), &reader, reference.to_string())
            .await
    }

    /// The words a session reads when session memory fails it, logged.
    fn line_memory_failed(&self, caller: Uuid, e: DeskError) -> String {
        match e {
            DeskError::Invalid(said) => said,
            e => {
                tracing::warn!(session = %caller, error = %e, "a session's recall failed");
                UNREACHABLE.into()
            }
        }
    }
}

/// The ref `recall_read` takes for `row`: `i-` a note's, `x-` an
/// exchange's.
fn reference_of(row: &RecallRow) -> String {
    match row.item {
        Some(_) => format!("i-{}", row.id),
        None => format!("x-{}", row.id),
    }
}

/// A ref read back: whether it is a note's, and its id.
fn parse_reference(r: &str) -> Option<(bool, Uuid)> {
    let r = r.trim();
    let (is_item, id) = match r.split_at_checked(2)? {
        ("i-", id) => (true, id),
        ("x-", id) => (false, id),
        _ => return None,
    };
    Some((is_item, Uuid::parse_str(id).ok()?))
}

/// The names `names` holds for `session`.
fn name_of(names: &Names, session: Uuid) -> (&str, &str) {
    names
        .get(&session)
        .map_or(("a session", "unknown engine"), |(n, e)| {
            (n.as_str(), e.as_str())
        })
}

/// One recalled row as a model reads it.
fn rendered<'a>(
    row: &'a RecallRow,
    names: &'a Names,
    reference: &'a str,
    text: &'a str,
) -> Rendered<'a> {
    let (session, engine) = name_of(names, row.session);
    Rendered {
        kind: kind_word(row),
        noted: row.item.as_ref().is_some_and(|i| i.noted),
        session,
        engine,
        at: row.at,
        reference,
        flagged: row.flagged,
        superseded: row.item.as_ref().is_some_and(|i| i.superseded),
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_read_back_strictly() {
        let id = Uuid::from_u128(7);
        assert_eq!(parse_reference(&format!("x-{id}")), Some((false, id)));
        assert_eq!(parse_reference(&format!(" i-{id} ")), Some((true, id)));
        for bad in ["", "x-", "x-nope", &format!("y-{id}"), &id.to_string(), "é"] {
            assert_eq!(parse_reference(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_sessions_refusals_are_kept_up_to_its_hours_cap() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let now = std::time::Instant::now();
        let kept = (0..REFUSALS_KEPT_PER_HOUR + 5)
            .filter(|_| refusal_kept(a, now))
            .count();
        assert_eq!(kept, REFUSALS_KEPT_PER_HOUR as usize);
        assert!(refusal_kept(b, now), "another session's own");
        let later = now + std::time::Duration::from_secs(60 * 60 + 1);
        assert!(refusal_kept(a, later), "a new hour");
    }

    #[test]
    fn an_excerpt_is_cut_by_characters() {
        let long = "é".repeat(EXCERPT + 5);
        let cut = excerpt(&long, EXCERPT);
        assert_eq!(cut.chars().count(), EXCERPT);
        assert!(cut.ends_with('…'));
        assert_eq!(excerpt("a\n  b", EXCERPT), "a\n  b", "as it was said");
    }
}
