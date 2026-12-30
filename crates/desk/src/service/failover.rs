//! Moving sessions off a login that can't serve them, to another of the
//! person's logins of the same provider (never another provider's): one at
//! its plan's limit, or one the provider turns away (its organisation turned
//! Claude Code off, it is on hold). The login moved to is probed with a
//! one-word call first, so nothing moves onto a login that would refuse it
//! too. Each session is restarted once on the new login, told why and that
//! what it ran in the background stopped; the person is told in one line
//! (an Activity event the boss's DM carries), and, when no login has room,
//! once until that changes, with when each resets.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::model_limit::{family_name, ModelHold};

use super::{identities, Desk, DeskError, MayCost, Yes};
use crate::crew::{By, Event, Kind, Party, PartyKind};
use crate::engine::Engine;
use crate::engine_accounts::{
    self as accounts, AccountNeed, AccountToken, Probe, Side, PROBE_MODEL,
};
use crate::model::SessionState;
use crate::runs_on::RunsOn;
use crate::transcript::LastModel;

/// How long a login the provider turned away is left out of moves before
/// it is tried again (with a probe): the hub's own calls re-check as often.
pub(super) const REFUSED_RECHECK: chrono::TimeDelta = chrono::TimeDelta::hours(1);
/// How long a probe that found a login serving stands for further moves.
const VERIFIED_FOR: Duration = Duration::from_secs(5 * 60);
/// How long a login whose probe failed is left out of moves, so each look
/// at the needs doesn't wait on it again; and how long Desk first waits to
/// check again one whose call taught nothing ([`Untaught`]).
const UNCHECKED_FOR: Duration = Duration::from_secs(10 * 60);
/// How long a session the person moved to a login at its limit is left there
/// when no reset was said.
const KEPT_AT_LIMIT_FOR: chrono::TimeDelta = chrono::TimeDelta::hours(5);
/// The longest a probe may take.
pub(super) const PROBE_WAIT: Duration = Duration::from_secs(90);
/// The most moves one look at the needs makes: each login is tried once.
pub(super) const MOVES_AT_MOST: usize = 8;
/// Where what the person was last told of no login having room is kept,
/// so it is said once until it changes, a restart too.
pub(super) const NO_ROOM_TOLD: &str = "accounts.noRoomTold";
/// The call a probe makes: one word, on the cheapest model, with no tools,
/// hooks, MCP servers or saved session, streamed so the plan's limits Claude
/// Code reports come with its answer.
const PROBE_ARGS: &[&str] = &[
    "-p",
    "--model",
    PROBE_MODEL,
    "--output-format",
    "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--strict-mcp-config",
    "--tools",
    "",
    "--settings",
    r#"{"disableAllHooks":true}"#,
    "Reply with the single word OK.",
];

/// Why sessions move off a login.
#[derive(Debug, Clone)]
enum Why {
    /// It is at its plan's limit (since `at`), which resets at `until`.
    Limit {
        at: DateTime<Utc>,
        window: &'static str,
        until: Option<DateTime<Utc>>,
    },
    /// The provider turned it away (since `at`), for `reason`.
    Refused { at: DateTime<Utc>, reason: String },
}

/// What a probe of a login is for: a move to it, the person's own by hand or
/// another's (Desk's, a boss's), which a probe that didn't answer holds back,
/// or a read of its plan alone, which holds nothing back;
/// or either, made though the login may be at its limit: a move by hand from
/// an app that can't show the warning, and a read the person had made, warned
/// that it may be charged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Probing {
    Move,
    HandMove,
    OlderMove,
    Usage,
    Anyway,
}

impl Probing {
    pub(super) fn is_move(self) -> bool {
        matches!(self, Self::Move | Self::HandMove | Self::OlderMove)
    }

    /// Whether a login that may be at its limit is called for it.
    pub(super) fn may_cost(self) -> bool {
        matches!(self, Self::OlderMove | Self::Anyway)
    }
}

/// What reading a Claude login found: its name, what its probe said, and
/// the plan's windows it reported.
#[derive(Debug, Clone)]
pub(super) struct Read {
    pub name: String,
    pub said: Probe,
    pub windows: Vec<crate::usage::LimitWindow>,
}

/// What [`Desk::call_claude`] came to: whether its call was made, and whether
/// one that may have been charged taught nothing of the plan.
struct Called {
    read: Read,
    made: bool,
    taught_nothing: bool,
}

/// The last call made to check or read a plan: on which credential of it,
/// when it ended, and what it found.
#[derive(Debug)]
pub(super) struct Probed {
    raw: identities::Raw,
    ended: Instant,
    read: Read,
    taught_nothing: bool,
}

/// A call that checked or read a login, may have been charged, and taught
/// nothing of its plan; or a move's check after one that failed any other way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Untaught {
    pub at: DateTime<Utc>,
    /// Whether it served, though it said none of the plan's windows.
    pub served: bool,
    /// Until when no move but the person's own has it checked again.
    pub until: DateTime<Utc>,
    /// The checks before such moves that served so, and those that didn't
    /// answer since anything on the login did.
    pub answered: u32,
    pub hung: u32,
    /// Whether it was a move's check.
    pub for_move: bool,
    /// Whether Desk looked at the needs again once it was over.
    pub woken: bool,
}

impl Untaught {
    /// A call for what `by` says, just made at `now`, after `before`, the
    /// login last heard serving at `ok_at`. Only a check before a move that
    /// isn't the person's own makes the wait longer: 10 minutes, then 20, 40
    /// and so on, to 4 hours, counted apart for each way it can go.
    fn after(
        before: Option<Self>,
        by: Probing,
        served: bool,
        ok_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Self {
        let before = before.map(|b| match served || b.answered_since(ok_at) {
            true => Self { hung: 0, ..b },
            false => b,
        });
        let running =
            before.filter(|b| b.served == served && now < b.until && !b.answered_since(ok_at));
        let (mut answered, mut hung) = before.map_or((0, 0), |b| (b.answered, b.hung));
        let count = match served {
            true => &mut answered,
            false => &mut hung,
        };
        let until = match running {
            _ if by == Probing::Move => {
                *count = count.saturating_add(1);
                now + Self::wait(*count)
            }
            Some(b) if by.is_move() => b.until.max(now + Self::wait(0)),
            Some(b) => b.until,
            None => now + Self::wait(0),
        };
        Self {
            at: now,
            served,
            until,
            answered,
            hung,
            for_move: by.is_move() || running.is_some_and(|b| b.for_move),
            woken: false,
        }
    }

    /// How long the wait is after `times` checks in a row.
    fn wait(times: u32) -> chrono::TimeDelta {
        const MOST: chrono::TimeDelta = chrono::TimeDelta::hours(4);
        let first = chrono::TimeDelta::from_std(UNCHECKED_FOR).unwrap_or(MOST);
        (first * (1 << times.saturating_sub(1).min(5))).min(MOST)
    }

    /// Whether it didn't answer, and the login served at `ok_at`, since.
    fn answered_since(&self, ok_at: Option<DateTime<Utc>>) -> bool {
        !self.served && ok_at.is_some_and(|ok| ok > self.at)
    }

    /// Whether it served so lately at `now` that moves go by it: as long as
    /// a reading of a login's plan stands.
    fn stands(&self, now: DateTime<Utc>) -> bool {
        self.served && now < self.at + workforce_common::usage::READ_EVERY
    }

    /// Whether the login is left out of moves for it at `now`.
    fn holds_back(&self, ok_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
        now < self.until
            && match self.served {
                true => !self.stands(now),
                false => self.for_move && !self.answered_since(ok_at),
            }
    }

    /// Whether its wait is over at `now`.
    fn over(&self, ok_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
        now >= self.until || self.answered_since(ok_at)
    }
}

/// Why a probe said nothing, and whether its call may have been made.
struct NoAnswer {
    why: String,
    called: bool,
}

impl NoAnswer {
    fn uncalled(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            called: false,
        }
    }
}

