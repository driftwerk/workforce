//! The notices this engine's sessions make for a boss on another hub that
//! runs as one conversation there (DW-868 §9.3, H11): kept in its link's
//! outbox ([`workforce_desk::boss_outbox`]) in the transaction of the change
//! they report, and sent up the uplink ([`crate::desk_uplink`]) until that
//! hub acks them.
//!
//! A link's boss hears only of its grant's own sessions, while the grant
//! serves it, and only what the grant's Sees shows: at Status, what
//! happened and to which session, never a session's words nor the
//! person's. Every secret is hidden whole and the text capped before it is
//! kept, so nothing past that leaves this engine.

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_desk::boss_notice::{Happened, Noticed, SessionChange};
use workforce_desk::boss_outbox::{Outgoing, Owed, CARD};
use workforce_desk::crew::ItemQuestion;
use workforce_desk::grant::{Grant, Sees};
use workforce_desk::line::LineMessage;
use workforce_desk::model::{PendingApproval, SessionView};
use workforce_desk::sees::{self, Part};

use super::{
    about_session, charge_draft, line_draft, session_about, session_drafts, ticket, unpassed,
    Draft, LineStanding, Standing, Telling,
};
use crate::boss::store::NoticeKind;
use crate::desk_crew::served::request_line;
use crate::desk_crew::CrewHub;
use crate::redact::hide_secrets;

/// The most characters a notice sent up holds.
pub const NOTICE_MAX: usize = 32_000;

/// A link whose boss's hub takes notices, and the grant that serves its
/// boss here now.
pub(crate) struct Linked {
    link: Uuid,
    /// Its boss, as Desk's rows name it (`<hub>/<agent>`).
    party: String,
    grant: Grant,
    /// Its boss's hub puts the cards its boss makes here before the person.
    cards: bool,
}

/// The links this engine holds whose boss's hub takes notices for them,
/// each while its group's grant serves its boss.
pub(super) fn linked(crew: &CrewHub) -> Vec<Linked> {
    let Some(vault) = crew.vault() else {
        return Vec::new();
    };
    crate::desk_uplink::noticing(vault, Utc::now())
        .iter()
        .filter_map(|l| {
            let boss = l.boss();
            crew.serving(&l.group, &boss).map(|grant| Linked {
                link: l.link_id,
                party: boss.party_id(),
                grant,
                cards: l.cards,
            })
        })
        .collect()
}

impl Linked {
    pub(crate) fn id(&self) -> Uuid {
        self.link
    }

    /// Whether its boss's hub puts the cards its boss makes here before the
    /// person.
    pub(crate) fn takes_cards(&self) -> bool {
        self.cards
    }
}

/// The link `link`, while its boss's hub takes notices for it and its
/// group's grant serves that boss here.
pub(crate) fn link(crew: &CrewHub, link: Uuid) -> Option<Linked> {
    linked(crew).into_iter().find(|l| l.link == link)
}

/// The card `id` the boss of `l` made for the person here at `at`, as it
/// goes up for its hub to put before them, saying `text`.
pub(crate) fn card(l: &Linked, id: &str, text: &str, at: DateTime<Utc>) -> Outgoing {
    let kept = format!("{CARD}:{id}");
    hidden(Outgoing {
        link: l.link,
        kind: CARD.into(),
        about: Some(kept.clone()),
        dedupe: kept,
        text: text.to_string(),
        sees: l.grant.sees,
        at,
    })
}

/// The person's doing elsewhere, `text`, for the boss of `l`: kept once by
/// `dedupe`.
pub(crate) fn person_elsewhere(
    l: &Linked,
    about: Option<String>,
    dedupe: String,
    text: String,
) -> Outgoing {
    leaving(
        l.link,
        l.grant.sees,
        Draft {
            kind: NoticeKind::PersonElsewhere,
            about,
            dedupe,
            text,
            at: Utc::now(),
            digest: None,
        },
    )
}

/// What `noticed` tells the boss of `l`, as it is kept to send up.
pub(super) async fn outgoing(crew: &CrewHub, noticed: Noticed<'_>, l: &Linked) -> Vec<Outgoing> {
    drafts(crew, noticed, l)
        .await
        .into_iter()
        .map(|d| leaving(l.link, l.grant.sees, d))
        .collect()
}

async fn drafts(crew: &CrewHub, noticed: Noticed<'_>, l: &Linked) -> Vec<Draft> {
    match noticed {
        Noticed::Session(change) => {
            let change = hidden_change(change);
            session_drafts(
                &change,
                &standing(crew, &change, l).await,
                crew.desk().timezone(),
                Telling::Quoted,
            )
        }
        Noticed::Line(m) => {
            let m = hidden_line(m);
            line_draft(&m, &l.party, &line_standing(crew, &m, l).await)
                .into_iter()
                .collect()
        }
        Noticed::Charge(c) => crew
            .desk()
            .view(c.session)
            .ok()
            .filter(|v| crew.in_served(&l.grant, v.id, group_of(v)))
            .and_then(|v| charge_draft(c, &l.party, v.label()))
            .into_iter()
            .collect(),
    }
}

