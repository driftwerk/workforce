//! Sessions whose model their login is held for: what becomes of them. Desk
//! moves one by itself only onto a login where a turn can't be charged
//! ([`accounts::Standing::by_itself`]); else it says so once, and the
//! person decides. It never changes a session's model.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::model_limit::{family_name, ExtraUsage, ModelHold};

use super::failover::{and_list, opening, told_apart, when, Bar, Probing, MOVES_AT_MOST};
use super::identities::{On, Raw, NOT_KNOWN};
use super::{Desk, DeskError, State, Yes};
use crate::crew::{By, Event, Kind, Party, PartyKind};
use crate::engine::Engine;
use crate::engine_accounts::{self as accounts, ByItself};
use crate::given::Giver;
use crate::line::{LineMessage, Wait};
use crate::model::{DeskEvent, ModelHeld, Origin, RestartFor, SessionRecord, SessionState};
use crate::runs_on::RunsOn;

/// Where what the person was told of sessions left on a login held for their
/// model is kept, so each is said once, a restart too.
pub(super) const HELD_TOLD: &str = "accounts.heldModelsTold";

/// The sessions the person was told of, by login, model and reset, then by
/// what they were told: that they may move them ("offer"), that no login
/// has room ("none"), or that a message waits for them ("waits").
pub(super) type HeldTold = BTreeMap<String, BTreeMap<String, BTreeSet<Uuid>>>;

/// What a turn runs on, and what that is held for of one model.
type HeldOn = (On, ModelHold);

/// The sessions that run on a model their login is held for.
struct Stuck {
    /// Known to run on it. Else what waits for them does because that isn't
    /// known.
    known: bool,
    /// Said for a message that waits for them, not for the hold itself.
    waits: bool,
    from: Option<Uuid>,
    hold: ModelHold,
    sessions: Vec<Uuid>,
}

/// What Desk does next for them.
enum Leave {
    Move {
        stuck: Stuck,
        to: Option<Uuid>,
    },
    /// Whether extra usage is off there was read too long ago to go by.
    Check(Option<Uuid>),
}

impl Desk {
    /// This computer's own sign-in is held as `hold` says: for tests of what
    /// asks before it starts there.
    #[cfg(any(test, feature = "test-support"))]
    pub fn hold_own_sign_in(&self, hold: ModelHold) {
        let mut st = self.0.state.lock();
        let own = Self::raw_of(&st, None);
        Self::standing_mut(&mut st, &own).model_holds = vec![hold];
    }

    /// How Desk says, before the person says yes, that it may cost. A yes to
    /// words without it is no yes to a charge.
    pub const MAY_CHARGE: &'static str = "A turn there may be charged as extra usage.";

    /// What `on` is held for as `hold` says, and what a turn there may cost.
    fn held_warning(&self, (on, hold): HeldOn) -> String {
        format!(
            "{}. {}",
            opening(&self.bar_said_on(&on, &Bar::Model(hold))),
            Self::MAY_CHARGE
        )
    }

    /// What the person is told before session `id`'s work is handed to a new
    /// session of `engine` on the login `named`: that it is held for the
    /// model that one would run on, or may.
    pub fn handoff_may_charge(
        &self,
        id: Uuid,
        engine: Engine,
        named: Option<Option<Uuid>>,
    ) -> Option<String> {
        // The model it ran on, on the same engine.
        let model = {
            let st = self.0.state.lock();
            let source = st.records.get(&id).filter(|r| r.engine == engine);
            source.and_then(|r| r.model.clone())
        };
        self.start_may_charge(engine, named, model.as_deref())
    }

    /// What the person is told before a session of `engine` starts on `model`
    /// on the login `named` ([`Self::sure_login`]): that it is held for that
    /// model, or may be.
    pub(super) fn start_may_charge(
        &self,
        engine: Engine,
        named: Option<Option<Uuid>>,
        model: Option<&str>,
    ) -> Option<String> {
        let side = self
            .sure_login(named)
            .filter(|_| engine == Engine::Claude)?;
        let (whoever, held) = {
            let st = self.0.state.lock();
            let held = Self::held_on_login(&st, side, RunsOn::starting(model))?;
            (Self::yes_for_whoever(&st, side), held)
        };
        Some(format!("{whoever}{}", self.held_warning(held)))
    }

    /// What the person is told before session `id`, its own login held for
    /// its model, is moved to `login`.
    pub fn switch_may_charge(&self, id: Uuid, login: Uuid) -> Option<String> {
        let side = Some(login);
        let st = self.0.state.lock();
        if st.records.get(&id)?.engine != Engine::Claude || !Self::persons_to_move(&st, id, side) {
            return None;
        }
        let hold = Self::held_from(&st, id, Engine::Claude, side);
        let name = Self::login_called(&st, side);
        drop(st);
        Some(match hold {
            Some(hold) => self.held_warning((On::Side(side), hold)),
            None => format!(
                "{}'s extra usage isn't known to be off. {}",
                opening(&name),
                Self::MAY_CHARGE
            ),
        })
    }