/// What keeps a session off a Claude login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Bar {
    /// The login may be at its plan's limit.
    Plan(accounts::Full),
    /// It is held for a model the session may run on.
    Model(ModelHold),
    /// The session's own login is held for its model, and here a turn may be
    /// charged: only the person moves it ([`accounts::Standing::by_itself`]).
    MayCharge,
}

impl Bar {
    /// "at its 5-hour limit", "held for Fable".
    pub(super) fn what(&self) -> String {
        match self {
            Self::Plan(full) => format!("at its {}", full.window_name()),
            Self::Model(hold) => format!("held for {}", family_name(&hold.model)),
            Self::MayCharge => "not known to have extra usage off".into(),
        }
    }

    /// When it ends, where that was said.
    fn until(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Plan(full) => full.until,
            Self::Model(hold) => hold.said.then_some(hold.until),
            Self::MayCharge => None,
        }
    }
}

/// One move a need asks for.
struct Step {
    need: String,
    engine: Engine,
    from: Side,
    to: Side,
    why: Why,
}

impl Desk {
    /// Session `id`'s call on the login `raw` was turned away by the
    /// provider for the account itself (`reason`, in plain words): the
    /// login is left out of moves and starts until it is re-checked, and
    /// what runs on it moves.
    pub(super) fn session_refused(&self, id: Uuid, raw: &identities::Raw, reason: &str) {
        let now = Utc::now();
        let (account, news) = {
            let st = self.0.state.lock();
            let (raw, _) = Self::stopped_on(&st, id, raw);
            let Some(Some(account)) = Self::side_of_raw(&st, &raw) else {
                return;
            };
            let news = !Self::refused_now(&st, account, now)
                || st.refused.get(&account).is_some_and(|r| r.reason != reason);
            (account, news)
        };
        tracing::warn!(session = %id, %account, reason, "a session's call found its login turned away by the provider");
        self.hub_refused(account, reason, now + REFUSED_RECHECK, news);
        if !news {
            // Already known: this session moves off it all the same.
            let desk = self.clone();
            tokio::spawn(async move { desk.accounts_moved().await });
        }
    }

    /// Checks that `side` (`None`: the CLI's own sign-in) of `engine`
    /// serves a call now, with a one-word probe, unless one found so in the
    /// last few minutes. A login at its limit is marked full, and one turned
    /// away is marked so: either way nothing moves to it. Only Claude Code is
    /// probed: another engine's login has its sign-in read, as before.
    ///
    /// One that may be at its limit isn't called, and is refused, unless the
    /// person said it `may` cost: then, its sign-in read, until when what is
    /// moved there is left there. A move by hand from an app that can't warn
    /// them is checked with a call, and goes where that serves.
    pub(super) async fn verify_login(
        &self,
        engine: Engine,
        side: Option<Uuid>,
        may: MayCost,
    ) -> Result<Option<DateTime<Utc>>, DeskError> {
        let by = match may == MayCost::OlderApp {
            true => Probing::OlderMove,
            false => Probing::HandMove,
        };
        self.verify_by(engine, side, may, by).await
    }

    /// [`Self::verify_login`], checked with a call for what `by` says.
    async fn verify_by(
        &self,
        engine: Engine,
        side: Option<Uuid>,
        may: MayCost,
        by: Probing,
    ) -> Result<Option<DateTime<Utc>>, DeskError> {
        if engine != Engine::Claude {
            if let Some(id) = side {
                let a = self.account_on(id, engine)?;
                self.read_token(&a).await?;
            }
            return Ok(None);
        }
        let older = may == MayCost::OlderApp;
        if let Some(full) = self.limit_on(side).filter(|_| !older) {
            return self.past_limit(side, full, may).await;
        }
        {
            // A probe's word stands a few minutes, unless the login was
            // found full or turned away since.
            let st = self.0.state.lock();
            let still = st
                .verified
                .get(&side)
                .is_some_and(|at| at.elapsed() < VERIFIED_FOR)
                && Self::full_now(&st, side).is_none()
                && side.is_none_or(|id| !st.refused.contains_key(&id));
            if still {
                return Ok(None);
            }
        }
        let Read { name, said, .. } = self.read_claude(side, by).await?;
        match said {
            // Served at its limit, extra usage paid for it.
            Probe::Serves => match self.limit_on(side).filter(|_| !older) {
                Some(full) => self.past_limit(side, full, may).await,
                None => Ok(None),
            },
            Probe::Full if older => Err(DeskError::Conflict(format!(
                "{name} is at its plan's limit too: nothing was moved to it"
            ))),
            Probe::Full => {
                tracing::info!(login = %name, "a login probed before a move is at its limit");
                let full = self.limit_on(side).unwrap_or(accounts::Full {
                    until: None,
                    minutes: None,
                });
                self.past_limit(side, full, may).await
            }
            Probe::Refused(why) => Err(DeskError::Conflict(format!(
                "{name} was turned away: {why}. Nothing was moved to it"
            ))),
            Probe::Failed(w) => {
                tracing::warn!(login = %name, said = %w, "a login probed before a move didn't answer");
                Err(DeskError::Conflict(format!(
                    "Desk couldn't check that {name} can serve just now ({w}): nothing was moved"
                )))
            }
        }
    }

    /// [`Self::verify_login`] for the move `by` asked for: the person's own
    /// (or nobody's named) as that is, any other as Desk's
    /// ([`Self::verify_for_desk`]).
    pub(super) async fn verify_move(
        &self,
        by: Option<&By>,
        engine: Engine,
        side: Option<Uuid>,
        may: MayCost,
    ) -> Result<Option<DateTime<Utc>>, DeskError> {
        let theirs = by.is_none_or(|by| by.party.kind == PartyKind::You);
        if theirs || may != MayCost::No {
            return self.verify_login(engine, side, may).await;
        }
        self.verify_for_desk(engine, side).await.map(|()| None)
    }

    /// [`Self::verify_login`] for a move that isn't the person's own: Desk's
    /// or a boss's. A login whose last check served but said none of the
    /// plan's windows is moved to on that answer for as long as a reading
    /// stands; then, as one that didn't answer, it is refused until its check
    /// is due again. Calling it, which may be charged, waits longer each time
    /// ([`Untaught`]).
    pub(super) async fn verify_for_desk(
        &self,
        engine: Engine,
        side: Option<Uuid>,
    ) -> Result<(), DeskError> {
        if engine == Engine::Claude && self.limit_on(side).is_none() {
            let st = self.0.state.lock();
            let now = Utc::now();
            if Self::unchecked_at(&st, side, now) {
                return Err(DeskError::Conflict(format!(
                    "{} {}, and Desk waits before it checks again: nothing was moved to it",
                    opening(&Self::login_called(&st, side)),
                    Self::unchecked_said(&st, side, now),
                )));
            }
            if Self::answer_stands(&st, side, now) {
                return Ok(());
            }
        }
        self.verify_by(engine, side, MayCost::No, Probing::Move)
            .await
            .map(drop)
    }

