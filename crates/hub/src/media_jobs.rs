//! The jobs a media provider is making things by (`media.video_jobs`): the
//! store the tool that starts one writes to ([`Jobs`]), and what follows each
//! to its end does ([`Held`]).
//!
//! What came of a request is saved by the job's own token, so it holds
//! however late it comes. Everything after is saved by the lease it was done
//! under, so an instance that lost its claim changes nothing.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{bail, eyre, Context, Result};
use serde_json::Value;
use tokio_postgres::Row;
use uuid::Uuid;
use workforce_skills::adapters::media::jobs::{
    Begun, Down, Jobs, Made, NewJob, Place, Standing, State, LOST_AFTER,
};
use workforce_skills::adapters::media::ledger::REMEMBERED;

use crate::media_store::PgMediaStore;

/// How long after the person heard how it ended a job is kept.
const KEPT: Duration = Duration::from_secs(14 * 24 * 3600);
/// How soon after its request was taken a job is first looked at.
const FIRST_LOOK: Duration = Duration::from_secs(10);

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

fn state(word: &str) -> Result<State> {
    State::ALL
        .into_iter()
        .find(|s| s.word() == word)
        .ok_or_else(|| eyre!("a job in no known state: {word}"))
}

fn made(row: &Row) -> Result<Option<Made>> {
    row.try_get::<_, Option<Value>>("file")?
        .map(serde_json::from_value)
        .transpose()
        .context("reading a job's file")
}

/// How a job ended with nothing to show, though it may have been charged for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lost {
    /// It was made, and can't be brought in.
    Made,
    /// Its provider no longer knows it.
    Forgotten,
}

impl Lost {
    const ALL: [Lost; 2] = [Lost::Made, Lost::Forgotten];

    fn word(self) -> &'static str {
        match self {
            Lost::Made => "made",
            Lost::Forgotten => "forgotten",
        }
    }

    /// What is known of it, for the agent, before why.
    fn said(self) -> &'static str {
        match self {
            Lost::Made => "it was made and charged for, but couldn't be brought in",
            Lost::Forgotten => "it may have been made and charged for",
        }
    }
}

fn lost(row: &Row) -> Result<Option<Lost>> {
    row.try_get::<_, Option<&str>>("lost")?
        .map(|word| {
            Lost::ALL
                .into_iter()
                .find(|l| l.word() == word)
                .ok_or_else(|| eyre!("a job lost in no known way: {word}"))
        })
        .transpose()
}

/// A job this instance follows, until its lease ends.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    pub id: Uuid,
    lease: Uuid,
    pub owner: String,
    pub agent: String,
    pub service: String,
    pub account: String,
    pub region: String,
    pub key_print: String,
    pub state: State,
    pub tool: String,
    pub model: String,
    pub stem: String,
    pub deliver: bool,
    pub place: Place,
    pub provider_id: Option<String>,
    pub made: Option<Made>,
    pub why: Option<String>,
    /// Set on a failed one that may have been charged for.
    pub lost: Option<Lost>,
    /// How often in a row it couldn't be moved on.
    pub tries: u32,
    pub submitted_at: Option<DateTime<Utc>>,
    /// Whether the person heard that it can't be checked.
    pub warned: bool,
}

impl Held {
    fn of(row: &Row) -> Result<Self> {
        let tries: i32 = row.try_get("tries")?;
        Ok(Self {
            id: row.try_get("id")?,
            lease: row.try_get("lease")?,
            owner: row.try_get("owner")?,
            agent: row.try_get("agent")?,
            service: row.try_get("service")?,
            account: row.try_get("account")?,
            region: row.try_get("region")?,
            key_print: row.try_get("key_print")?,
            state: state(row.try_get("state")?)?,
            tool: row.try_get("tool")?,
            model: row.try_get("model")?,
            stem: row.try_get("stem")?,
            deliver: row.try_get("deliver")?,
            place: serde_json::from_value(row.try_get("place")?)
                .context("reading where a job was asked for")?,
            provider_id: row.try_get("provider_id")?,
            made: made(row)?,
            why: row.try_get("why")?,
            lost: lost(row)?,
            tries: u32::try_from(tries).unwrap_or(0),
            submitted_at: row.try_get("submitted_at")?,
            warned: row
                .try_get::<_, Option<DateTime<Utc>>>("warned_at")?
                .is_some(),
        })
    }
}