/// `change` with every secret in its words hidden whole, before any of
/// them is cut to fit.
fn hidden_change(change: &SessionChange) -> SessionChange {
    let hide = |t: &Option<String>| t.as_deref().map(hide_secrets);
    let happened = change
        .happened
        .iter()
        .map(|h| match h {
            Happened::Asked(q) => Happened::Asked(ItemQuestion {
                text: hide_secrets(&q.text),
                options: q
                    .options
                    .as_ref()
                    .map(|o| o.iter().map(|o| hide_secrets(o)).collect()),
            }),
            Happened::Stopped(why) => Happened::Stopped(hide_secrets(why)),
            Happened::PersonSaid(said) => Happened::PersonSaid(hide_secrets(said)),
            other => other.clone(),
        })
        .collect();
    let mut session = change.session.clone();
    (session.last_reply, session.failed) = (hide(&session.last_reply), hide(&session.failed));
    SessionChange {
        session,
        happened,
        reply: hide(&change.reply),
    }
}

/// `m` with every secret in its words hidden whole, before any of them is
/// cut to fit.
fn hidden_line(m: &LineMessage) -> LineMessage {
    let hide = |t: &Option<String>| t.as_deref().map(hide_secrets);
    LineMessage {
        text: hide_secrets(&m.text),
        details: hide(&m.details),
        chose: hide(&m.chose),
        ..m.clone()
    }
}

fn group_of(view: &SessionView) -> Option<&str> {
    view.group.as_ref().map(|g| g.id.as_str())
}

/// Whether the boss of `l` sees its sessions' status alone.
fn status_only(l: &Linked) -> bool {
    !sees::shows(l.grant.sees, Part::Words)
}

/// Where the boss of `l` stands toward `change`'s session: it hears of one
/// of its grant's sessions that no other boss runs and the person didn't
/// take back.
async fn standing(crew: &CrewHub, change: &SessionChange, l: &Linked) -> Standing {
    let view = &change.session;
    if !crew.in_served(&l.grant, view.id, group_of(view)) {
        return Standing::default();
    }
    let charge = crew.desk().charge_of(view.id);
    let oversees = match &charge {
        Some(c) if c.live() => c.boss == l.party,
        Some(c) => !c.taken_back(),
        None => true,
    };
    if !oversees {
        return Standing::default();
    }
    Standing {
        oversees,
        runs: charge.is_some_and(|c| c.live() && c.boss == l.party),
        persons: crew.person_has_questions(view, &l.party),
        ticket: ticket(crew, change).await,
        status_only: status_only(l),
        unpassed: unpassed(crew, change).await,
    }
}

/// Where a line message stands toward the boss of `l`: seen when a
/// session of its grant sent or got it. What a phone that may not run things
/// said isn't shown it: its own hub can't hold it to what that phone may do.
async fn line_standing(crew: &CrewHub, m: &LineMessage, l: &Linked) -> LineStanding {
    let kept_back = match m.via {
        Some(phone) => crew.phone_runs(phone).await != Ok(true),
        None => false,
    };
    let ours = |s: Option<Uuid>| s.is_some_and(|s| crew.in_served(&l.grant, s, m.group.as_deref()));
    LineStanding {
        seen: ours(m.from_session()) || ours(m.to_session()),
        runs_recipient: m.to_session().is_some_and(|s| crew.runs(s, &l.party)),
        persons: m
            .from_session()
            .and_then(|s| crew.desk().view(s).ok())
            .is_some_and(|v| crew.person_has_questions(&v, &l.party)),
        status_only: kept_back || status_only(l),
    }
}

/// Whether the boss `boss` of `group` elsewhere is shown the words of `m`.
#[cfg(test)]
pub(crate) async fn shows_words(
    crew: &CrewHub,
    group: &str,
    boss: &workforce_desk::grant::BossRef,
    m: &LineMessage,
) -> bool {
    let l = Linked {
        link: Uuid::nil(),
        party: boss.party_id(),
        grant: crew.serving(group, boss).unwrap(),
        cards: false,
    };
    !line_standing(crew, m, &l).await.status_only
}

/// The notice for the boss of `link`, served by `g`, that `view` waits on
/// its request `p`: its words only where Sees shows its question.
pub(crate) fn request(link: Uuid, g: &Grant, view: &SessionView, p: &PendingApproval) -> Outgoing {
    leaving(
        link,
        g.sees,
        Draft {
            kind: NoticeKind::Request,
            about: Some(about_session(view.id)),
            dedupe: format!("request:{}", p.id),
            text: request_line(g, view, p),
            at: p.since,
            digest: None,
        },
    )
}

/// Whether `o`, kept for the boss `g` serves, may still go to it: `g`
/// shows all it was written under, and the session it is about is still
/// one of `g`'s.
pub(crate) fn still_ours(crew: &CrewHub, g: &Grant, o: &Owed) -> bool {
    let session = o.about.as_deref().and_then(session_about).map(|id| {
        id.parse()
            .ok()
            .and_then(|id| crew.desk().view(id).ok())
            .is_some_and(|v| crew.in_served(g, v.id, group_of(&v)))
    });
    sees::still_shown(o.sees, g.sees) && session.unwrap_or(true)
}

/// `d`, for the boss of `link` under `sees`, as it may leave this engine
/// ([`hidden`]).
fn leaving(link: Uuid, sees: Sees, d: Draft) -> Outgoing {
    hidden(Outgoing {
        link,
        kind: d.kind.as_str().into(),
        about: d.about,
        dedupe: d.dedupe,
        text: d.text,
        sees,
        at: d.at,
    })
}

/// `o` as it may leave this engine: every secret hidden whole, at most
/// [`NOTICE_MAX`] characters.
fn hidden(o: Outgoing) -> Outgoing {
    Outgoing {
        text: sees::capped(&hide_secrets(&o.text), NOTICE_MAX),
        ..o
    }
}

#[cfg(test)]
mod tests;