    /// Whether Claude login `side` served its last call, which taught nothing
    /// of its plan, so lately that moves go by it; nothing heard since says
    /// it can't serve.
    pub(super) fn answer_stands(st: &super::State, side: Option<Uuid>, now: DateTime<Utc>) -> bool {
        let raw = Self::raw_of(st, side);
        Self::untaught(st, side)
            .iter()
            .any(|(on, untaught)| *on == raw && untaught.stands(now))
            && st.verified.contains_key(&side)
            && Self::standing_of(st, Self::canonical(st, side))
                .held(now)
                .is_none()
            && side.is_none_or(|id| !st.refused.contains_key(&id))
    }

    /// The plan limit Claude login `side` may be at now.
    pub(super) fn limit_on(&self, side: Option<Uuid>) -> Option<accounts::Full> {
        let st = self.0.state.lock();
        Self::standing_of(&st, Self::canonical(&st, side)).at_limit(Utc::now())
    }

    /// What a move to Claude login `side`, at its limit as `full` says, comes
    /// to: refused, saying why and when it was last read, unless the person
    /// said it `may` cost. Then its sign-in is read, nothing is
    /// called, and it is until when what moves there is left there.
    pub(super) async fn past_limit(
        &self,
        side: Option<Uuid>,
        full: accounts::Full,
        may: MayCost,
    ) -> Result<Option<DateTime<Utc>>, DeskError> {
        let now = Utc::now();
        if may != MayCost::PersonSaidYes {
            return Err(self.at_limit_said(side, &Bar::Plan(full)));
        }
        if let Some(id) = side {
            let a = self.account_on(id, Engine::Claude)?;
            if Self::refused_now(&self.0.state.lock(), id, now) {
                return Err(DeskError::Conflict(format!(
                    "{} was turned away by its provider: nothing was moved to it",
                    a.name
                )));
            }
            self.read_token(&a).await?;
        }
        Ok(Some(full.until.unwrap_or(now + KEPT_AT_LIMIT_FOR)))
    }

    /// Why nothing moves to Claude login `side`, kept off it by `bar`, and
    /// when it was last read.
    pub(super) fn at_limit_said(&self, side: Option<Uuid>, bar: &Bar) -> DeskError {
        let tz = self.timezone();
        let st = self.0.state.lock();
        let standing = Self::standing_of(&st, Self::canonical(&st, side));
        let until = bar
            .until()
            .map(|u| format!(" until {}", when(u, tz)))
            .unwrap_or_default();
        // Today's app has no way to give a yes to a held model.
        let choose = match bar {
            Bar::Model(_) => "",
            Bar::Plan(_) | Bar::MayCharge => ": only the person can choose to",
        };
        DeskError::AtLimit(format!(
            "{}{} is {}{until}. {}. A move there may use extra usage, which is charged, \
             so nothing was moved to it{choose}",
            Self::yes_for_whoever(&st, side),
            opening(&Self::login_called(&st, side)),
            bar.what(),
            last_heard(&standing, tz)
        ))
    }

    /// "Extra is at its 5-hour limit until 9:00": why nothing lands on `side`.
    pub(super) fn bar_said(&self, side: Option<Uuid>, bar: &Bar) -> String {
        self.bar_said_on(&identities::On::Side(side), bar)
    }

    /// [`Self::bar_said`], of what a turn runs on: only "may be" held while it
    /// isn't known who the CLI's own sign-in is.
    pub(super) fn bar_said_on(&self, on: &identities::On, bar: &Bar) -> String {
        let until = bar
            .until()
            .map(|u| format!(" until {}", when(u, self.timezone())))
            .unwrap_or_default();
        format!(
            "{} {} {}{until}",
            Self::called_on(&self.0.state.lock(), on),
            on.is(),
            bar.what()
        )
    }

    /// What Desk calls what a turn runs on.
    pub(super) fn called_on(st: &super::State, on: &identities::On) -> String {
        match on {
            identities::On::Side(side) => Self::login_called(st, *side),
            // Known by now, so it is a session's from before.
            identities::On::Unread if st.own_known => "the sign-in this session runs on".into(),
            identities::On::Unread => Self::login_called(st, None),
            // Before the first read, it may well be the one there is.
            identities::On::Before(_) if !st.own_known => "the sign-in this session runs on".into(),
            identities::On::Before(_) => {
                "the sign-in this session runs on, which this computer no longer has,".into()
            }
        }
    }

    /// What is known of the model session `id` runs on: the one its last
    /// turn was refused for, where it was for one alone, else as its record
    /// and its last reply say.
    pub(super) fn runs_on(st: &super::State, id: Uuid) -> RunsOn {
        let refused = st
            .turn_failures
            .get(&id)
            .and_then(|f| match f.limit()?.reach() {
                crate::limit::Reach::Model(model) => Some(LastModel::On(model)),
                _ => None,
            });
        let last = refused
            .or_else(|| st.last_models.get(&id).copied())
            .unwrap_or_default();
        let model = st.records.get(&id).and_then(|r| r.model.as_deref());
        RunsOn::new(model, last)
    }

    /// The hold for one model that keeps session `id` off `engine`'s login
    /// `to`.
    pub(super) fn held_from(
        st: &super::State,
        id: Uuid,
        engine: Engine,
        to: Option<Uuid>,
    ) -> Option<ModelHold> {
        (engine == Engine::Claude)
            .then(|| Self::model_barred(st, to, Self::runs_on(st, id)))
            .flatten()
    }

    /// The sessions of `engine` on `from` a move to `to` would take:
    /// [`Self::moving_off`], less those `to` is held from and those only the
    /// person moves there.
    pub(super) fn moving_to(
        st: &super::State,
        engine: Engine,
        from: Option<Uuid>,
        to: Option<Uuid>,
    ) -> Vec<Uuid> {
        let mut moving = Self::moving_off(st, engine, from);
        moving.retain(|id| {
            Self::held_from(st, *id, engine, to).is_none() && !Self::persons_to_move(st, *id, to)
        });
        moving
    }

    /// Session `id` wasn't moved to `to`, as `text` tells the person: one
    /// line in Activity, that their roundup says too
    /// ([`crate::crew::NOT_MOVED`]).
    pub(super) fn tell_not_moved(&self, id: Uuid, to: Option<Uuid>, text: String) {
        self.note(
            Event::new(Kind::LoginMoved, Party::desk(), None, text).detail(serde_json::json!({
                "to": { "id": to },
                "sessions": [id],
                "why": crate::crew::NOT_MOVED,
            })),
        );
    }

    /// The person moved every session to `to`, and `held` stayed: each with
    /// the hold that kept it off. They are told once, for them all.
    pub(super) fn tell_held_back(&self, to: Option<Uuid>, held: Vec<(ModelHold, Uuid)>) {
        let Some((hold, _)) = held.first().cloned() else {
            return;
        };
        let ids: Vec<Uuid> = held.into_iter().map(|(_, id)| id).collect();
        let labels: Vec<(Uuid, String)> = ids
            .iter()
            .filter_map(|id| self.view(*id).ok())
            .map(|v| (v.id, v.label().to_string()))
            .collect();
        let text = format!(
            "Not moved as you asked: {}. {}, and Desk doesn't know of another model they run. \
             What runs on {} there may use extra usage, which is charged.",
            and_list(&told_apart(&labels)),
            opening(&self.bar_said(to, &Bar::Model(hold.clone()))),
            family_name(&hold.model),
        );
        self.note(
            Event::new(Kind::LoginMoved, Party::desk(), None, text).detail(serde_json::json!({
                "to": { "id": to },
                "sessions": ids,
                "why": crate::crew::NOT_MOVED,
            })),
        );
    }

