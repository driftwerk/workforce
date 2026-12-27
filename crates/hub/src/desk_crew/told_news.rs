//! What a wake-up leaves to the boss's update (DW-1231): at Watch and
//! Suggest a wake-up's check-in and the update are one kind of post, so a
//! session's turn end the update tells by its account, or a question it
//! put to the person, isn't said again by a wake-up's line. A turn end
//! waits, bounded, for its account first; one said by its line is folded
//! into what the person was told, so the update tells only what its
//! account adds.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::oversight::Oversight;
use workforce_desk::account::Account;
use workforce_desk::open_item::{OpenState, WAITING_KEY};
use workforce_desk::update::{Pending, Told, UpdateState};

use super::watcher::{News, Trigger};
use super::CrewHub;
use crate::serve::AgentService;

/// How long a turn end said by a wake-up's line is kept to be folded into
/// what the person was told.
const LINED_FOR: chrono::TimeDelta = chrono::TimeDelta::days(1);

/// What an update told the person of: the sessions it named, and the items
/// it put to them.
#[derive(Debug, Clone, Default)]
pub(super) struct LastTold {
    sessions: HashSet<Uuid>,
    asks: Vec<Uuid>,
}

impl LastTold {
    fn of(p: &Pending) -> Self {
        Self {
            sessions: p
                .update
                .sessions
                .iter()
                .filter_map(|s| s.session_id.parse().ok())
                .collect(),
            asks: p
                .update
                .waiting
                .iter()
                .map(|w| w.item_id.as_str())
                .chain(p.update.needs_you.iter().map(|n| n.item_id.as_str()))
                .filter_map(|id| id.parse().ok())
                .collect(),
        }
    }
}

impl CrewHub {
    /// Wakes `service`'s boss with `triggers` under its mind (held for
    /// `what`), once the turn ends they say have their accounts where its
    /// update tells them, waited for outside the mind.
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
                .map(|_| n.session)
        }))
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    /// Which of `triggers` the boss's update tells: the one `carried` with
    /// the wake-up's check-in, or the last, as the person was told it in
    /// `state`.
    pub(super) async fn already_told(
        &self,
        boss: &str,
        triggers: &[Trigger],
        settled: &HashSet<Uuid>,
        state: Option<&UpdateState>,
        carried: Option<&Pending>,
    ) -> Vec<bool> {
        let sessions: Vec<Uuid> = triggers
            .iter()
            .filter_map(|t| t.news)
            .map(|n| n.session)
            .filter(|s| settled.contains(s))
            .collect();
        let accounts: HashMap<Uuid, Account> = match sessions.is_empty() {
            true => HashMap::new(),
            false => match self.desk.session_accounts_of(&sessions).await {
                Ok(a) => a.into_iter().map(|a| (a.session, a)).collect(),
                Err(e) => {
                    tracing::warn!(error = %e, "reading the accounts a wake-up is about failed");
                    HashMap::new()
                }
            },
        };
        let last = self.last_told.lock().get(boss).cloned().unwrap_or_default();
        let carried_told = carried.map(LastTold::of);
        let asks = match triggers.iter().any(|t| t.about.is_some()) {
            true => {
                let ids: Vec<Uuid> = last
                    .asks
                    .iter()
                    .chain(carried_told.iter().flat_map(|c| &c.asks))
                    .copied()
                    .collect();
                self.asks_open(&ids).await
            }
            false => Vec::new(),
        };
        let named = carried_told.map_or(last.sessions, |c| c.sessions);
        let told_by = Telling {
            settled,
            accounts: &accounts,
            named: &named,
            state,
            carried,
            asks: &asks,
        };
        triggers.iter().map(|t| told_by.tells(t)).collect()
    }

    /// The keys of the items `ids` an update put to the person that still
    /// wait on them.
    async fn asks_open(&self, ids: &[Uuid]) -> Vec<String> {
        if ids.is_empty() {
            return Vec::new();
        }
        match self.desk.store().open_items_of(ids).await {
            Ok(items) => items
                .into_iter()
                .filter(|i| i.state != OpenState::Closed)
                .map(|i| i.dedupe_key)
                .collect(),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "reading what an update asks failed");
                Vec::new()
            }
        }
    }

    /// `boss`'s person was told `p`: what it named and asks stays told until
    /// the next update, for its wake-ups to leave be.
    pub(super) fn last_told_is(&self, boss: &str, p: &Pending) {
        self.last_told
            .lock()
            .insert(boss.to_string(), LastTold::of(p));
    }

    /// `boss`'s wake-up said `news` by its lines: kept, so what each
    /// account says of that turn is folded into what the person was told.
    pub(super) fn lined(&self, boss: &str, news: &[News]) {
        let mut lined = self.lined.lock();
        for n in news
            .iter()
            .filter(|n| self.desk.account_kept_for(n.session))
        {
            lined.insert((boss.to_string(), n.session), n.at);
        }
    }

    /// Folds into `told` what `boss`'s wake-ups said by their lines of turn
    /// ends whose accounts caught up: the done lines of each such turn
    /// told, what it does next and waits on as `told` has them, so the
    /// update tells only what the account adds. The lines it folded, by
    /// session and when their turns ended.
    pub(super) async fn fold_lined(
        &self,
        boss: &str,
        told: &mut HashMap<Uuid, Told>,
    ) -> Vec<(Uuid, DateTime<Utc>)> {
        let caught: HashMap<Uuid, (DateTime<Utc>, DateTime<Utc>)> = {
            let mut lined = self.lined.lock();
            let now = Utc::now();
            lined.retain(|_, at| now - *at < LINED_FOR);
            lined
                .iter()
                .filter(|((b, _), _)| b == boss)
                .filter_map(|((_, s), at)| {
                    self.desk
                        .account_caught_up_with(*s, *at)
                        .map(|c| (*s, (*at, c)))
                })
                .collect()
        };
        if caught.is_empty() {
            return Vec::new();
        }
        let ids: Vec<Uuid> = caught.keys().copied().collect();
        let accounts = match self.desk.session_accounts_of(&ids).await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(error = %e, "reading the accounts a wake-up said failed");
                return Vec::new();
            }
        };
        accounts
            .iter()
            .filter_map(|a| caught.get(&a.session).map(|c| (a, *c)))
            .map(|(a, (at, caught))| {
                let said = a
                    .done
                    .iter()
                    .filter(|d| !d.restated && d.at <= caught)
                    .map(|d| d.at)
                    .max();
                let was = told.entry(a.session).or_default();
                was.done_at = was.done_at.max(said);
                (a.session, at)
            })
            .collect()
    }

    /// [`Self::fold_lined`] into `state`, kept with it when that moved what
    /// the person was told. With no update waiting to go, which would
    /// carry what they were told before, the lines are told for good.
    pub(super) async fn fold_lined_into(&self, boss: &str, state: &mut UpdateState) {
        let was = state.told.clone();
        let folded = self.fold_lined(boss, &mut state.told).await;
        if folded.is_empty() {
            return;
        }
        if state.told != was {
            if let Err(e) = self.desk.store().update_told(boss, &state.told).await {
                tracing::warn!(error = %format!("{e:#}"), "keeping what a wake-up said failed");
                return;
            }
        }
        if state.pending.is_none() {
            self.lined_told(boss, &folded);
        }
    }

    /// What `boss`'s wake-ups said by the lines `folded` is told for good,
    /// unless a newer line of the same session came since.
    pub(super) fn lined_told(&self, boss: &str, folded: &[(Uuid, DateTime<Utc>)]) {
        let mut lined = self.lined.lock();
        for (s, at) in folded {
            let key = (boss.to_string(), *s);
            if lined.get(&key) == Some(at) {
                lined.remove(&key);
            }
        }
    }
}