#[async_trait]
impl Jobs for PgMediaStore {
    async fn begin(&self, job: &NewJob) -> Result<Down> {
        let begun = Begun {
            id: Uuid::new_v4(),
            token: Uuid::new_v4(),
        };
        let place = serde_json::to_value(&job.place)?;
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        // One nobody knows the end of holds its request back for a day.
        tx.execute(
            "UPDATE video_jobs SET blocking = false WHERE print = $1 AND blocking \
             AND state = 'unknown' AND created_at < now() - make_interval(secs => $2)",
            &[&job.print, &secs(REMEMBERED)],
        )
        .await?;
        let ours = tx
            .execute(
                "INSERT INTO video_jobs (id, token, owner, agent, service, account, region, \
                 key_print, print, tool, model, stem, deliver, place, due_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, \
                 now() + make_interval(secs => $15)) \
                 ON CONFLICT (print) WHERE blocking DO NOTHING",
                &[
                    &begun.id,
                    &begun.token,
                    &job.person,
                    &job.agent,
                    &job.service,
                    &job.account,
                    &job.region,
                    &job.key_print,
                    &job.print,
                    &job.tool,
                    &job.model,
                    &job.stem,
                    &job.deliver,
                    &place,
                    &secs(LOST_AFTER),
                ],
            )
            .await?;
        if ours == 1 {
            tx.commit().await?;
            return Ok(Down::Ours(begun));
        }
        let before = tx
            .query_opt(
                "SELECT id, created_at FROM video_jobs WHERE print = $1 AND blocking",
                &[&job.print],
            )
            .await?;
        // One that ended in between; the next try finds it gone.
        let Some(row) = before else {
            bail!("the same request ended just now; ask again");
        };
        Ok(Down::Before {
            id: row.try_get(0)?,
            sent: row.try_get(1)?,
        })
    }

    async fn accepted(&self, job: Begun, provider_id: &str) -> Result<()> {
        let conn = self.pool.get().await?;
        // Whoever was told nobody knows hears what comes of it after all.
        let saved = conn
            .execute(
                "UPDATE video_jobs SET state = 'submitted', provider_id = $3, why = NULL, \
                 submitted_at = now(), ended_at = NULL, told_at = NULL, tries = 0, \
                 lease = NULL, leased_until = NULL, \
                 due_at = now() + make_interval(secs => $4) \
                 WHERE id = $1 AND token = $2 AND provider_id IS NULL \
                 AND state IN ('submitting', 'unknown')",
                &[&job.id, &job.token, &provider_id, &secs(FIRST_LOOK)],
            )
            .await?;
        if saved == 0 {
            // Saved by an earlier try whose answer was lost, or erased with
            // the person. Trying again changes neither.
            tracing::debug!(job = %job.id, "a job's id was saved already, or the job is gone");
        }
        Ok(())
    }

    async fn unsent(&self, job: Begun, failed: bool, why: &str, told: bool) -> Result<()> {
        let end = if failed {
            State::Failed
        } else {
            State::Unknown
        };
        let conn = self.pool.get().await?;
        // One saved so late that it was taken for unknown: whoever was told
        // that hears how it ended after all.
        conn.execute(
            "UPDATE video_jobs SET state = $3, why = $4, blocking = $5, ended_at = now(), \
             told_at = CASE WHEN $6 AND state IN ('submitting', $3) THEN now() END, \
             due_at = now(), tries = 0, \
             lease = NULL, leased_until = NULL \
             WHERE id = $1 AND token = $2 AND provider_id IS NULL \
             AND state IN ('submitting', 'unknown')",
            &[&job.id, &job.token, &end.word(), &why, &!failed, &told],
        )
        .await?;
        Ok(())
    }