    /// What keeps session `id` from being carried over to `to` now, whatever
    /// was so when the move was asked for: what runs there may be charged.
    /// None when the person's own yes was to this login. A move by hand from
    /// an older app goes past its plan's limit, never past a hold on the
    /// session's model: such an app can't say first what that may cost.
    pub(super) fn bars_landing(
        st: &super::State,
        id: Uuid,
        engine: Engine,
        to: Option<Uuid>,
    ) -> Option<Bar> {
        if engine != Engine::Claude {
            return None;
        }
        let now = Utc::now();
        let side = Self::canonical(st, to);
        if Self::said_yes(st, id, Self::login_as(st, to).as_ref(), now) {
            return None;
        }
        let past_limit = st.older_moves.get(&id) == Some(&to);
        Self::standing_of(st, side)
            .at_limit(now)
            .filter(|_| !past_limit)
            .map(Bar::Plan)
            .or_else(|| Self::held_from(st, id, engine, to).map(Bar::Model))
            .or_else(|| {
                let theirs = st
                    .switch_by
                    .get(&id)
                    .is_some_and(|by| by.party.kind == PartyKind::You);
                (!theirs && Self::persons_to_move(st, id, to)).then_some(Bar::MayCharge)
            })
    }

    /// Whether the person said yes to what session `id` may cost on the
    /// credential `runs` (`None`: the CLI's own sign-in, while it isn't known
    /// who that is): until the limit they knew of is over, as `at_limit`
    /// counts it.
    pub(super) fn said_yes(
        st: &super::State,
        id: Uuid,
        runs: Option<&identities::Raw>,
        now: DateTime<Utc>,
    ) -> bool {
        st.kept_at_limit.get(&id).is_some_and(|yes| {
            now < yes.until + workforce_common::usage::RESET_GRACE && Self::covers(st, yes, runs)
        })
    }

    /// Whether `yes` is one to a turn on the credential `runs`.
    ///
    /// A yes to the CLI's own sign-in is to who that was: another there since
    /// needs its own. This alone says what a read that fails does to it: it
    /// is set aside, counting for nothing that isn't known to run on that
    /// sign-in, and counts again once a read names the same one.
    fn covers(st: &super::State, yes: &Yes, runs: Option<&identities::Raw>) -> bool {
        match (&yes.of, runs) {
            // The CLI's own sign-in may be known to be this account.
            (Some(identities::Raw::Account(account)), Some(runs)) => {
                Self::side_of_raw(st, runs) == Some(Some(*account))
            }
            (Some(own), Some(runs)) => own == runs,
            (Some(_), None) => false,
            // Given while it wasn't known: over once a read says.
            (None, runs) => runs.is_none(),
        }
    }

    /// Session `id` was refused on the credential `on`, so a yes to that is
    /// spent. While it isn't known who the CLI is signed in as, any yes to
    /// its sign-in is; one to another login, where the session moves as its
    /// turn ends, stands.
    pub(super) fn yes_spent(st: &mut super::State, id: Uuid, on: &identities::Raw) {
        let unnamed = *on == identities::Raw::Own(identities::NOT_KNOWN.into());
        let spent = st.kept_at_limit.get(&id).is_some_and(|yes| match unnamed {
            true => !matches!(yes.of, Some(identities::Raw::Account(_))),
            false => Self::covers(st, yes, Some(on)),
        });
        if spent {
            st.kept_at_limit.remove(&id);
        }
    }

    /// What the person's yes for session `id` to run on `to` is for: where it
    /// stays, what it runs on now, whatever its login's sign-in is since;
    /// else what it starts on there.
    pub(super) fn yes_is_for(
        st: &super::State,
        id: Uuid,
        to: Option<Uuid>,
    ) -> Option<identities::Raw> {
        match st.records.get(&id).map(|r| r.account) == Some(to) {
            true => Self::runs_as(st, id),
            false => Self::login_as(st, to),
        }
    }

    /// Another Claude login for session `id`, whose own was removed, when the
    /// one it was to move to can't take it: with room for the model it runs
    /// on, and found serving. One that isn't is marked so, and the next is
    /// tried.
    pub(super) async fn room_instead(&self, id: Uuid) -> Option<Uuid> {
        for _ in 0..MOVES_AT_MOST {
            let to = {
                let st = self.0.state.lock();
                Self::first_with_room(&st, None, |to| {
                    Self::held_from(&st, id, Engine::Claude, to).is_none()
                })?
            };
            match self.verify_for_desk(Engine::Claude, Some(to)).await {
                Ok(()) => return Some(to),
                Err(e) => {
                    tracing::warn!(login = %to, error = %e, "a login wasn't moved to: it can't serve");
                }
            }
        }
        None
    }

    /// Whether the person moved session `id` to the login it is on knowing
    /// it is at its limit, which hasn't reset since: Desk leaves it there,
    /// unless its provider has turned that login away.
    pub(super) fn kept_at_limit(st: &super::State, id: Uuid, now: DateTime<Utc>) -> bool {
        let runs = Self::runs_as(st, id);
        let side = match &runs {
            Some(raw) => Self::side_of_raw(st, raw).flatten(),
            None => Self::canonical(st, None),
        };
        st.kept_at_limit.get(&id).is_some_and(|yes| {
            // Left there while its yes is set aside: that starts no turn.
            let aside = runs.is_none() && !matches!(yes.of, Some(identities::Raw::Account(_)));
            now < yes.until
                && (aside || Self::covers(st, yes, runs.as_ref()))
                && side.is_none_or(|login| !st.refused.contains_key(&login))
        })
    }

    /// What login `side` is called.
    pub(super) fn login_called(st: &super::State, side: Option<Uuid>) -> String {
        side.and_then(|id| st.accounts.iter().find(|a| a.id == id))
            .map_or_else(|| accounts::OWN_SIGN_IN.to_string(), |a| a.name.clone())
    }

    /// Account `id`, which must be `engine`'s.
    fn account_on(&self, id: Uuid, engine: Engine) -> Result<accounts::Account, DeskError> {
        let a = self.account(id)?;
        if a.engine != engine {
            return Err(DeskError::Invalid(format!(
                "{} is a {} login, not {}'s",
                a.name,
                a.engine.title(),
                engine.title()
            )));
        }
        Ok(a)
    }

    /// Reads Claude login `side` (`None`: the CLI's own sign-in) with a
    /// one-word probe for what `by` says, and keeps what it found: the
    /// plan's windows it reported, as any reading is; a login that served
    /// has room (a stop or refusal from before is over); one at its limit
    /// is marked full; one turned away is marked so until it is re-checked;
    /// one that didn't answer before a move is left out of moves for a
    /// while. One that may be at its limit ([`accounts::Standing::at_limit`])
    /// is called only for a move or a read by hand that may cost
    /// ([`Probing::may_cost`]): with extra usage on, the call would be
    /// charged, and nothing Desk has says for certain that it is off.
    ///
    /// One call at a time on each plan, whichever of its credentials is
    /// read: who waited for one goes by what it found.
    pub(super) async fn read_claude(
        &self,
        side: Option<Uuid>,
        by: Probing,
    ) -> Result<Read, DeskError> {
        if let Some(uncalled) = self.uncalled(side, by) {
            return Ok(uncalled);
        }
        let asked = Instant::now();
        let plan = {
            let mut st = self.0.state.lock();
            let side = Self::canonical(&st, side);
            std::sync::Arc::clone(st.probing.entry(side).or_default())
        };
        let mut last = plan.lock().await;
        // The call waited for may have found it at its limit.
        if let Some(uncalled) = self.uncalled(side, by) {
            return Ok(uncalled);
        }
        let raw = Self::raw_of(&self.0.state.lock(), side);
        if let Some(just) = last.as_ref().filter(|p| p.ended >= asked) {
            // One credential serving doesn't say that another of the plan's
            // does; but where that call taught nothing of the plan, another
            // for the same may be charged too, and isn't made.
            let read = match just.raw == raw {
                true => Some(just.read.clone()),
                false if just.taught_nothing && !by.may_cost() => Some(Read {
                    name: Self::login_called(&self.0.state.lock(), side),
                    said: Probe::Failed(
                        "Desk had just called the same plan and learned nothing of it".into(),
                    ),
                    windows: Vec::new(),
                }),
                false => None,
            };
            if let Some(read) = read {
                if matches!(read.said, Probe::Failed(_)) && by.is_move() {
                    self.leave_unchecked(side, &read.name, by);
                }
                return Ok(read);
            }
        }
        let Called {
            read,
            made,
            taught_nothing,
        } = self.call_claude(side, by).await?;
        // Only a call answers for who waited: they may have the yes this
        // one hadn't.
        *last = made.then(|| Probed {
            raw,
            ended: Instant::now(),
            read: read.clone(),
            taught_nothing,
        });
        Ok(read)
    }