/// What a wake-up's triggers are checked against: the update it carries,
/// what the person was told, and what still waits on them.
struct Telling<'a> {
    settled: &'a HashSet<Uuid>,
    accounts: &'a HashMap<Uuid, Account>,
    /// The sessions the update carried names, or with none the last.
    named: &'a HashSet<Uuid>,
    state: Option<&'a UpdateState>,
    carried: Option<&'a Pending>,
    asks: &'a [String],
}

impl Telling<'_> {
    /// Whether the boss's update tells what `t` says:
    /// - a turn end whose account caught up, named by the update `carried`
    ///   as its account says it now, or with none, by an update that went
    ///   after that turn ended;
    /// - a question still put to the person, unless `t` reminds of it.
    fn tells(&self, t: &Trigger) -> bool {
        let news = t.news.is_some_and(|n| {
            let Some(now) = self
                .accounts
                .get(&n.session)
                .filter(|_| self.settled.contains(&n.session) && self.named.contains(&n.session))
                .map(Told::of)
            else {
                return false;
            };
            match self.carried {
                Some(p) => p.told.get(&n.session) == Some(&now),
                None => self.state.is_some_and(|s| {
                    s.last_update_at.is_some_and(|l| l >= n.at)
                        && s.told.get(&n.session) == Some(&now)
                }),
            }
        });
        let asked = !t.reminder
            && t.about
                .as_deref()
                .is_some_and(|about| self.asks.iter().any(|k| covers(k, about)));
        news || asked
    }
}