    /// Why no one can move session `id` to `login` yet, where that is held
    /// for a model it may run on: the person's yes to the charge can't be
    /// asked for, so Desk refuses the move.
    pub fn switch_held(&self, id: Uuid, login: Uuid) -> Option<String> {
        let side = Some(login);
        let hold = {
            let st = self.0.state.lock();
            let engine = st.records.get(&id)?.engine;
            Self::held_from(&st, id, engine, side)?
        };
        Some(format!(
            "{} Name another login: Desk moves nothing there while it is held",
            self.held_warning((On::Side(side), hold))
        ))
    }

    /// What is known of the model `r`, to be resumed, runs on, and what its
    /// login is held for of it.
    fn resumes_on_held(&self, r: &SessionRecord) -> Option<(RunsOn, HeldOn)> {
        if r.engine != Engine::Claude {
            return None;
        }
        let st = self.0.state.lock();
        let runs = Self::runs_on(&st, r.id);
        Self::held_on_login(&st, r.account, runs).map(|held| (runs, held))
    }

    /// What the person is told before work is handed back to `r`, which goes
    /// on where it ran.
    pub(super) fn back_may_charge(&self, r: &SessionRecord) -> Option<String> {
        let (_, held) = self.resumes_on_held(r)?;
        let whoever = Self::yes_for_whoever(&self.0.state.lock(), r.account);
        Some(format!("{whoever}{}", self.held_warning(held)))
    }

    /// Refuses to hand work back to `r` while its login is held for a model
    /// it may run on, unless the person `said_yes` to what that may cost.
    pub(super) fn may_hand_back(&self, r: &SessionRecord, said_yes: bool) -> Result<(), DeskError> {
        match self.back_may_charge(r).filter(|_| !said_yes) {
            Some(warning) => Err(DeskError::AtLimit(format!(
                "{warning} Nothing was handed back. Move that session to another login first"
            ))),
            None => Ok(()),
        }
    }

    /// `r` is about to go on where it ran, on the person's yes to what that
    /// may cost: what its login is held for of its model ends, and the yes is
    /// kept, as a move's is, for what isn't known to be its model. `of`: what
    /// it would have started on as the yes was looked at.
    pub(super) fn hands_back_all_the_same(&self, r: &SessionRecord, of: Option<Raw>) {
        let Some((runs, (_, hold))) = self.resumes_on_held(r) else {
            return;
        };
        let ended = {
            let mut st = self.0.state.lock();
            let still = Self::login_as(&st, r.account) == of;
            // One given while that wasn't known is over once it is.
            if still || of.is_some() {
                let until = hold.bars_until();
                st.kept_at_limit.insert(r.id, Yes { of, until });
            }
            still
                && Self::yes_ends_holds(&st, r.id, r.account)
                && Self::try_held_model(&mut st, runs, r.account)
        };
        if ended {
            self.keep_standing();
            self.announce_accounts();
            self.held_words_go();
        }
    }

    /// The hold on the login session `id` runs on for the model it runs on.
    fn held_there(st: &State, id: Uuid, now: DateTime<Utc>) -> Option<ModelHold> {
        let runs = Self::runs_on(st, id);
        let held =
            |on| Self::model_hold_on(st, on, now, |h| runs.on(&h.model)).map(|(_, hold)| hold);
        let kept = st.live.get(&id).and_then(|l| l.own_key.clone());
        match (Self::on_session(st, id), kept) {
            // Another login's isn't known to be on it: only what goes in
            // there waits on that. Its own is, though never named, as is one
            // that waits for its name.
            (On::Unread, Some(key)) => held(On::Before(key)),
            (On::Unread, None) => held(On::Side(Self::canonical(st, None)))
                .or_else(|| held(On::Before(NOT_KNOWN.into()))),
            (on, _) => held(on),
        }
    }

    /// The hold where session `id` runs now for a model it may run on: on the
    /// sign-in it was started on, though the CLI has another since. Said
    /// whatever the person said yes to.
    pub(super) fn held_where_it_runs(st: &State, id: Uuid) -> Option<ModelHold> {
        let runs = Self::runs_on(st, id);
        let on = st
            .live
            .contains_key(&id)
            .then(|| Self::on_session(st, id))?;
        Self::model_hold_on(st, on, Utc::now(), |h| !runs.on_another(&h.model))
            .map(|(_, hold)| hold)
    }

    /// Refuses words that aren't the person's own for session `id` while its
    /// login is held for the model it runs on, or may: they would start a turn
    /// that may be charged. Only one known to run another now takes them. No
    /// one named is not the person.
    pub(super) fn held_model_refuses(&self, id: Uuid, by: Option<&By>) -> Result<(), DeskError> {
        self.held_refuses(id, by, Self::held_now)
    }

    /// [`Self::held_model_refuses`], for session `id` started again with
    /// words to go on: its start may bring back the model its record says.
    pub(super) fn held_model_refuses_start(
        &self,
        id: Uuid,
        by: Option<&By>,
    ) -> Result<(), DeskError> {
        self.held_refuses(id, by, Self::held_at_start)
    }