    /// Login `side`, called `name`, didn't answer a move's check, made for
    /// what `by` says: it is left out of moves for a while. Where a call on it
    /// taught nothing before, the timer doesn't read it, so this one waits and
    /// counts as one that didn't answer, and Desk looks again once it is over.
    fn leave_unchecked(&self, side: Option<Uuid>, name: &str, by: Probing) {
        let mut st = self.0.state.lock();
        let now = Utc::now();
        let ok_at = Self::standing_of(&st, Self::canonical(&st, side)).ok_at;
        let untaught = Self::untaught(&st, side);
        let hung: Vec<identities::Raw> = untaught
            .iter()
            .filter(|(_, u)| !u.served && now < u.until && !u.answered_since(ok_at))
            .map(|(raw, _)| raw.clone())
            .collect();
        if hung.is_empty() && !untaught.is_empty() {
            let raw = Self::raw_of(&st, side);
            let before = untaught
                .iter()
                .find_map(|(on, untaught)| (*on == raw).then_some(*untaught));
            let failed = Untaught::after(before, by, false, ok_at, now);
            st.told_nothing.insert(raw, failed);
        } else if hung.is_empty() {
            st.unchecked
                .insert(side, (Instant::now(), name.to_string()));
        }
        for raw in hung {
            if let Some(untaught) = st.told_nothing.get_mut(&raw) {
                untaught.for_move = true;
            }
        }
    }

    /// [`Self::read_claude`]'s call.
    async fn call_claude(&self, side: Option<Uuid>, by: Probing) -> Result<Called, DeskError> {
        let (name, token) = match side {
            Some(id) => {
                let a = self.account_on(id, Engine::Claude)?;
                let token = self.read_token_for(&a, by).await?;
                (a.name, Some(token))
            }
            None => (accounts::OWN_SIGN_IN.to_string(), None),
        };
        // A stop may have been heard while its sign-in was read.
        if let Some(uncalled) = self.uncalled(side, by) {
            return Ok(Called {
                read: uncalled,
                made: false,
                taught_nothing: false,
            });
        }
        let (raw, was_known, login) = {
            let st = self.0.state.lock();
            (Self::raw_of(&st, side), st.own_known, st.own_login_heard)
        };
        let began = Utc::now();
        let out = self.probe_claude(token.as_ref()).await;
        let now = Utc::now();
        let said = out.as_deref().map_or_else(
            |no| Probe::Failed(no.why.clone()),
            accounts::claude_probe_said,
        );
        let limits = out.as_deref().ok().and_then(accounts::claude_probe_limits);
        if let Ok(out) = out.as_deref() {
            let (report, fields) = accounts::claude_probe_report(out);
            if !fields.is_empty() {
                // Names alone, to see which arrive.
                tracing::info!(fields = %fields.join(" "), "the fields a login's report came with");
            }
            // As its limits are: the CLI's own sign-in's only once it is
            // known who that is.
            // While that isn't known, it is of the sign-in still to be named,
            // never of the last one known; and of none told for sure where
            // that changed as the call ran.
            let of = {
                let st = self.0.state.lock();
                let stands = st.own_read && st.own_login_heard == login;
                match (side, was_known, st.own_known) {
                    (Some(_), ..) => Some(raw.clone()),
                    (None, true, true) if stands => Some(raw.clone()),
                    (None, false, false) if stands => {
                        Some(identities::Raw::Own(identities::NOT_KNOWN.into()))
                    }
                    _ => None,
                }
            };
            if let Some(of) = of {
                self.report_seen(&of, &report.room(Some(PROBE_MODEL)), report.extra, began);
            }
        }
        let file = |limits: Option<serde_json::Value>| {
            limits.map_or_else(Vec::new, |l| self.file_read(&raw, l, now))
        };
        let windows = match &said {
            Probe::Serves => {
                {
                    let mut st = self.0.state.lock();
                    st.verified.insert(side, Instant::now());
                    st.unchecked.remove(&side);
                }
                // The stop ends before the reading is filed, so whatever the
                // reading moves is asked of the accounts with it ended.
                self.ok_seen(&raw, now);
                file(limits)
            }
            Probe::Full => {
                let windows = file(limits);
                {
                    let mut st = self.0.state.lock();
                    st.verified.remove(&side);
                    let credit = out
                        .as_deref()
                        .is_ok_and(accounts::claude_probe_out_of_credit);
                    let spent = Self::standing_of(&st, Self::canonical(&st, side))
                        .plan_window_full(now)
                        .filter(|_| credit);
                    let s = Self::standing_mut(&mut st, &raw);
                    if s.full(now).is_none() {
                        s.hit_at = Some(now);
                        s.hit_until = spent.and_then(|full| full.until);
                        s.hit_window = spent.and_then(|full| full.minutes);
                        Self::wrote_hit(&mut st, &raw, identities::Writer::Pool);
                    }
                }
                self.keep_standing();
                windows
            }
            Probe::Refused(why) => {
                self.0.state.lock().verified.remove(&side);
                if let Some(id) = side {
                    let news = !Self::refused_now(&self.0.state.lock(), id, now);
                    self.hub_refused(id, why, now + REFUSED_RECHECK, news);
                }
                Vec::new()
            }
            Probe::Failed(_) => Vec::new(),
        };
        let served = said == Probe::Serves;
        let taught_nothing = match &out {
            Err(no) => no.called,
            Ok(_) if served => !windows.iter().any(accounts::plans_own),
            // An answer of nothing at all; any other error mostly never
            // reached a model.
            Ok(_) => said == Probe::Failed(accounts::NO_ANSWER.into()),
        };
        {
            let mut st = self.0.state.lock();
            if taught_nothing {
                let before = Self::untaught(&st, side)
                    .into_iter()
                    .find_map(|(on, untaught)| (on == raw).then_some(untaught));
                let ok_at = Self::standing_of(&st, Self::canonical(&st, side)).ok_at;
                let untaught = Untaught::after(before, by, served, ok_at, now);
                st.told_nothing.insert(raw, untaught);
            } else if !matches!(said, Probe::Failed(_)) {
                // It said how the login stands.
                st.told_nothing.remove(&raw);
                st.unchecked.remove(&side);
            }
        }
        if !taught_nothing && by.is_move() && matches!(said, Probe::Failed(_)) {
            self.leave_unchecked(side, &name, by);
        }
        Ok(Called {
            read: Read {
                name,
                said,
                windows,
            },
            made: true,
            taught_nothing,
        })
    }

