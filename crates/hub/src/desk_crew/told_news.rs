//! What a wake-up leaves to the boss's update (DW-1231): at Watch and
//! Suggest a wake-up's check-in and the update are one kind of post, so a
//! session's turn end the update tells by its account, or a question it
//! lists, isn't said again by a wake-up's line. A turn end waits, bounded,
//! for its account first; one whose account comes too late is said by its
//! line, and its update then tells only what the account adds.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::oversight::Oversight;
use workforce_desk::open_item::WAITING_KEY;
use workforce_desk::update::{Pending, Told, UpdateState};

use super::watcher::{News, Trigger};
use super::CrewHub;
use crate::serve::AgentService;

/// How long a line said of a turn end waits for its account to be folded
/// into what the person was told.
const LINED_FOR: chrono::TimeDelta = chrono::TimeDelta::days(1);

/// A turn end a wake-up said by its line before its account came: when it
/// ended, and what the person had been told of its session then.
#[derive(Debug, Clone)]
pub(super) struct Lined {
    at: DateTime<Utc>,
    told: Option<Told>,
}

impl CrewHub {
    /// Wakes `service`'s boss with `triggers` under its mind (held for
    /// `what`), where its update tells them once the turn ends they say
    /// have their accounts, waited for outside the mind ([`Self::settle`]).
    pub(super) async fn wake_settled(
        &self,
        service: Arc<AgentService>,
        o: Oversight,
        triggers: Vec<Trigger>,
        what: &'static str,
    ) -> bool {
        let boss = service.agent_id.to_string();
        let settled = match self.tells_updates(&boss, &o) {
            true => self.settle(&triggers).await,
            false => HashSet::new(),
        };
        self.with_mind(&boss, what, self.wake(service, o, triggers, &settled))
            .await
    }

    /// Whether `boss`'s wake-ups and its update are one kind of post: at
    /// Watch or Suggest with updates on, run the old way.
    pub(super) fn tells_updates(&self, boss: &str, o: &Oversight) -> bool {
        o.updates.enabled && !self.orchestrates(boss) && !self.level_now(boss, o).0.acts()
    }

    /// The sessions whose turn ends `triggers` say have their accounts,
    /// waited for together at most [`super::Timing::gather`].
    async fn settle(&self, triggers: &[Trigger]) -> HashSet<Uuid> {
        let news: HashSet<News> = triggers.iter().filter_map(|t| t.news).collect();
        let within = self.timing.gather;
        futures::future::join_all(news.into_iter().map(|n| async move {
            self.desk
                .account_settled(n.session, n.at, within)
                .await
                .then_some(n.session)
        }))
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    /// Which of `triggers` the boss's update tells: the one `carried` with
    /// the wake-up's check-in, or the last to go.
    pub(super) async fn already_told(
        &self,
        boss: &str,
        triggers: &[Trigger],
        settled: &HashSet<Uuid>,
        carried: Option<&Pending>,
    ) -> Vec<bool> {
        let last = match triggers.iter().any(|t| t.news.is_some()) {
            true => self
                .desk
                .store()
                .update_state(boss, Utc::now())
                .await
                .ok()
                .and_then(|s| s.last_update_at),
            false => None,
        };
        let mut asks = self.told_asks.lock().get(boss).cloned().unwrap_or_default();
        if let Some(p) = carried {
            asks.extend(self.asks_of(p).await);
        }
        triggers
            .iter()
            .map(|t| told(t, settled, carried, last, &asks))
            .collect()
    }

    /// The keys of the items `p` puts to the person.
    async fn asks_of(&self, p: &Pending) -> Vec<String> {
        let ids: Vec<Uuid> = p
            .update
            .waiting
            .iter()
            .map(|w| w.item_id.as_str())
            .chain(p.update.needs_you.iter().map(|n| n.item_id.as_str()))
            .filter_map(|id| id.parse().ok())
            .collect();
        if ids.is_empty() {
            return Vec::new();
        }
        match self.desk.store().open_items_of(&ids).await {
            Ok(items) => items.into_iter().map(|i| i.dedupe_key).collect(),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "reading what an update asks failed");
                Vec::new()
            }
        }
    }

    /// `boss`'s person was told `p`: what it asks stays told until the next
    /// update, for its wake-ups to leave be.
    pub(super) async fn asks_told(&self, boss: &str, p: &Pending) {
        let asks = self.asks_of(p).await;
        self.told_asks.lock().insert(boss.to_string(), asks);
    }

    /// `boss`'s wake-up said `news` by its lines before their accounts came:
    /// kept, so its update tells only what each account adds.
    pub(super) async fn lined(&self, boss: &str, news: &[News]) {
        if news.is_empty() {
            return;
        }
        let told = match self.desk.store().update_state(boss, Utc::now()).await {
            Ok(s) => s.told,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "reading what the person was told failed");
                return;
            }
        };
        let mut lined = self.lined.lock();
        for n in news {
            lined.insert(
                (boss.to_string(), n.session),
                Lined {
                    at: n.at,
                    told: told.get(&n.session).cloned(),
                },
            );
        }
    }

    /// Folds into `state` what `boss`'s wake-ups said by their lines of
    /// turn ends whose accounts came since: each account's done lines told,
    /// what it does next and waits on as the person knew it, so the update
    /// tells only what the account adds. Kept with the state.
    pub(super) async fn fold_lined(&self, boss: &str, state: &mut UpdateState) {
        let caught: HashMap<Uuid, Lined> = {
            let mut lined = self.lined.lock();
            let now = Utc::now();
            lined.retain(|_, l| now - l.at < LINED_FOR);
            let keys: Vec<(String, Uuid)> = lined
                .iter()
                .filter(|((b, s), l)| b == boss && self.desk.account_caught_up_with(*s, l.at))
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| lined.remove(&k).map(|l| (k.1, l)))
                .collect()
        };
        if caught.is_empty() {
            return;
        }
        let ids: Vec<Uuid> = caught.keys().copied().collect();
        let accounts = match self.desk.session_accounts_of(&ids).await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(error = %e, "reading the accounts a wake-up said failed");
                return;
            }
        };
        for a in accounts {
            let Some(l) = caught.get(&a.session) else {
                continue;
            };
            let told = Told {
                done_at: Told::of(&a).done_at,
                ..l.told.clone().unwrap_or_default()
            };
            state.told.insert(a.session, told);
        }
        if let Err(e) = self.desk.store().update_told(boss, &state.told).await {
            tracing::warn!(error = %format!("{e:#}"), "keeping what a wake-up said failed");
        }
    }
}