    /// The hold on the sign-in this computer has now, for the model session
    /// `id` runs on now or may, where that one runs on another of its own, or
    /// it can't be told that it doesn't. Whether a running Claude Code takes
    /// up a sign-in made since isn't known, so a turn may be charged there
    /// too. Whatever the person said yes to.
    pub(super) fn other_held(st: &State, id: Uuid, now: DateTime<Utc>) -> Option<HeldOn> {
        let claude = st.records.get(&id)?.engine == Engine::Claude;
        let own = claude && st.live.contains_key(&id) && Self::running_on(st, id).is_none();
        if !own || Self::runs_as(st, id) == Self::login_as(st, None) {
            return None;
        }
        let runs = Self::runs_on(st, id);
        Self::model_hold_on(st, Self::on_login(st, None), now, |h| {
            !runs.now_on_another(&h.model)
        })
    }

    /// Why the person's yes for session `id` to go on isn't enough: it would
    /// cover the sign-in the session runs on, and the one there is now is
    /// `held` too, or may be ([`Self::other_held`]). What restarting it does.
    pub(super) fn restart_first(&self, id: Uuid, (_, hold): HeldOn) -> DeskError {
        let tz = self.timezone();
        let st = self.0.state.lock();
        let held = Bar::Model(hold.clone()).what();
        let until = match hold.said {
            true => format!(" until {}", when(hold.until, tz)),
            false => String::new(),
        };
        let record = st.records.get(&id);
        let account = record.and_then(|r| r.account);
        let why = match st.own_known {
            true => format!(
                "This session was started on another sign-in than this computer has now, and that \
                 one is {held}{until}. Desk can't tell which of the two a turn would use, so a \
                 yes for one isn't enough, and none was kept."
            ),
            false => format!(
                "Claude Code doesn't say who this computer is signed in as, and a Claude login is \
                 {held}{until}. A yes now would be for the sign-in this session was started on, so \
                 it wouldn't be enough, and none was kept. Desk keeps trying to read it."
            ),
        };
        let then = match (account, st.own_known) {
            (Some(_), _) => format!(
                "it then runs on {} again, and on that login alone",
                Self::login_called(&st, account)
            ),
            (None, true) => {
                "it then runs on the present sign-in, and you can say yes to that".into()
            }
            (None, false) => {
                "you can then say yes for whoever this computer is signed in as".into()
            }
        };
        // That sign-in is held, or may be, so they wait for the yes to it.
        let waiting = match account {
            Some(_) => "may go in soon after",
            None => "go in once you say yes",
        };
        // Only that one is held: a restart takes it there.
        let onto = account.is_none() && Self::held_where_it_runs(&st, id).is_none();
        let onto = match onto {
            true => {
                " The sign-in it runs on now isn't held, so a restart takes it onto one that \
                     is or may be: moving it to another login may be better."
            }
            false => "",
        };
        let model = match record.and_then(|r| r.model.as_deref()) {
            Some(model) => format!(" It will start on the model {model}."),
            None => " It will start on the model Claude Code picks itself.".into(),
        };
        DeskError::Conflict(format!(
            "{why} Restart the session: {then}. Its conversation is kept; a turn in progress is \
             stopped, and messages that wait for it {waiting}.{onto}{model}"
        ))
    }