    /// Claude login `side` as last heard, when it may be at its limit and so
    /// isn't called for what `by` says.
    fn uncalled(&self, side: Option<Uuid>, by: Probing) -> Option<Read> {
        if by.may_cost() {
            return None;
        }
        let st = self.0.state.lock();
        let standing = Self::standing_of(&st, Self::canonical(&st, side));
        standing.at_limit(Utc::now()).map(|_| Read {
            name: Self::login_called(&st, side),
            said: Probe::Full,
            windows: standing.windows,
        })
    }

    /// `limits` a probe of `raw` read at `at`, kept as a session's report is
    /// (the CLI's own sign-in only once it is known who that is). The
    /// windows they say.
    fn file_read(
        &self,
        raw: &identities::Raw,
        limits: serde_json::Value,
        at: DateTime<Utc>,
    ) -> Vec<crate::usage::LimitWindow> {
        let Some(plans) = &self.0.plans else {
            return Vec::new();
        };
        let ids = {
            let st = self.0.state.lock();
            if matches!(raw, identities::Raw::Own(_)) && !st.own_read {
                return plans.windows(crate::usage::LocalPlan::Claude, &limits);
            }
            Self::plan_ids(&st, raw)
        };
        self.report_usage_on(plans, raw, ids, limits, at, identities::Writer::Pool)
    }

