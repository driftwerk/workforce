//! What a boss that runs as one conversation may do itself, at its level
//! and with the person's `[oversight.act]` switches and work style (DW-868
//! §5.3): the one place it is decided. Every answer is said in the tool's
//! result, so a lower level never reads as a silent drop.

use std::borrow::Cow;

use workforce_common::oversight::{switch, Act, Level, WorkStyle};

/// What the boss's call would do to something of the person's, with what
/// the table needs to know of it, read when the call was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acting {
    /// A message to a session or an agent.
    Send {
        to: Recipient,
        /// It answers a question the session asked.
        answer: bool,
        /// It goes into the session's running turn now.
        urgent: bool,
    },
    /// A new session; `from` hands a session's work to another engine.
    Start {
        from: bool,
    },
    Control(Control),
    /// A close of a session the person asked for in the words this turn
    /// was given: their own, done at every level as their own End is.
    PersonsClose,
    /// A session's permission request answered.
    Decide {
        allow: bool,
        /// Desk classes it read-only inside the session's folder.
        read_only: bool,
        /// Why Desk's own rules keep it the person's even at Act fully:
        /// what no boss allows, shipping outside the repositories they
        /// named, a merge whose checks aren't green.
        persons: Option<String>,
    },
    Ticket(Ticket),
    /// A Desk plan proposed, kept current or finished. Its own rules weigh
    /// it at every level but Watch: a plan is a draft the person approves,
    /// and what changes its scope waits for them.
    Plan,
    MakeFolder,
    /// A command on one of the person's machines.
    MachineRun,
    /// One of the person's preferences or directives, changed.
    Preference,
    /// The person's update settings, changed: on their own word in the
    /// turn (`theirs`), or not.
    Updates {
        theirs: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recipient {
    /// A session started in Desk.
    Session,
    /// A session the person started in another terminal.
    Terminal,
    Agent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Stop, close or release, of a session it runs (`charge`) or not.
    End {
        charge: bool,
    },
    Interrupt,
    /// Resume, restart, or move to another login.
    Restart,
    /// A permission mode; `asks`: one that still asks before it acts.
    SetMode {
        asks: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ticket {
    /// Its words, a comment, a link, a new ticket or board: on Desk's own
    /// boards.
    Write,
    /// Moved to a column, or handed to someone.
    HandOut,
    Delete,
}

/// The table's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allowed {
    Run,
    /// A card for the person; why it is theirs.
    Suggest(Cow<'static, str>),
    /// Neither done nor suggested; why.
    Refuse(Cow<'static, str>),
}

pub const WATCH_ONLY: &str = "At Watch I only look: nothing was done or suggested. Tell the person what you'd do, with crew.tell_person if it matters to them.";
const SUGGESTING: &str = "at Suggest you suggest and the person decides";
const PREFERENCE: &str =
    "the person's preferences and directives are theirs to change: they accept it with one click";
const NOT_YOURS: &str =
    "it isn't a session you run, so ending it or letting it go is the person's call";
const HAND_OFF: &str =
    "continuing a session in another engine sends its brief to that engine's vendor: the person's call";
const HAND_OFF_OFF: &str = "The person hasn't let you suggest continuing a session in another engine: nothing was done or suggested. Tell them what you'd suggest instead.";
const LESS_ASKING: &str = "Only at Act fully may a session run in a mode that asks for less: nothing was done or suggested. Tell the person what you'd want instead.";
const DELETE: &str = "deleting a ticket can't be undone: the person's call below Act fully";
const REQUEST_PERSONS: &str = "Not done: at Act only requests that just read inside the session's folder are yours to answer; this one is the person's, and it waits for them.";

/// What `level`, the `act` switches and the work `style` let the boss do
/// with `acting`.
pub fn allowed(level: Level, act: &Act, style: WorkStyle, acting: &Acting) -> Allowed {
    if *acting == Acting::MachineRun && style == WorkStyle::SessionsOnly {
        return Allowed::Refuse(Cow::Borrowed(SESSIONS_ONLY));
    }
    match acting {
        Acting::Preference | Acting::Updates { theirs: false } => {
            return Allowed::Suggest(Cow::Borrowed(PREFERENCE))
        }
        Acting::Updates { theirs: true } | Acting::PersonsClose => return Allowed::Run,
        Acting::Plan if level != Level::Watch => return Allowed::Run,
        _ => {}
    }
    match level {
        Level::Watch => Allowed::Refuse(Cow::Borrowed(WATCH_ONLY)),
        Level::Suggest => match acting {
            Acting::Start { from: true } if !act.hand_off => {
                Allowed::Refuse(Cow::Borrowed(HAND_OFF_OFF))
            }
            _ => Allowed::Suggest(Cow::Borrowed(SUGGESTING)),
        },
        Level::Act => at_act(act, acting),
        Level::Full => at_full(acting),
    }
}

/// Said when the person's work style keeps commands to sessions.
pub const SESSIONS_ONLY: &str = "Your “How it works” setting is Only in sessions: commands run in a session the person can watch, never by you, at every level. Start one with crew.start, or tell a session to run it with crew.send.";

fn at_full(acting: &Acting) -> Allowed {
    match acting {
        Acting::Decide {
            allow: true,
            persons: Some(why),
            ..
        } => Allowed::Refuse(Cow::Owned(format!(
            "Not done: {}. That stays the person's at every level, and it waits for them.",
            why.trim_end_matches('.')
        ))),
        _ => Allowed::Run,
    }
}

fn at_act(act: &Act, acting: &Acting) -> Allowed {
    let by = |on: bool, label: &'static str| match on {
        true => Allowed::Run,
        false => Allowed::Suggest(Cow::Owned(switch::off(label))),
    };
    match *acting {
        Acting::Send { to, answer, urgent } => {
            let sent = match (to, answer) {
                (Recipient::Agent, _) => by(act.message_agents, switch::MESSAGE_AGENTS),
                (_, true) => by(act.answer_sessions, switch::ANSWER_SESSIONS),
                (Recipient::Terminal, false) if act.nudge => by(
                    act.message_terminal_sessions,
                    switch::MESSAGE_TERMINAL_SESSIONS,
                ),
                (_, false) => by(act.nudge, switch::NUDGE),
            };
            match (sent, urgent) {
                (Allowed::Run, true) => by(act.interrupt, switch::INTERRUPT),
                (sent, _) => sent,
            }
        }
        Acting::Start { from: false } => by(act.hand_out_work, switch::HAND_OUT_WORK),
        Acting::Start { from: true } if act.hand_off => Allowed::Suggest(Cow::Borrowed(HAND_OFF)),
        Acting::Start { from: true } => Allowed::Refuse(Cow::Borrowed(HAND_OFF_OFF)),
        Acting::Control(Control::End { charge: true }) | Acting::PersonsClose => Allowed::Run,
        Acting::Control(Control::End { charge: false }) => {
            Allowed::Suggest(Cow::Borrowed(NOT_YOURS))
        }
        Acting::Control(Control::Interrupt) => by(act.interrupt, switch::INTERRUPT),
        Acting::Control(Control::Restart) => by(act.resume_restart, switch::RESUME_RESTART),
        Acting::Control(Control::SetMode { asks: false }) => {
            Allowed::Refuse(Cow::Borrowed(LESS_ASKING))
        }
        Acting::Control(Control::SetMode { asks: true }) => by(act.set_mode, switch::SET_MODE),
        Acting::Decide {
            read_only: true, ..
        } => by(act.read_only_approvals, switch::READ_ONLY_APPROVALS),
        Acting::Decide { .. } => Allowed::Refuse(Cow::Borrowed(REQUEST_PERSONS)),
        Acting::Ticket(Ticket::Write) | Acting::Plan => Allowed::Run,
        Acting::Ticket(Ticket::HandOut) | Acting::MakeFolder | Acting::MachineRun => {
            by(act.hand_out_work, switch::HAND_OUT_WORK)
        }
        Acting::Ticket(Ticket::Delete) => Allowed::Suggest(Cow::Borrowed(DELETE)),
        Acting::Preference | Acting::Updates { .. } => Allowed::Suggest(Cow::Borrowed(PREFERENCE)),
    }
}

#[cfg(test)]
mod tests;