/// Whether the boss's update tells what `t` says:
/// - a turn end whose account caught up (`settled`), when the update
///   `carried` names its session, or the last went (`last`) after it;
/// - a question it puts to the person (`asks`), unless `t` reminds of it.
fn told(
    t: &Trigger,
    settled: &HashSet<Uuid>,
    carried: Option<&Pending>,
    last: Option<DateTime<Utc>>,
    asks: &[String],
) -> bool {
    let news = t.news.is_some_and(|n| {
        settled.contains(&n.session)
            && (carried.is_some_and(|p| {
                p.update
                    .sessions
                    .iter()
                    .any(|s| s.session_id == n.session.to_string())
            }) || last.is_some_and(|l| l >= n.at))
    });
    let asked = !t.line.starts_with(super::watcher::REMINDER)
        && t.about
            .as_deref()
            .is_some_and(|about| asks.iter().any(|k| covers(k, about)));
    news || asked
}

/// Whether the item keyed `key` is the question a wake-up keys `about`:
/// the same key, or what the same session waits on the person for.
fn covers(key: &str, about: &str) -> bool {
    if key == about {
        return true;
    }
    let mut parts = about.splitn(3, ':');
    let (Some(kind), Some(session)) = (parts.next(), parts.next()) else {
        return false;
    };
    matches!(kind, "asked" | "needs" | "waiting")
        && key
            .strip_prefix(WAITING_KEY)
            .and_then(|rest| rest.split(':').next())
            == Some(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger(news: Option<News>, about: Option<&str>, line: &str) -> Trigger {
        Trigger {
            news,
            about: about.map(str::to_string),
            ..Trigger::line(line.into())
        }
    }

    #[test]
    fn a_turn_end_is_told_only_once_its_account_caught_up_and_an_update_says_it() {
        let s = Uuid::new_v4();
        let at = Utc::now();
        let t = trigger(Some(News { session: s, at }), None, "acme-web finished");
        let settled = HashSet::from([s]);
        let after = Some(at + chrono::TimeDelta::seconds(5));
        let before = Some(at - chrono::TimeDelta::seconds(5));
        assert!(told(&t, &settled, None, after, &[]));
        assert!(
            !told(&t, &settled, None, before, &[]),
            "an update before it"
        );
        assert!(
            !told(&t, &HashSet::new(), None, after, &[]),
            "its account late"
        );
        assert!(!told(
            &Trigger::line("x".into()),
            &settled,
            None,
            after,
            &[]
        ));
    }

    #[test]
    fn a_question_is_told_by_its_key_or_its_sessions_wait_on_the_person_but_reminded_of_again() {
        let s = Uuid::new_v4();
        let asks = vec![format!("{WAITING_KEY}{s}:1700000000000000")];
        let asked = format!("asked:{s}:Which port?");
        assert!(told(
            &trigger(None, Some(&asked), "asks"),
            &HashSet::new(),
            None,
            None,
            &asks
        ));
        let reminder = format!("{}asks", super::super::watcher::REMINDER);
        assert!(!told(
            &trigger(None, Some(&asked), &reminder),
            &HashSet::new(),
            None,
            None,
            &asks
        ));
        let other = format!("asked:{}:Which port?", Uuid::new_v4());
        assert!(!told(
            &trigger(None, Some(&other), "asks"),
            &HashSet::new(),
            None,
            None,
            &asks
        ));
        let approval = format!("approval:{s}:{}", Uuid::new_v4());
        assert!(!covers(&asks[0], &approval), "a request is its own key");
        assert!(covers(&approval, &approval));
    }
}