    /// One `claude -p` call on `token` (none: the CLI's own sign-in), as a
    /// session's would run, and what it printed.
    async fn probe_claude(&self, token: Option<&AccountToken>) -> Result<String, NoAnswer> {
        use tokio::io::AsyncWriteExt;
        let program = self
            .program_of(Engine::Claude)
            .map_err(|e| NoAnswer::uncalled(e.to_string()))?
            .to_path_buf();
        let base = self.0.state.lock().session_env.clone();
        let mut env = self.with_added(&base);
        for k in accounts::OUTRANKS_CLAUDE_TOKEN {
            env.remove(k);
        }
        env.remove(accounts::CLAUDE_TOKEN_ENV);
        // Its own folder: no project's settings or instructions are read.
        let cwd = self.0.opts.run_dir.join("probe");
        std::fs::create_dir_all(&cwd)
            .map_err(|_| NoAnswer::uncalled("Desk couldn't make a folder to probe in"))?;
        let mut cmd = match token {
            Some(_) => {
                env.insert(
                    crate::token_pipe::FD_ENV.into(),
                    crate::token_pipe::FD.into(),
                );
                let (sh, args) = crate::token_pipe::one_off(&program, PROBE_ARGS);
                let mut c = tokio::process::Command::new(sh);
                c.args(args);
                c
            }
            None => {
                let mut c = tokio::process::Command::new(&program);
                c.args(PROBE_ARGS);
                c
            }
        };
        let run = async {
            let mut child = cmd
                .current_dir(&cwd)
                .env_clear()
                .envs(env)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|_| NoAnswer::uncalled("Claude Code couldn't be run"))?;
            if let Some(mut stdin) = child.stdin.take() {
                if let Some(token) = token {
                    let mut line = token.expose().as_bytes().to_vec();
                    line.push(b'\n');
                    let _ = stdin.write_all(&line).await;
                }
            }
            child.wait_with_output().await.map_err(|_| NoAnswer {
                why: "Claude Code couldn't be run".into(),
                called: true,
            })
        };
        let wait = *self.0.probe_wait.lock();
        let out = tokio::time::timeout(wait, run)
            .await
            .map_err(|_| NoAnswer {
                why: "Claude Code didn't answer in time".into(),
                called: true,
            })??;
        let mut said = String::from_utf8_lossy(&out.stdout).into_owned();
        if said.trim().is_empty() {
            said = String::from_utf8_lossy(&out.stderr).into_owned();
        }
        Ok(said)
    }

    /// [`Self::fail_over`], where the person lets Desk move sessions, then
    /// [`Self::leave_held_models`], on their own task, one run at a time: one
    /// asked for while another runs makes that one run once more.
    pub(super) fn fail_over_soon(&self) {
        use std::sync::atomic::Ordering;
        let desk = self.clone();
        tokio::spawn(async move {
            loop {
                let one = match desk.0.failing_over.try_lock() {
                    Ok(one) => one,
                    Err(_) => {
                        desk.0.fail_over_again.store(true, Ordering::SeqCst);
                        // The run may have ended just before the flag was
                        // set: then this one runs it.
                        match desk.0.failing_over.try_lock() {
                            Ok(one) => one,
                            Err(_) => return,
                        }
                    }
                };
                desk.0.fail_over_again.store(false, Ordering::SeqCst);
                // Turned off, nothing moves by itself.
                if desk.auto_switch() {
                    desk.fail_over().await;
                }
                desk.leave_held_models().await;
                drop(one);
                if !desk.0.fail_over_again.swap(false, Ordering::SeqCst) {
                    return;
                }
            }
        });
    }

    /// Moves what runs on a login that can't serve (at its limit, or turned
    /// away) to the login with most headroom that a probe finds serving,
    /// one need at a time; a login a probe finds full or turned away is
    /// marked so and the next is tried. When none has room, the person is
    /// told once.
    pub(super) async fn fail_over(&self) {
        let mut tried: std::collections::HashSet<String> = Default::default();
        for _ in 0..MOVES_AT_MOST {
            let needs = self.account_needs_all();
            let Some(step) = self.next_step(&needs, &tried) else {
                break;
            };
            tried.insert(step.need.clone());
            if let Err(e) = self.verify_for_desk(step.engine, step.to.id).await {
                tracing::warn!(from = %step.from.name, to = %step.to.name, error = %e, "a login wasn't moved to: it can't serve");
                continue;
            }
            self.move_off(step).await;
        }
        self.tell_no_room().await;
    }

    /// The person moved sessions `moved` to `engine`'s login `to` by hand,
    /// from an app that can't warn them. Where that login may be at its
    /// limit, they are told what it may cost, once for them all, as Desk
    /// tells its own moves: what such an app does show.
    pub(crate) fn older_app_moved(&self, engine: Engine, to: Option<Uuid>, moved: &[Uuid]) {
        let Some(full) = self.limit_on(to).filter(|_| engine == Engine::Claude) else {
            return;
        };
        let labels: Vec<(Uuid, String)> = moved
            .iter()
            .filter_map(|id| self.view(*id).ok())
            .map(|v| (v.id, v.label().to_string()))
            .collect();
        if labels.is_empty() {
            return;
        }
        let name = Self::login_called(&self.0.state.lock(), to);
        let until = full
            .until
            .map(|u| format!(" until {}", when(u, self.timezone())))
            .unwrap_or_default();
        let text = format!(
            "You moved {} to {name}, which is at its {}{until}: what runs there may use extra \
             usage, which is charged.",
            and_list(&told_apart(&labels)),
            full.window_name(),
        );
        self.note(
            Event::new(Kind::LoginMoved, Party::desk(), None, text).detail(serde_json::json!({
                "to": { "id": to, "name": name },
                "sessions": moved,
                "why": "by_hand",
            })),
        );
    }

    /// The next move the needs ask for, not tried already.
    fn next_step(
        &self,
        needs: &[AccountNeed],
        tried: &std::collections::HashSet<String>,
    ) -> Option<Step> {
        let now = Utc::now();
        let st = self.0.state.lock();
        needs.iter().find_map(|n| match n {
            AccountNeed::Limit {
                id,
                engine,
                from,
                to,
                resets_at,
                ..
            } if !tried.contains(id)
                && !Self::unchecked_now(&st, to.id)
                && !Self::moving_to(&st, *engine, from.id, to.id).is_empty() =>
            {
                let standing = Self::standing_of(&st, from.id);
                let window = standing
                    .full_by(now)
                    .map_or("usage limit", |f| f.window_name());
                Some(Step {
                    need: id.clone(),
                    engine: *engine,
                    from: from.clone(),
                    to: to.clone(),
                    why: Why::Limit {
                        at: standing.live_hit().unwrap_or(now),
                        window,
                        until: *resets_at,
                    },
                })
            }
            AccountNeed::Refused {
                id,
                engine,
                account,
                reason,
                using: Some(to),
                ..
            } if !tried.contains(id)
                && !Self::unchecked_now(&st, to.id)
                && account.id.is_some_and(|a| Self::refused_now(&st, a, now))
                && !Self::moving_to(&st, *engine, account.id, to.id).is_empty() =>
            {
                Some(Step {
                    need: id.clone(),
                    engine: *engine,
                    from: account.clone(),
                    to: to.clone(),
                    why: Why::Refused {
                        at: account
                            .id
                            .and_then(|a| st.refused.get(&a))
                            .map_or(now, |r| r.at),
                        reason: reason.clone(),
                    },
                })
            }
            _ => None,
        })
    }

    /// The sessions of `engine` on `side` a move would take: not closed,
    /// not in a terminal of their own, not kept there by the person
    /// ([`Self::kept_at_limit`]), and not already moving (one waiting for its
    /// turn to end is moved, and told of, once).
    pub(super) fn moving_off(st: &super::State, engine: Engine, side: Option<Uuid>) -> Vec<Uuid> {
        let now = Utc::now();
        st.records
            .values()
            .filter(|r| {
                r.engine == engine
                    && r.state != SessionState::Closed
                    && r.terminal_id.is_none()
                    && r.origin != crate::model::Origin::External
                    && Self::side_of_session(st, r.id) == Some(side)
                    && !st.switches.contains_key(&r.id)
                    && !Self::kept_at_limit(st, r.id, now)
            })
            .map(|r| r.id)
            .collect()
    }

    /// Carries out `step`: each session told why it moved, the move Desk's,
    /// and the person told in one line.
    async fn move_off(&self, step: Step) {
        let tz = self.timezone();
        let at_words = |t: DateTime<Utc>| when(t, tz);
        let (because, said_why) = match &step.why {
            Why::Limit { at, window, until } => (
                format!(
                    "{} hit its {window}{}",
                    step.from.name,
                    until
                        .map(|u| format!(" (it resets {})", at_words(u)))
                        .unwrap_or_default()
                ),
                format!("{} hit its {window} at {}", step.from.name, at_words(*at)),
            ),
            Why::Refused { at, reason } => (
                format!("{} was turned away: {reason}", step.from.name),
                format!(
                    "{} was turned away at {} ({reason})",
                    step.from.name,
                    at_words(*at)
                ),
            ),
        };
        let moving = {
            let st = self.0.state.lock();
            Self::moving_to(&st, step.engine, step.from.id, step.to.id)
        };
        if moving.is_empty() {
            return;
        }
        let now = at_words(Utc::now());
        let note = format!(
            "Desk moved this session from {} to {} at {now}, because {because}. The conversation \
             is the same; it runs on {} from here.",
            step.from.name, step.to.name, step.to.name
        );
        {
            let mut st = self.0.state.lock();
            for id in &moving {
                st.switch_notes.insert(*id, (step.to.id, note.clone()));
            }
        }
        let by = By::desk(&format!(
            "{because}, so Desk moved its sessions to {}",
            step.to.name
        ));
        let done = match self
            .move_all_off(step.engine, step.from.id, step.to.id, by)
            .await
        {
            Ok(done) => done,
            Err(e) => {
                tracing::warn!(error = %e, "couldn't move sessions off a login that can't serve");
                let mut st = self.0.state.lock();
                for id in &moving {
                    st.switch_notes.remove(id);
                }
                return;
            }
        };
        let moved: Vec<Uuid> = done
            .now
            .iter()
            .chain(&done.after_turn)
            .chain(&done.next_start)
            .copied()
            .collect();
        {
            // Told only as it carries on now or after its turn: one that
            // moves at its next start was told nothing it would hear.
            let mut st = self.0.state.lock();
            for id in &done.next_start {
                st.switch_notes.remove(id);
            }
        }
        // Only those this move took: one already moving was told of then.
        let moved: Vec<Uuid> = moved.into_iter().filter(|id| moving.contains(id)).collect();
        {
            // A session it didn't take is told nothing of it later.
            let mut st = self.0.state.lock();
            for id in moving.iter().filter(|id| !moved.contains(id)) {
                st.switch_notes.remove(id);
            }
        }
        tracing::info!(
            from = %step.from.name,
            to = %step.to.name,
            moved = moved.len(),
            "sessions moved off a login that can't serve"
        );
        if moved.is_empty() {
            return;
        }
        let labels: Vec<(Uuid, String)> = moved
            .iter()
            .filter_map(|id| self.view(*id).ok())
            .map(|v| (v.id, v.label().to_string()))
            .collect();
        let names = told_apart(&labels);
        let text = format!(
            "{said_why}; I moved {} to {}.",
            and_list(&names),
            step.to.name
        );
        self.note(
            Event::new(Kind::LoginMoved, Party::desk(), None, text).detail(serde_json::json!({
                "from": { "id": step.from.id, "name": step.from.name },
                "to": { "id": step.to.id, "name": step.to.name },
                "sessions": moved,
                "why": match &step.why { Why::Limit { .. } => "limit", Why::Refused { .. } => "refused" },
            })),
        );
    }

    /// When sessions sit on a login that can't serve and no login of the
    /// same provider has room (each full, turned away, or not answering a
    /// probe), the person is told so once, with when each resets; again only
    /// once that changes. Whether it changed is read from the logins' states,
    /// never the words (a reset said "Fri 16:00" reads "16:00" on Friday).
    async fn tell_no_room(&self) {
        let needs = self.account_needs_all();
        let now = Utc::now();
        let tz = self.timezone();
        let said = {
            let mut st = self.0.state.lock();
            let stuck = |n: &AccountNeed| match n {
                AccountNeed::AllFull { engine, .. } => Some(*engine),
                // Turned away and not yet seen serving, as the parts say.
                AccountNeed::Refused {
                    account,
                    using: None,
                    engine,
                    ..
                } if account.id.is_some_and(|a| st.refused.contains_key(&a))
                    && !Self::moving_off(&st, *engine, account.id).is_empty() =>
                {
                    Some(*engine)
                }
                // A move it couldn't check: sessions still on a full login.
                AccountNeed::Limit {
                    engine, from, to, ..
                } if Self::unchecked_now(&st, to.id)
                    && !Self::moving_off(&st, *engine, from.id).is_empty() =>
                {
                    Some(*engine)
                }
                _ => None,
            };
            let engine = needs.iter().find_map(stuck);
            let (key, text) = match engine {
                None => (None, None),
                Some(engine) => {
                    let mut key = Vec::new();
                    let mut parts = Vec::new();
                    for a in st.accounts.iter().filter(|a| a.engine == engine) {
                        let standing = Self::standing_of(&st, Some(a.id));
                        let full = standing.held(now);
                        // Turned away and not yet seen serving: so, until a
                        // probe or a turn on it says otherwise.
                        let (k, part) = match (st.refused.get(&a.id), full) {
                            (Some(r), _) => (
                                format!("refused:{}", r.reason),
                                format!("{} is turned away ({})", a.name, r.reason),
                            ),
                            (None, Some(f)) => (
                                format!(
                                    "full:{}:{}",
                                    f.window_name(),
                                    f.until.map(|u| u.to_rfc3339()).unwrap_or_default()
                                ),
                                match f.until {
                                    Some(u) => format!(
                                        "{}'s {} resets {}",
                                        a.name,
                                        f.window_name(),
                                        when(u, tz)
                                    ),
                                    None => format!(
                                        "{} is at its {}, no reset time yet",
                                        a.name,
                                        f.window_name()
                                    ),
                                },
                            ),
                            (None, None) if standing.model_bars(now).next().is_some() => (
                                format!(
                                    "held:{}",
                                    standing
                                        .held_said(now, |u| u.to_rfc3339())
                                        .unwrap_or_default()
                                ),
                                format!(
                                    "{} is {}",
                                    a.name,
                                    standing.held_said(now, |u| when(u, tz)).unwrap_or_default()
                                ),
                            ),
                            (None, None) if Self::unchecked_now(&st, Some(a.id)) => (
                                "unchecked".into(),
                                format!(
                                    "{} {}",
                                    a.name,
                                    Self::unchecked_said(&st, Some(a.id), now)
                                ),
                            ),
                            (None, None) => (
                                "unusable".into(),
                                format!("{} has no sign-in Desk can use", a.name),
                            ),
                        };
                        key.push(format!("{}={k}", a.id));
                        parts.push(part);
                    }
                    if engine == Engine::Claude && Self::unchecked_now(&st, None) {
                        key.push("own=unchecked".into());
                        parts.push(format!(
                            "this computer's own sign-in {}",
                            Self::unchecked_said(&st, None, now)
                        ));
                    }
                    (
                        Some(format!("{}|{}", engine.as_str(), key.join("|"))),
                        Some(format!(
                            "No {} login has room to move your sessions to: {}.",
                            engine.title(),
                            parts.join("; ")
                        )),
                    )
                }
            };
            // Read and set together: two looks close together say it once.
            if key == st.no_room_told {
                return;
            }
            st.no_room_told = key.clone();
            drop(st);
            self.keep_state(NO_ROOM_TOLD, serde_json::json!(key));
            text
        };
        if let Some(text) = said {
            self.note(Event::new(Kind::LoginsFull, Party::desk(), None, text));
        }
    }

    /// Whether `side` is left out of moves until Desk checks it again: its
    /// last check before one didn't answer, or served without saying the
    /// plan's windows and is too old to go by.
    pub(super) fn unchecked_now(st: &super::State, side: Option<Uuid>) -> bool {
        Self::unchecked_at(st, side, Utc::now())
    }

    /// [`Self::unchecked_now`], at `now`.
    pub(super) fn unchecked_at(st: &super::State, side: Option<Uuid>, now: DateTime<Utc>) -> bool {
        let failed = st
            .unchecked
            .get(&side)
            .is_some_and(|(at, _)| at.elapsed() < UNCHECKED_FOR);
        failed || {
            let ok_at = Self::standing_of(st, Self::canonical(st, side)).ok_at;
            Self::untaught(st, side)
                .iter()
                .any(|(_, u)| u.holds_back(ok_at, now))
        }
    }

    /// Why `side` is left out of moves at `now` ([`Self::unchecked_at`]),
    /// after its name.
    fn unchecked_said(st: &super::State, side: Option<Uuid>, now: DateTime<Utc>) -> &'static str {
        let unsaid = Self::untaught(st, side)
            .iter()
            .any(|(_, u)| u.served && u.holds_back(None, now));
        match unsaid {
            true => "didn't say how much of its plan is left at Desk's last check",
            false => "didn't answer Desk's last check",
        }
    }

    /// Whether the wait after a call that taught nothing, a move's check or a
    /// read, is over at `now` and moves may go to its login: true once for
    /// each such call, so the needs are looked at again though nothing else
    /// happens (the timer reads no such login). One that ends while the login
    /// may be at its limit, or is passed over, is kept until that ends.
    pub(super) fn waits_over(st: &mut super::State, now: DateTime<Utc>) -> bool {
        let seen: &super::State = st;
        let over: Vec<identities::Raw> = seen
            .told_nothing
            .keys()
            .filter(|raw| {
                let Some(side) = Self::side_of_raw(seen, raw) else {
                    return false;
                };
                let standing = Self::standing_of(seen, side);
                Self::untaught(seen, side)
                    .iter()
                    .any(|(on, u)| on == *raw && !u.woken && u.over(standing.ok_at, now))
                    && standing.at_limit(now).is_none()
                    && !Self::unchecked_at(seen, side, now)
            })
            .cloned()
            .collect();
        for raw in &over {
            if let Some(untaught) = st.told_nothing.get_mut(raw) {
                untaught.woken = true;
            }
        }
        !over.is_empty()
    }
}