    /// What a yes to a start on login `side` is for, where the person has to
    /// be told: nothing says who this computer is signed in as.
    pub(super) fn yes_for_whoever(st: &State, side: Option<Uuid>) -> &'static str {
        match side.is_none() && !st.own_known {
            true => {
                "Claude Code doesn't say who this computer is signed in as, so a yes is for \
                 whoever that is. "
            }
            false => "",
        }
    }

    /// What session `id` runs on, and the hold there that keeps words
    /// typed into it now from starting a turn: on the sign-in it was started
    /// on, and on the one this computer has now. Each takes a yes of its own.
    fn held_now(st: &State, id: Uuid, now: DateTime<Utc>) -> Option<HeldOn> {
        let on = Self::on_session(st, id);
        let runs = Self::runs_as(st, id);
        Self::holds_back(st, id, (on, runs), RunsOn::now_on_another, now).or_else(|| {
            let present = Self::login_as(st, None);
            Self::other_held(st, id, now).filter(|_| !Self::said_yes(st, id, present.as_ref(), now))
        })
    }

    /// The same for session `id` started again with words to go on: on the
    /// login its record names, whatever it ran on before.
    fn held_at_start(st: &State, id: Uuid, now: DateTime<Utc>) -> Option<HeldOn> {
        let login = st.records.get(&id)?.account;
        let on = Self::on_login(st, login);
        Self::holds_back(
            st,
            id,
            (on, Self::login_as(st, login)),
            RunsOn::on_another,
            now,
        )
    }

    /// The hold on `on`, the credential `raw`, that keeps session `id` from a
    /// turn there no one said yes to: for any model it isn't known to be off, as `off` tells.
    fn holds_back(
        st: &State,
        id: Uuid,
        (on, raw): (On, Option<Raw>),
        off: fn(RunsOn, &str) -> bool,
        now: DateTime<Utc>,
    ) -> Option<HeldOn> {
        // Asked for every view of a session: most often no login is held.
        if !Self::any_held(st, now) {
            return None;
        }
        let claude = st.records.get(&id)?.engine == Engine::Claude;
        // Their yes counts for one whose model isn't known too, whose hold it
        // couldn't end.
        if !claude || Self::said_yes(st, id, raw.as_ref(), now) {
            return None;
        }
        let runs = Self::runs_on(st, id);
        Self::model_hold_on(st, on, now, |h| !off(runs, &h.model))
    }

    /// Whether any Claude login Desk knows of is held for a model now.
    pub(super) fn any_held(st: &State, now: DateTime<Utc>) -> bool {
        let mut kept = st.standing.values().chain(st.own_standing.values());
        kept.any(|s| s.model_bars(now).next().is_some())
    }

    /// What a view of session `id` says of its login's hold for the model it
    /// runs on, or may: there whenever words that aren't the person's own
    /// would be refused, typed in or, where it isn't running, to start it.
    pub(super) fn model_held(st: &State, id: Uuid, now: DateTime<Utc>) -> Option<ModelHeld> {
        let (_, hold) = match st.live.contains_key(&id) {
            true => Self::held_now(st, id, now),
            false => Self::held_at_start(st, id, now),
        }?;
        let r = st.records.get(&id)?;
        let own_terminal = r.terminal_id.is_some() || r.origin == Origin::External;
        let restart_for = Self::other_held(st, id, now)
            .filter(|_| !own_terminal)
            .map(|_| match st.own_known {
                true => RestartFor::OtherSignIn,
                false => RestartFor::SignInUnread,
            });
        Some(ModelHeld {
            until: hold.said.then_some(hold.until),
            model: hold.model,
            restart_for,
        })
    }

    /// Tells every Desk of the sessions, or of `only` one, whose
    /// [`Self::model_held`] isn't what was last told: a hold starts and ends
    /// with no change of the session itself. Said under the lock, as a change
    /// is, so never after a newer view.
    pub(super) fn tell_model_held(&self, only: Option<Uuid>) {
        let now = Utc::now();
        let mut guard = self.0.state.lock();
        let st = &mut *guard;
        st.held_shown.retain(|id, _| st.records.contains_key(id));
        let ids: Vec<Uuid> = match only {
            Some(id) => vec![id],
            None => st.records.keys().copied().collect(),
        };
        for id in ids {
            // One closed isn't shown: told of, it would be again.
            let open = (st.records.get(&id)).is_none_or(|r| r.state != SessionState::Closed);
            let held = open.then(|| Self::model_held(st, id, now)).flatten();
            if st.held_shown.get(&id) == held.as_ref() {
                continue;
            }
            match held {
                Some(held) => st.held_shown.insert(id, held),
                None => st.held_shown.remove(&id),
            };
            if let Some(r) = st.records.get(&id).filter(|_| open) {
                self.announce(DeskEvent::Session {
                    session: Box::new(Self::view_of(st, r)),
                });
            }
        }
    }

    fn held_refuses(
        &self,
        id: Uuid,
        by: Option<&By>,
        held: fn(&State, Uuid, DateTime<Utc>) -> Option<HeldOn>,
    ) -> Result<(), DeskError> {
        // Nor what Desk or a boss wrote and the person only set going.
        if Giver::of(by) == Giver::Person {
            return Ok(());
        }
        let hold = held(&self.0.state.lock(), id, Utc::now());
        match hold {
            Some(held) => Err(DeskError::Conflict(format!(
                "{} Only the person's own messages go in until the hold ends, they move it to \
                 another login, or it has replied on another model",
                self.held_warning(held)
            ))),
            None => Ok(()),
        }
    }

    /// Refuses the person's click to allow what session `id` was refused while
    /// its login is held for a model it isn't known to be off: Desk would type
    /// words of its own that start a turn there, and nothing told them it may
    /// be charged.
    pub(super) fn held_model_refuses_allow(&self, id: Uuid) -> Result<(), DeskError> {
        let held = Self::held_now(&self.0.state.lock(), id, Utc::now());
        let Some(held) = held else {
            return Ok(());
        };
        Err(DeskError::Conflict(format!(
            "{} To allow this, Desk would type words into the session that start a turn there, so \
             nothing was allowed yet. You can type in the session yourself, or pick another model \
             in it first and then type. While the session still asks for this, you can click again \
             once the hold has ended",
            self.held_warning(held)
        )))
    }

    /// Whether session `id`, its own login held for the model it runs on, may
    /// go to `to` only if the person says so: a turn there may be charged.
    pub(super) fn persons_to_move(st: &State, id: Uuid, to: Option<Uuid>) -> bool {
        let now = Utc::now();
        Self::held_there(st, id, now).is_some_and(|hold| {
            let there = Self::standing_of(st, Self::canonical(st, to));
            there.by_itself(&hold.model, now) != ByItself::Moves
        })
    }

    /// Whether the person's yes for session `id` to run on `login` is one to
    /// that login as it is now, whose holds end by it: the session moves
    /// there, starts there, or runs there. Not where it stays on a sign-in
    /// the CLI has no longer, or was signed in again inside: the yes is for
    /// it alone. Nor while it isn't known who the CLI is signed in as.
    pub(super) fn yes_ends_holds(st: &State, id: Uuid, login: Option<Uuid>) -> bool {
        if login.is_none() && !st.own_known {
            return false;
        }
        let named = st.records.get(&id).map(|r| r.account);
        let stays = st.live.contains_key(&id) && named == Some(login);
        !stays || Self::on_session(st, id) == On::Side(Self::canonical(st, login))
    }

    /// The person, told that it may be charged, chose to run a session on
    /// `login` all the same: what `login` is held for that the session,
    /// started again there, runs on as far as `runs` says ends now. Refused
    /// again, it is held anew. Whether that ended any.
    pub(super) fn try_held_model(st: &mut State, runs: RunsOn, login: Option<Uuid>) -> bool {
        let now = Utc::now();
        let side = Self::canonical(st, login);
        let models: Vec<String> = Self::standing_of(st, side)
            .model_bars(now)
            .filter(|h| runs.starts_on(&h.model))
            .map(|h| h.model.clone())
            .collect();
        if models.is_empty() {
            return false;
        }
        Self::end_held_models(st, side, &models, now);
        true
    }

    /// The credentials of login `side`: each keeps what was heard on it.
    fn raws_of(st: &State, side: Option<Uuid>) -> Vec<Raw> {
        let mut raws = vec![Self::raw_of(st, side)];
        raws.extend(
            st.own_standing
                .keys()
                .map(|key| Raw::Own(key.clone()))
                .filter(|raw| Self::side_of_raw(st, raw) == Some(side)),
        );
        raws
    }

    /// What login `side` is held for of `models` is over since `at`. Kept as
    /// over, so an older copy of it doesn't bring it back.
    fn end_held_models(st: &mut State, side: Option<Uuid>, models: &[String], at: DateTime<Utc>) {
        for raw in Self::raws_of(st, side) {
            for hold in &mut Self::standing_mut(st, &raw).model_holds {
                if models.contains(&hold.model) && hold.over_at.is_none() {
                    hold.over_at = Some(at);
                }
            }
        }
        // Held anew, it is news again.
        let ended: Vec<String> = models.iter().map(|m| Self::held_of(side, m)).collect();
        st.held_told
            .retain(|key, _| !ended.iter().any(|of| key.starts_with(of.as_str())));
    }

    /// This computer's Claude Code was signed in again at `at`: what its
    /// login was refused for of one model before then is over, one only read
    /// of later too. Its plan's own stop isn't. Whether that ended any.
    pub(super) fn own_holds_end(st: &mut State, at: DateTime<Utc>) -> bool {
        let now = Utc::now();
        let at = at.min(now);
        let side = Self::canonical(st, None);
        let models: Vec<String> = Self::standing_of(st, side)
            .model_bars(now)
            .filter(|h| h.at < at)
            .map(|h| h.model.clone())
            .collect();
        Self::end_held_models(st, side, &models, at);
        for raw in Self::raws_of(st, side) {
            let standing = Self::standing_mut(st, &raw);
            standing.model_holds_from = standing.model_holds_from.max(Some(at));
        }
        !models.is_empty()
    }

    /// Every session on a model its login is held for that a move would take,
    /// by login and model, where any of them is running.
    fn stuck_on_models(st: &State, now: DateTime<Utc>) -> Vec<Stuck> {
        let mut stuck = Vec::new();
        for (from, standing) in Self::effective_standing(st) {
            for hold in standing.model_bars(now) {
                let mut sessions = Self::moving_off(st, Engine::Claude, from);
                sessions.retain(|id| Self::runs_on(st, *id).on(&hold.model));
                if sessions.iter().any(|id| st.live.contains_key(id)) {
                    stuck.push(Stuck {
                        known: true,
                        waits: false,
                        from,
                        hold: hold.clone(),
                        sessions,
                    });
                }
            }
        }
        stuck
    }

    /// Whether words wait for session `id`, running, for a hold on its login.
    fn held_words_wait(st: &State, id: Uuid) -> bool {
        st.live.contains_key(&id) && st.held_waits.contains(&id) && Self::line_has_waiting(st, id)
    }

    /// The running sessions that words wait for on a login held for a model
    /// they aren't known to be on or off, by login and model.
    fn waited_on_unknown(st: &State, now: DateTime<Utc>) -> Vec<Stuck> {
        let mut stuck = Vec::new();
        for (from, standing) in Self::effective_standing(st) {
            for hold in standing.model_bars(now) {
                let mut sessions = Self::moving_off(st, Engine::Claude, from);
                sessions.retain(|id| {
                    let runs = Self::runs_on(st, *id);
                    Self::held_words_wait(st, *id)
                        && !runs.on(&hold.model)
                        && !runs.now_on_another(&hold.model)
                });
                if !sessions.is_empty() {
                    stuck.push(Stuck {
                        known: false,
                        waits: false,
                        from,
                        hold: hold.clone(),
                        sessions,
                    });
                }
            }
        }
        stuck
    }

    /// `m` for session `id` is kept on its line by `hold`, or goes in. The
    /// first a hold on its login keeps has the person told; what is their own
    /// goes in all the same, and says nothing of the rest.
    pub(super) fn held_waits(&self, id: Uuid, m: &LineMessage, hold: Option<Wait>) {
        let news = {
            let mut st = self.0.state.lock();
            match hold {
                Some(Wait::HeldModel) => st.held_waits.insert(id),
                None if m.from.kind != PartyKind::You => {
                    st.held_waits.remove(&id);
                    false
                }
                _ => false,
            }
        };
        if news {
            self.fail_over_soon();
        }
    }

    /// What a hold kept waiting for sessions that none keeps it from now goes
    /// in, soon: as a hold ends, never only at the line's next look. The
    /// sessions' views say first what their logins are held for now.
    pub(super) fn held_words_go(&self) {
        self.tell_model_held(None);
        let kept: Vec<Uuid> = {
            let st = self.0.state.lock();
            st.held_waits.iter().copied().collect()
        };
        for id in kept {
            self.held_words_go_to(id);
        }
    }

    /// [`Self::held_words_go`], for session `id` alone. Told from wherever
    /// its model is heard, which may have no runtime. Never while it is to be
    /// moved, or started again where it is: typed in then, they would be lost
    /// as it stops. They go once that is done ([`Self::drive_switch`]).
    pub(super) fn held_words_go_to(&self, id: Uuid) {
        let kept = {
            let st = self.0.state.lock();
            let moving = st.switches.contains_key(&id) || st.switching.contains(&id);
            st.held_waits.contains(&id) && !moving
        };
        if kept
            && self.held_model_refuses(id, None).is_ok()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            self.line_pump_later(id);
        }
    }

    /// The logins with room for what `stuck` runs on, and whether Desk may
    /// move there by itself: the accounts, then the CLI's own sign-in, where
    /// it is on a plan (`own`) and known to be none of them.
    fn ways_on(
        st: &State,
        stuck: &Stuck,
        own: bool,
        now: DateTime<Utc>,
    ) -> Vec<(Option<Uuid>, ByItself)> {
        let by_itself = |to| Self::standing_of(st, to).by_itself(&stuck.hold.model, now);
        let own = own
            && stuck.from.is_some()
            && Self::own_is_none(st)
            && !Self::unchecked_now(st, None)
            && by_itself(None) != ByItself::No;
        Self::logins_with_room(st, stuck.from, |to| by_itself(to) != ByItself::No)
            .into_iter()
            .map(Some)
            .chain(own.then_some(None))
            .map(|to| (to, by_itself(to)))
            .collect()
    }

    /// Moves the sessions whose login is held for their model, where Desk may
    /// by itself, and tells the person of the rest. A login whose reading is
    /// too old to go by is checked first, at most once in as long as a reading
    /// stands, and only while Desk is in front of the person.
    pub(super) async fn leave_held_models(&self) {
        let mut tried = Vec::new();
        for _ in 0..MOVES_AT_MOST {
            if !self.auto_switch() {
                break;
            }
            match self.next_leave(&tried) {
                Some(Leave::Move { stuck, to }) => {
                    tried.push((stuck.from, stuck.hold.model.clone(), to));
                    self.move_for_model(stuck, to).await;
                }
                Some(Leave::Check(login)) => {
                    if let Err(e) = self.read_claude(login, Probing::Move).await {
                        tracing::warn!(?login, error = %e, "couldn't check whether a login's extra usage is off");
                    }
                }
                None => break,
            }
        }
        self.tell_held_models();
    }

    /// What the person is told of a hold by: a reset said anew is news.
    fn held_key(from: Option<Uuid>, hold: &ModelHold) -> String {
        let reset = match hold.said {
            true => hold.until.to_rfc3339(),
            false => String::new(),
        };
        format!("{}{reset}", Self::held_of(from, &hold.model))
    }

    /// How [`Self::held_key`] begins for every hold on `model` of login
    /// `from`.
    fn held_of(from: Option<Uuid>, model: &str) -> String {
        let from = from.map_or_else(|| "own".to_string(), |id| id.to_string());
        format!("{from}|{model}|")
    }

    /// Tells the person of the sessions that stay on a login held for their
    /// model: that they may move them, and what that may cost, or that no
    /// login has room. Of each session once for as long as the hold stands,
    /// and once more when a first message waits for it.
    fn tell_held_models(&self) {
        let now = Utc::now();
        let own = self.sign_ins().of(Engine::Claude).on_plan();
        let mut news = Vec::new();
        let kept = {
            let mut st = self.0.state.lock();
            let before = st.held_told.clone();
            let stand: BTreeSet<String> = Self::effective_standing(&st)
                .iter()
                .flat_map(|(from, s)| s.model_bars(now).map(move |h| Self::held_key(*from, h)))
                .collect();
            st.held_told.retain(|key, _| stand.contains(key));
            let mut all = Self::stuck_on_models(&st, now);
            all.extend(Self::waited_on_unknown(&st, now));
            for stuck in all {
                let ways = Self::ways_on(&st, &stuck, own, now);
                let kind = match ways.is_empty() {
                    true => "none",
                    false => "offer",
                };
                let key = Self::held_key(stuck.from, &stuck.hold);
                let told = |kind: &str| -> BTreeSet<Uuid> {
                    let told = st.held_told.get(&key).and_then(|t| t.get(kind));
                    told.cloned().unwrap_or_default()
                };
                let (told, told_waits) = (told(kind), told("waits"));
                let (seen, mut fresh): (Vec<Uuid>, Vec<Uuid>) = stuck
                    .sessions
                    .iter()
                    .copied()
                    .partition(|id| told.contains(id));
                // Of one that isn't running once it is, or with one that is.
                if !fresh.iter().any(|id| st.live.contains_key(id)) {
                    fresh.clear();
                }
                let waiting: Vec<Uuid> = stuck
                    .sessions
                    .iter()
                    .copied()
                    .filter(|id| Self::held_words_wait(&st, *id))
                    .collect();
                let first: Vec<Uuid> = waiting
                    .iter()
                    .copied()
                    .filter(|id| seen.contains(id) && !told_waits.contains(id))
                    .collect();
                if fresh.is_empty() && first.is_empty() {
                    continue;
                }
                let now_told = st.held_told.entry(key).or_default();
                now_told
                    .entry(kind.to_string())
                    .or_default()
                    .extend(fresh.iter().copied());
                now_told
                    .entry("waits".to_string())
                    .or_default()
                    .extend(waiting);
                let from = Self::login_called(&st, stuck.from);
                let way_out = Self::hold_way_out(&st, stuck.from, &from);
                let ways: Vec<(String, ByItself)> = ways
                    .into_iter()
                    .map(|(to, by_itself)| (Self::login_called(&st, to), by_itself))
                    .collect();
                for (sessions, waits) in [(fresh, false), (first, true)] {
                    if sessions.is_empty() {
                        continue;
                    }
                    let stuck = Stuck {
                        known: stuck.known,
                        waits,
                        from: stuck.from,
                        hold: stuck.hold.clone(),
                        sessions,
                    };
                    let text = (from.clone(), ways.clone(), way_out.clone());
                    news.push((stuck, text));
                }
            }
            (st.held_told != before).then(|| st.held_told.clone())
        };
        if let Some(told) = kept {
            self.keep_state(HELD_TOLD, serde_json::json!(told));
        }
        for (stuck, (from, ways, way_out)) in news {
            let text = self.held_text(&stuck, &from, &ways, &way_out);
            self.note(
                Event::new(Kind::LoginsFull, Party::desk(), None, text).detail(serde_json::json!({
                    "from": { "id": stuck.from, "name": from },
                    "sessions": stuck.sessions,
                    "model": stuck.hold.model,
                })),
            );
        }
    }

    /// How the person ends a hold on login `side`, called `name`, that is
    /// wrong, and what a turn may cost then. For an app that doesn't offer to
    /// sign in to a kept account again, what it does offer is said after.
    fn hold_way_out(st: &State, side: Option<Uuid>, name: &str) -> String {
        let again = |who: String| {
            format!(
                "type /login in one of these sessions and sign in as {who}. What waits then goes \
                 in, and if the hold was right it may be charged as extra usage"
            )
        };
        let how = match side {
            None => again("the same account".into()),
            Some(_) if Self::own_account(st) == side => again(format!("the account {name} is")),
            Some(_) => format!(
                "sign in to {name} again in Settings. What waits then goes in, and if the hold \
                 was right it may be charged as extra usage. If the app doesn't offer that, \
                 remove {name} there and add it again: its sessions then move to another login, \
                 where a turn may be charged as extra usage"
            ),
        };
        format!("If the hold is wrong, you can end it: {how}.")
    }

    /// What the person is told of `stuck` on login `from`, which may go to
    /// `ways`, and whose hold ends by `way_out`.
    fn held_text(
        &self,
        stuck: &Stuck,
        from: &str,
        ways: &[(String, ByItself)],
        way_out: &str,
    ) -> String {
        let model = family_name(&stuck.hold.model);
        let until = match stuck.hold.said {
            true => format!("until {}", when(stuck.hold.until, self.timezone())),
            false => "and no reset was said".into(),
        };
        let names = and_list(&self.labels(&stuck.sessions));
        let waiting = match stuck.waits || !stuck.known {
            true => ", with a message waiting",
            false => "",
        };
        let there = match stuck.known {
            true => format!("On {model} there{waiting}: {names}."),
            false => format!(
                "Desk doesn't know which model these run on, so it may be {model}{waiting}: \
                 {names}."
            ),
        };
        let held = "Messages from Desk, bosses and agents to these sessions wait until the hold \
                    ends. Your own words still go in, but a turn there may be charged as extra \
                    usage.";
        let stay = format!(
            "{} is at its limit for {model}, {until}. {there}",
            opening(from)
        );
        let named = |free: bool| -> Vec<String> {
            ways.iter()
                .filter(|(_, by_itself)| (*by_itself == ByItself::Moves) == free)
                .map(|(name, _)| name.clone())
                .collect()
        };
        let (free, charged) = (named(true), named(false));
        let mut offers = Vec::new();
        if !free.is_empty() {
            offers.push(format!(
                "You can move them to {}, where extra usage is off.",
                and_list(&free)
            ));
        }
        if !charged.is_empty() {
            offers.push(format!(
                "You can move them to {}, but a turn there may be charged as extra usage, so \
                 Desk doesn't by itself.",
                and_list(&charged)
            ));
        }
        if offers.is_empty() {
            offers.push(format!(
                "Desk knows of no other login with room for {model}."
            ));
        }
        format!(
            "{stay} {held} {} You can also pick another model in a session and type to it: once \
             it has replied on that one, what waits for it goes in. Desk never changes the model. \
             {way_out}",
            offers.join(" ")
        )
    }

    fn next_leave(&self, tried: &[(Option<Uuid>, String, Option<Uuid>)]) -> Option<Leave> {
        let now = Utc::now();
        let own = self.sign_ins().of(Engine::Claude).on_plan();
        let mut st = self.0.state.lock();
        let used = Self::plans_used(&Self::effective_standing(&st), now);
        let mut check = None;
        for stuck in Self::stuck_on_models(&st, now) {
            // While whose the CLI's own sign-in is isn't known, nothing is
            // moved off it.
            if stuck.from.is_none() && !Self::own_is_none(&st) {
                continue;
            }
            let ways = Self::ways_on(&st, &stuck, own, now);
            let open: Vec<Option<Uuid>> = ways
                .iter()
                .filter(|(to, by_itself)| {
                    *by_itself == ByItself::Moves
                        && !tried.iter().any(|(from, model, tried)| {
                            *from == stuck.from && *model == stuck.hold.model && tried == to
                        })
                })
                .map(|(to, _)| *to)
                .collect();
            if let Some(to) = accounts::with_headroom(&open, &used) {
                return Some(Leave::Move { stuck, to });
            }
            check = check.or_else(|| {
                ways.iter()
                    .map(|(to, _)| *to)
                    .find(|to| Self::extra_usage_due(&st, *to, now))
            });
        }
        let login = check?;
        st.extra_asked.insert(login, now);
        Some(Leave::Check(login))
    }

    /// Whether login `to` is to be asked again whether its extra usage is
    /// off, before a move there.
    fn extra_usage_due(st: &State, to: Option<Uuid>, now: DateTime<Utc>) -> bool {
        let lately =
            |at: DateTime<Utc>| at <= now && now - at <= workforce_common::usage::READ_EVERY;
        let standing = Self::standing_of(st, to);
        Self::attended_now(st, now)
            && standing.extra_usage(now) == ExtraUsage::Unknown
            && !standing.extra_usage.is_some_and(|read| lately(read.at))
            && !st.extra_asked.get(&to).is_some_and(|at| lately(*at))
            && Self::untaught(st, to).is_empty()
    }

    /// Moves `stuck` to `to`: idle ones now, working ones once their turn
    /// ends, when the rule is asked again ([`Self::bars_landing`]).
    async fn move_for_model(&self, stuck: Stuck, to: Option<Uuid>) {
        let tz = self.timezone();
        let model = family_name(&stuck.hold.model);
        let until = match stuck.hold.said {
            true => format!(" until {}", when(stuck.hold.until, tz)),
            false => String::new(),
        };
        let (from_name, to_name) = {
            let st = self.0.state.lock();
            (
                Self::login_called(&st, stuck.from),
                Self::login_called(&st, to),
            )
        };
        let because = format!("{from_name} is at its limit for {model}{until}");
        let note = format!(
            "Desk moved this session from {from_name} to {to_name} at {}, because {because}. \
             The conversation is the same; it runs on {to_name} from here.",
            when(Utc::now(), tz)
        );
        let by = By::desk(&format!(
            "{because}, so Desk moved its {model} sessions to {to_name}"
        ));
        let mut moved = Vec::new();
        for id in stuck.sessions {
            {
                let mut st = self.0.state.lock();
                // Asked of each as its turn comes: the person may have moved
                // it, or a report changed what is known, meanwhile.
                let goes = Self::moving_off(&st, Engine::Claude, stuck.from).contains(&id)
                    && !Self::persons_to_move(&st, id, to)
                    && Self::held_from(&st, id, Engine::Claude, to).is_none();
                if !goes {
                    continue;
                }
                st.older_moves.remove(&id);
                st.waiting_told.remove(&id);
                st.switches.insert(id, to);
                st.switch_by.insert(id, by.clone());
                st.switch_notes.insert(id, (to, note.clone()));
            }
            match self.drive_switch(id, Some(by.clone())).await {
                Ok(_) => moved.push(id),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "couldn't move a session off a login held for its model");
                }
            }
        }
        tracing::info!(from = %from_name, to = %to_name, %model, moved = moved.len(), "sessions moved off a login held for their model");
        if moved.is_empty() {
            return;
        }
        let text = format!(
            "{because}; I moved {} to {to_name}.",
            and_list(&self.labels(&moved))
        );
        self.note(
            Event::new(Kind::LoginMoved, Party::desk(), None, text).detail(serde_json::json!({
                "from": { "id": stuck.from, "name": from_name },
                "to": { "id": to, "name": to_name },
                "sessions": moved,
                "why": "limit",
            })),
        );
    }

    /// Sessions' names for one line.
    fn labels(&self, ids: &[Uuid]) -> Vec<String> {
        let labels: Vec<(Uuid, String)> = ids
            .iter()
            .filter_map(|id| self.view(*id).ok())
            .map(|v| (v.id, v.label().to_string()))
            .collect();
        told_apart(&labels)
    }
}