    async fn standing(&self, id: Uuid, person: &str, agent: &str) -> Result<Option<Standing>> {
        let conn = self.pool.get().await?;
        conn.query_opt(
            "SELECT state, model, account, file, why, lost FROM video_jobs \
             WHERE id = $1 AND owner = $2 AND agent = $3",
            &[&id, &person, &agent],
        )
        .await?
        .map(|row| {
            let why: Option<String> = row.try_get("why")?;
            let why = match lost(&row)? {
                Some(lost) => Some(format!("{}: {}", lost.said(), why.unwrap_or_default())),
                None => why,
            };
            Ok(Standing {
                state: state(row.try_get("state")?)?,
                model: row.try_get("model")?,
                account: row.try_get("account")?,
                made: made(&row)?,
                why,
            })
        })
        .transpose()
    }
}

/// What following a job does. Each `bool` says whether the claim still held.
impl PgMediaStore {
    /// Claims up to `limit` jobs with something to do, for `lease`: no other
    /// instance takes them before.
    pub async fn due(&self, limit: i64, lease: Duration) -> Result<Vec<Held>> {
        let conn = self.pool.get().await?;
        conn.query(
            "UPDATE video_jobs SET lease = gen_random_uuid(), \
             leased_until = now() + make_interval(secs => $2) \
             WHERE id IN (SELECT id FROM video_jobs \
                 WHERE told_at IS NULL AND due_at <= now() \
                 AND (leased_until IS NULL OR leased_until <= now()) \
                 ORDER BY due_at LIMIT $1 FOR UPDATE SKIP LOCKED) \
             RETURNING *",
            &[&limit, &secs(lease)],
        )
        .await?
        .iter()
        .map(Held::of)
        .collect()
    }

    /// Lets go of `job` until `wait` is over. `why` is what is in the way,
    /// if anything is.
    pub async fn later(&self, job: &Held, wait: Duration, why: Option<&str>) -> Result<bool> {
        let conn = self.pool.get().await?;
        let held = conn
            .execute(
                "UPDATE video_jobs SET due_at = now() + make_interval(secs => $3), \
                 why = CASE WHEN state = 'submitted' THEN $4 ELSE why END, \
                 tries = CASE WHEN $4::text IS NULL THEN 0 ELSE tries + 1 END, \
                 lease = NULL, leased_until = NULL WHERE id = $1 AND lease = $2",
                &[&job.id, &job.lease, &secs(wait), &why],
            )
            .await?;
        Ok(held == 1)
    }

    /// `job` was made, and is kept as `file`. The claim is kept, to tell of
    /// it.
    pub async fn made(&self, job: &Held, file: &Made) -> Result<bool> {
        let file = serde_json::to_value(file)?;
        let conn = self.pool.get().await?;
        let held = conn
            .execute(
                "UPDATE video_jobs SET state = 'made', file = $3, why = NULL, tries = 0, \
                 blocking = false, ended_at = now() \
                 WHERE id = $1 AND lease = $2 AND state = 'submitted'",
                &[&job.id, &job.lease, &file],
            )
            .await?;
        Ok(held == 1)
    }

    /// `job` came to nothing, for `why`, and was `lost` if it may have been
    /// charged for all the same. One still `submitting` was never
    /// answered, and so may have been made: it is `unknown`, and goes on
    /// holding its request back.
    pub async fn ended(&self, job: &Held, why: &str, lost: Option<Lost>) -> Result<bool> {
        let conn = self.pool.get().await?;
        let held = conn
            .execute(
                "UPDATE video_jobs SET why = $3, lost = $4, tries = 0, ended_at = now(), \
                 blocking = (state = 'submitting'), \
                 state = CASE state WHEN 'submitting' THEN 'unknown' ELSE 'failed' END \
                 WHERE id = $1 AND lease = $2 AND state IN ('submitting', 'submitted')",
                &[&job.id, &job.lease, &why, &lost.map(Lost::word)],
            )
            .await?;
        Ok(held == 1)
    }