/// Sessions' names for one line: one that two share is told apart by the
/// start of its id, in brackets.
pub(super) fn told_apart(labels: &[(Uuid, String)]) -> Vec<String> {
    labels
        .iter()
        .map(
            |(id, label)| match labels.iter().filter(|(_, l)| l == label).count() {
                1 => label.clone(),
                _ => format!("{label} [{}]", &id.to_string()[..8]),
            },
        )
        .collect()
}

/// "Work", with its first letter as a sentence begins.
pub(super) fn opening(name: &str) -> String {
    let mut chars = name.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// When a login at its limit was last heard of since it was signed in: when
/// it stopped, if nothing was read since, and when its plan was last read, if
/// it was.
pub(super) fn last_heard(standing: &accounts::Standing, tz: chrono_tz::Tz) -> String {
    let since_sign_in = |at: &DateTime<Utc>| {
        standing
            .signed_in_at
            .is_none_or(|signed_in| *at >= signed_in)
    };
    let read = standing.read_at.filter(since_sign_in);
    let stopped = standing
        .hit_at
        .filter(since_sign_in)
        .filter(|hit| read.is_none_or(|read| *hit > read));
    let plan = match read {
        Some(read) => format!("Its plan was last read at {}", when(read, tz)),
        None => "Its plan was never read".into(),
    };
    match stopped {
        Some(hit) => format!("It stopped on a limit at {}. {plan}", when(hit, tz)),
        None => plan,
    }
}

/// "18:53" today, "Fri 16:00" within the week, "21 Nov 16:00" further.
pub(super) fn when(t: DateTime<Utc>, tz: chrono_tz::Tz) -> String {
    let local = t.with_timezone(&tz);
    let today = Utc::now().with_timezone(&tz).date_naive();
    let days = (local.date_naive() - today).num_days();
    match days {
        0 => local.format("%H:%M").to_string(),
        -6..=6 => local.format("%a %H:%M").to_string(),
        _ => local.format("%-d %b %H:%M").to_string(),
    }
}

/// "A", "A and B", "A, B and C".
pub(super) fn and_list(names: &[String]) -> String {
    match names {
        [] => "its sessions".into(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_listed_as_a_sentence_says_them() {
        let n = |v: &[&str]| and_list(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(n(&["A"]), "A");
        assert_eq!(n(&["A", "B"]), "A and B");
        assert_eq!(n(&["A", "B", "C"]), "A, B and C");
    }

    #[test]
    fn two_sessions_of_one_name_are_told_apart_by_their_ids() {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let named = told_apart(&[
            (a, "auth-fix".into()),
            (b, "auth-fix".into()),
            (c, "invites".into()),
        ]);
        assert_eq!(named[0], format!("auth-fix [{}]", &a.to_string()[..8]));
        assert_eq!(named[1], format!("auth-fix [{}]", &b.to_string()[..8]));
        assert_eq!(named[2], "invites");
    }
}