/// Whether the item keyed `key` is the question a wake-up keys `about`:
/// the same key, or what the same session waits on the person for. A
/// request's event is said as its own.
fn covers(key: &str, about: &str) -> bool {
    if key == about {
        return true;
    }
    let mut parts = about.splitn(3, ':');
    let (Some(kind), Some(session)) = (parts.next(), parts.next()) else {
        return false;
    };
    matches!(kind, "asked" | "waiting")
        && key
            .strip_prefix(WAITING_KEY)
            .and_then(|rest| rest.split(':').next())
            == Some(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger(news: Option<News>, about: Option<&str>) -> Trigger {
        Trigger {
            news,
            about: about.map(str::to_string),
            ..Trigger::line("said".into())
        }
    }

    fn account(s: Uuid, next: &str) -> Account {
        let mut a = Account::new(s, "", Utc::now());
        a.next = next.into();
        a
    }

    fn pending(told: HashMap<Uuid, Told>) -> Pending {
        Pending {
            id: Uuid::new_v4(),
            text: String::new(),
            update: Default::default(),
            told,
            restated: vec![],
            cutoff: None,
            handed: false,
            sent: None,
            away: None,
        }
    }

    fn state(told: HashMap<Uuid, Told>, last: Option<DateTime<Utc>>) -> UpdateState {
        UpdateState {
            boss: "desk".into(),
            since: Utc::now(),
            gather_since: None,
            result: false,
            last_update_at: last,
            unread: 0,
            told,
            pending: None,
            away_since: None,
            routed_at: None,
            roundup_at: None,
        }
    }

    #[test]
    fn a_turn_end_is_told_only_by_an_update_that_says_its_caught_up_account() {
        let s = Uuid::new_v4();
        let at = Utc::now();
        let t = trigger(Some(News { session: s, at }), None);
        let a = account(s, "Merge it");
        let accounts = HashMap::from([(s, a.clone())]);
        let settled = HashSet::from([s]);
        let said = HashMap::from([(s, Told::of(&a))]);
        let older = HashMap::from([(s, Told::of(&account(s, "Open a PR")))]);
        let after = Some(at + chrono::TimeDelta::seconds(5));
        let before = Some(at - chrono::TimeDelta::seconds(5));
        let named = HashSet::from([s]);
        let unnamed = HashSet::new();
        let told_by = |settled: &HashSet<Uuid>,
                       named: &HashSet<Uuid>,
                       s: Option<&UpdateState>,
                       p: Option<&Pending>| {
            Telling {
                settled,
                accounts: &accounts,
                named,
                state: s,
                carried: p,
                asks: &[],
            }
            .tells(&t)
        };
        let tells = |settled: &HashSet<Uuid>, s: Option<&UpdateState>, p: Option<&Pending>| {
            told_by(settled, &named, s, p)
        };
        assert!(tells(&settled, Some(&state(said.clone(), after)), None));
        assert!(
            !told_by(&settled, &unnamed, Some(&state(said.clone(), after)), None),
            "the last update didn't name it, its account unchanged"
        );
        assert!(
            !told_by(&settled, &unnamed, None, Some(&pending(said.clone()))),
            "the update carried doesn't name it, its account unchanged"
        );
        assert!(
            !tells(&settled, Some(&state(said.clone(), before)), None),
            "told before it ended"
        );
        assert!(
            !tells(&settled, Some(&state(older.clone(), after)), None),
            "told an older account"
        );
        assert!(
            !tells(&HashSet::new(), Some(&state(said.clone(), after)), None),
            "its account late"
        );
        assert!(tells(&settled, None, Some(&pending(said))), "carried");
        assert!(
            !tells(
                &settled,
                Some(&state(older.clone(), after)),
                Some(&pending(older))
            ),
            "carried, telling an older account"
        );
    }

    #[test]
    fn a_question_still_put_to_the_person_is_told_unless_reminded_of() {
        let s = Uuid::new_v4();
        let asks = vec![format!("{WAITING_KEY}{s}:1700000000000000")];
        let tells = |t: &Trigger| {
            Telling {
                settled: &HashSet::new(),
                accounts: &HashMap::new(),
                named: &HashSet::new(),
                state: None,
                carried: None,
                asks: &asks,
            }
            .tells(t)
        };
        let asked = format!("asked:{s}:Which port?");
        assert!(tells(&trigger(None, Some(&asked))));
        let reminder = Trigger {
            reminder: true,
            line: "(again, as the last check-in didn't run) Reminder, still open: said".into(),
            ..trigger(None, Some(&asked))
        };
        assert!(!tells(&reminder), "a reminder, retried or not, still goes");
        let other = format!("asked:{}:Which port?", Uuid::new_v4());
        assert!(!tells(&trigger(None, Some(&other))));
        let request = format!("needs:{s}:wants to run a command");
        assert!(
            !tells(&trigger(None, Some(&request))),
            "a request is its own"
        );
        let approval = format!("approval:{s}:{}", Uuid::new_v4());
        assert!(covers(&approval, &approval));
        assert!(!covers(&asks[0], &approval));
    }
}