    /// The person heard that `job` can't be checked for now.
    pub async fn warned(&self, job: &Held) -> Result<bool> {
        let conn = self.pool.get().await?;
        let held = conn
            .execute(
                "UPDATE video_jobs SET warned_at = now() WHERE id = $1 AND lease = $2",
                &[&job.id, &job.lease],
            )
            .await?;
        Ok(held == 1)
    }

    /// The person heard how `job` ended, or asked not to: nothing is left to
    /// do for it.
    pub async fn told(&self, job: &Held) -> Result<bool> {
        let conn = self.pool.get().await?;
        let held = conn
            .execute(
                "UPDATE video_jobs SET told_at = now(), lease = NULL, leased_until = NULL \
                 WHERE id = $1 AND lease = $2 AND state IN ('made', 'failed', 'unknown')",
                &[&job.id, &job.lease],
            )
            .await?;
        Ok(held == 1)
    }

    /// Lets go of the jobs told of two weeks ago.
    pub async fn prune_jobs(&self) -> Result<u64> {
        let conn = self.pool.get().await?;
        Ok(conn
            .execute(
                "DELETE FROM video_jobs WHERE told_at < now() - make_interval(secs => $1)",
                &[&secs(KEPT)],
            )
            .await?)
    }

    /// Everyone with jobs kept, with how many each.
    pub async fn job_owners(&self) -> Result<Vec<(String, usize)>> {
        let conn = self.pool.get().await?;
        Ok(conn
            .query("SELECT owner, count(*) FROM video_jobs GROUP BY owner", &[])
            .await?
            .iter()
            .map(|row| {
                let held: i64 = row.get(1);
                (row.get(0), usize::try_from(held).unwrap_or(usize::MAX))
            })
            .collect())
    }

    /// How many jobs are kept under any of `names`.
    pub async fn jobs_held(&self, names: &[String]) -> Result<usize> {
        let conn = self.pool.get().await?;
        let held: i64 = conn
            .query_one(
                "SELECT count(*) FROM video_jobs WHERE owner = ANY($1)",
                &[&names],
            )
            .await?
            .get(0);
        Ok(usize::try_from(held).unwrap_or(usize::MAX))
    }

    /// Hands the jobs kept under any of `names` to `into`, who hears how
    /// they end.
    pub async fn reassign_jobs(&self, names: &[String], into: &str) -> Result<u64> {
        let conn = self.pool.get().await?;
        Ok(conn
            .execute(
                "UPDATE video_jobs SET owner = $2 WHERE owner = ANY($1)",
                &[&names, &into],
            )
            .await?)
    }

    /// Erases the jobs kept under any of `names`.
    pub async fn erase_jobs(&self, names: &[String]) -> Result<u64> {
        let conn = self.pool.get().await?;
        Ok(conn
            .execute("DELETE FROM video_jobs WHERE owner = ANY($1)", &[&names])
            .await?)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::future::Future;

    use workforce_postgres::test_support::with_test_pool;

    use super::*;

    const LEASE: Duration = Duration::from_secs(660);

    pub(crate) async fn stored<F: Future<Output = ()>>(
        test: impl FnOnce(PgMediaStore, PgMediaStore) -> F,
    ) {
        with_test_pool(PgMediaStore::build_pool, |pool| async move {
            let one = PgMediaStore::with_pool(pool.clone()).await.unwrap();
            let two = PgMediaStore::with_pool(pool).await.unwrap();
            test(one, two).await;
        })
        .await;
    }

    pub(crate) fn asked(print: &str) -> NewJob {
        NewJob {
            person: "robin".into(),
            agent: "director".into(),
            service: "seedance".into(),
            account: "studio".into(),
            region: "asia".into(),
            key_print: "digest".into(),
            print: print.into(),
            tool: "seedance.video".into(),
            model: "seedance-9".into(),
            stem: "a-red-kite".into(),
            deliver: true,
            place: Place {
                session: Some("s1".into()),
                ..Place::default()
            },
        }
    }

    pub(crate) async fn begun(store: &PgMediaStore, print: &str) -> Begun {
        match store.begin(&asked(print)).await.unwrap() {
            Down::Ours(begun) => begun,
            before => panic!("{before:?}"),
        }
    }

    pub(crate) async fn is_held_back(store: &PgMediaStore, print: &str) -> bool {
        matches!(
            store.begin(&asked(print)).await.unwrap(),
            Down::Before { .. }
        )
    }

    /// As if `hours` had gone by for every job, its leases too.
    pub(crate) async fn pass(store: &PgMediaStore, hours: i32) {
        let conn = store.pool.get().await.unwrap();
        conn.execute(
            "UPDATE video_jobs SET created_at = created_at - make_interval(hours => $1), \
             due_at = due_at - make_interval(hours => $1), \
             leased_until = leased_until - make_interval(hours => $1), \
             told_at = told_at - make_interval(hours => $1)",
            &[&hours],
        )
        .await
        .unwrap();
    }

    async fn only(store: &PgMediaStore) -> Held {
        let mut due = store.due(5, LEASE).await.unwrap();
        assert_eq!(due.len(), 1, "{due:?}");
        due.remove(0)
    }

    pub(crate) async fn standing(store: &PgMediaStore, id: Uuid) -> Standing {
        let standing = store.standing(id, "robin", "director").await.unwrap();
        standing.expect("the job is kept")
    }

    fn file() -> Made {
        Made {
            id: "art_1".into(),
            mime: "video/mp4".into(),
            filename: "a-red-kite.mp4".into(),
            bytes: 9,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_same_job_is_sent_by_one_instance_until_it_ends() {
        stored(|one, two| async move {
            let (a, b) = (asked("p"), asked("p"));
            let (first, second) = tokio::join!(one.begin(&a), two.begin(&b));
            let (first, second) = (first.unwrap(), second.unwrap());
            let (ours, before) = match (first, second) {
                (Down::Ours(ours), Down::Before { id, sent })
                | (Down::Before { id, sent }, Down::Ours(ours)) => (ours, (id, sent)),
                both => panic!("{both:?}"),
            };
            assert_eq!(before.0, ours.id);
            assert!((Utc::now() - before.1).num_seconds().abs() < 60);
            begun(&two, "other").await;

            one.accepted(ours, "cgt-1").await.unwrap();
            pass(&one, 48).await;
            assert!(is_held_back(&two, "p").await, "it is still being made");
            one.unsent(ours, true, "late", false).await.unwrap();
            assert!(is_held_back(&two, "p").await, "it was taken");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_that_failed_can_be_asked_for_again_and_an_unknown_one_after_a_day() {
        stored(|one, _| async move {
            let failed = begun(&one, "p").await;
            one.unsent(failed, true, "not allowed", true).await.unwrap();
            let unknown = begun(&one, "p").await;
            one.unsent(unknown, false, "no answer", true).await.unwrap();
            assert!(is_held_back(&one, "p").await);
            assert_eq!(standing(&one, unknown.id).await.state, State::Unknown);
            assert!(one.due(5, LEASE).await.unwrap().is_empty(), "both told");
            pass(&one, 25).await;
            begun(&one, "p").await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hub_that_died_sending_leaves_a_job_unknown_and_a_late_id_brings_it_back() {
        stored(|one, two| async move {
            let sent = begun(&one, "p").await;
            assert!(one.due(5, LEASE).await.unwrap().is_empty(), "too soon");
            pass(&one, 1).await;
            let lost = only(&two).await;
            assert_eq!(lost.state, State::Submitting);
            assert!(two.ended(&lost, "the hub stopped", None).await.unwrap());
            assert_eq!(standing(&one, sent.id).await.state, State::Unknown);
            assert!(is_held_back(&one, "p").await);

            // Its id comes while the person is being told nobody knows.
            one.accepted(sent, "cgt-1").await.unwrap();
            assert!(!two.told(&lost).await.unwrap());
            assert_eq!(standing(&one, sent.id).await.state, State::Submitted);
            pass(&one, 1).await;
            assert_eq!(only(&one).await.provider_id.as_deref(), Some("cgt-1"));

            // Saving it once more changes nothing.
            one.accepted(sent, "cgt-2").await.unwrap();
            pass(&one, 1).await;
            assert_eq!(only(&one).await.provider_id.as_deref(), Some("cgt-1"));
        })
        .await;
    }

    /// The turn that asked heard it was refused, and the person, while the
    /// database was away, that nobody knew.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_saved_late_is_told_to_whoever_heard_it_was_unknown() {
        stored(|one, _| async move {
            let sent = begun(&one, "p").await;
            pass(&one, 1).await;
            let lost = only(&one).await;
            assert!(one.ended(&lost, "the hub stopped", None).await.unwrap());
            assert!(one.told(&lost).await.unwrap());
            one.unsent(sent, true, "not allowed", true).await.unwrap();
            pass(&one, 1).await;
            let job = only(&one).await;
            assert_eq!(job.state, State::Failed);
            assert_eq!(job.why.as_deref(), Some("not allowed"));
            assert!(!is_held_back(&one, "p").await);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_is_followed_by_one_instance_and_one_that_lost_it_changes_nothing() {
        stored(|one, two| async move {
            let sent = begun(&one, "p").await;
            one.accepted(sent, "cgt-1").await.unwrap();
            pass(&one, 1).await;
            let first = only(&one).await;
            assert!(two.due(5, LEASE).await.unwrap().is_empty());
            pass(&one, 1).await;
            let second = only(&two).await;
            assert!(!one.made(&first, &file()).await.unwrap());
            assert!(!one.ended(&first, "gone", None).await.unwrap());
            assert!(!one.later(&first, LEASE, None).await.unwrap());

            assert!(two.made(&second, &file()).await.unwrap());
            assert!(
                !two.ended(&second, "gone", None).await.unwrap(),
                "it was made"
            );
            assert!(!one.told(&first).await.unwrap());
            let now = standing(&one, sent.id).await;
            assert_eq!((now.state, now.made), (State::Made, Some(file())));

            // Told once, and gone two weeks after.
            assert!(two.told(&second).await.unwrap());
            pass(&one, 24).await;
            assert!(one.due(5, LEASE).await.unwrap().is_empty());
            assert_eq!(one.prune_jobs().await.unwrap(), 0);
            pass(&one, 14 * 24).await;
            assert_eq!(one.prune_jobs().await.unwrap(), 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn trouble_is_counted_until_a_look_succeeds() {
        stored(|one, _| async move {
            let sent = begun(&one, "p").await;
            one.accepted(sent, "cgt-1").await.unwrap();
            for tries in 0..2 {
                pass(&one, 1).await;
                let job = only(&one).await;
                assert_eq!(job.tries, tries);
                one.later(&job, FIRST_LOOK, Some("away")).await.unwrap();
            }
            assert_eq!(standing(&one, sent.id).await.why.as_deref(), Some("away"));
            pass(&one, 1).await;
            let job = only(&one).await;
            one.later(&job, FIRST_LOOK, None).await.unwrap();
            pass(&one, 1).await;
            let job = only(&one).await;
            assert_eq!((job.tries, job.why), (0, None));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_is_its_askers_and_moves_and_goes_with_them() {
        stored(|one, _| async move {
            let sent = begun(&one, "p").await;
            for (person, agent) in [("sam", "director"), ("robin", "other")] {
                let theirs = one.standing(sent.id, person, agent).await.unwrap();
                assert_eq!(theirs, None);
            }
            let robin = ["robin".to_string()];
            assert_eq!(one.job_owners().await.unwrap(), [("robin".to_string(), 1)]);
            assert_eq!(one.reassign_jobs(&robin, "sam").await.unwrap(), 1);
            assert_eq!(one.jobs_held(&robin).await.unwrap(), 0);
            assert_eq!(one.erase_jobs(&["sam".to_string()]).await.unwrap(), 1);
            assert!(one.job_owners().await.unwrap().is_empty());
        })
        .await;
    }
}
