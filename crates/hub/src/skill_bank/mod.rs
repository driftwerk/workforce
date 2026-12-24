//! A skill the person owns reading their bank, once they allowed it on its
//! card in their own Desk and ticked the accounts it may read (DW-1084).
//!
//! - Only a skill of their own that nobody else reaches stands to hold such
//!   a grant ([`standing`]); it is checked when the grant is made and on
//!   every read, so a skill shared, published, given away or installed from
//!   elsewhere since reads nothing, and its grant goes.
//! - Grants live in Postgres, one per person and skill, read on every call
//!   with no cache, so a revoke holds at once on every replica.
//! - Every read is checked by [`SkillBank::authorize`] and audited with metadata alone:
//!   who, which skill, which account, when.

#[cfg(feature = "postgres")]
pub mod routes;
pub mod store;

use std::sync::{Arc, OnceLock};

use workforce_core::access::Visibility;
use workforce_skills::adapters::bank::scope::{AccountRef, Granted};
use workforce_wasm_runtime::{InstalledWasmSkill, SkillManifest, WasmSkillStore};

pub use store::{BankGrants, Grant, MemoryBankGrants, TickedAccount};

/// What the hub's link says when it keeps skills' bank grants, so Desk
/// shows them under Settings → Connections → Bank.
pub const FEATURE: &str = "desk.bank_skills";

/// What a skill that reads the bank says when this hub keeps no grants.
pub const NO_STORE: &str = "This hub keeps no bank grants: it needs Postgres.";

/// Where a skill whose bank grant someone holds is refused a wider reach.
const HOLDS_A_GRANT: &str = "This helper can read your bank. Sharing it, publishing it or giving it away ends that, so nothing changed: revoke its bank access in Settings → Connections → Bank first, then try again.";

/// Why a skill can't hold a person's bank grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unfit {
    /// It isn't theirs.
    NotTheirs,
    /// Someone else can use it: it is shared, or visible beyond them.
    Reaches,
    /// Its owner changed after it was installed.
    Transferred,
    /// It came from a catalog, a repository or someone's export.
    FromElsewhere,
}

impl Unfit {
    pub fn words(self, skill: &str) -> String {
        match self {
            Self::NotTheirs => {
                format!("Only a helper of the person's own reads their bank, and `{skill}` isn't theirs.")
            }
            Self::Reaches => format!(
                "`{skill}` is shared or published, and a helper others can use never reads the person's bank."
            ),
            Self::Transferred => format!(
                "`{skill}` was given to the person by someone else, so it never reads their bank."
            ),
            Self::FromElsewhere => format!(
                "`{skill}` was installed from a catalog, a repository or someone's export, so it never reads the person's bank: only a helper made here does."
            ),
        }
    }
}

/// Sources a skill made elsewhere is installed from.
const ELSEWHERE: &[&str] = &["github:", "catalog:", "import:"];

/// Whether `skill` may hold `person`'s bank grant: theirs alone, never
/// given to them, and made here.
pub fn standing(skill: &InstalledWasmSkill, person: &str) -> Result<(), Unfit> {
    if skill.owner.as_deref() != Some(person) {
        return Err(Unfit::NotTheirs);
    }
    if skill.visibility != Visibility::Private || !skill.shares.is_empty() {
        return Err(Unfit::Reaches);
    }
    if skill.transferred {
        return Err(Unfit::Transferred);
    }
    match ELSEWHERE.iter().any(|from| skill.source.starts_with(from)) {
        true => Err(Unfit::FromElsewhere),
        false => Ok(()),
    }
}

/// Whether `manifest` declares one of a private connector's tools.
pub fn reads_bank(manifest: &SkillManifest) -> bool {
    manifest
        .permissions
        .iter()
        .any(|p| workforce_common::connector_binding::is_personal(&p.tool))
}

static INSTALLED: OnceLock<Arc<dyn BankGrants>> = OnceLock::new();

/// The hub's bank grants, once [`install`] opened them.
pub fn installed() -> Option<Arc<dyn BankGrants>> {
    INSTALLED.get().cloned()
}

/// Opens the bank grants once when the hub has Postgres.
#[cfg(feature = "postgres")]
pub async fn install(config: &workforce_common::settings::WorkforceConfig) {
    static OPENED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    OPENED
        .get_or_init(|| async {
            let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) else {
                return;
            };
            match store::PgBankGrants::new(pg).await {
                Ok(grants) => {
                    let _ = INSTALLED.set(Arc::new(grants));
                }
                Err(e) => tracing::warn!(
                    error = %format!("{e:#}"),
                    "skills' bank grants unavailable; no skill reads a person's bank"
                ),
            }
        })
        .await;
}

/// What a skill's bank read is checked against: the grants kept, and the
/// skills installed.
#[derive(Clone)]
pub struct SkillBank {
    pub grants: Option<Arc<dyn BankGrants>>,
    pub skills: Option<Arc<WasmSkillStore>>,
}

impl SkillBank {
    /// The hub's own.
    pub fn hub() -> Self {
        Self {
            grants: installed(),
            skills: crate::wasm_skill_tools::global_skill_store(),
        }
    }

    /// The ticked accounts `skill` may read for `person` in the run in hand,
    /// or why it may read none, in words the agent acts on. An installed
    /// skill that no longer stands to hold the grant loses it.
    pub async fn authorize(
        &self,
        skill: &str,
        person: Option<&str>,
    ) -> Result<Arc<Granted>, String> {
        let person = person.filter(|p| !p.is_empty()).ok_or(
            "A skill reads the bank only for the person it runs for, and nobody is named.",
        )?;
        if let Some(why) = crate::personal_access::skill_refusal(skill) {
            return Err(why.to_string());
        }
        let grants = self.grants.as_deref().ok_or(NO_STORE)?;
        let installed = self
            .skills
            .as_ref()
            .and_then(|s| s.get_installed(skill))
            .ok_or_else(|| format!("No skill named `{skill}` is installed."))?;
        if let Err(unfit) = standing(&installed, person) {
            if grants.revoke(person, skill).await.unwrap_or(false) {
                tracing::info!(
                    target: "sentinel.audit",
                    skill = %skill, person = %person, unfit = ?unfit,
                    "a skill's bank grant dropped: the skill no longer stands to hold it"
                );
            }
            return Err(unfit.words(skill));
        }
        let ask = || {
            format!(
                "The person hasn't let `{skill}` read their bank. Call wasm_skill.ask_grant with \
                 {{\"skill\": \"{skill}\"}}: they allow it, and tick its accounts, on its card in Desk."
            )
        };
        let held = grants
            .held(person, skill)
            .await
            .map_err(|e| {
                tracing::warn!(error = %format!("{e:#}"), skill = %skill, "reading a skill's bank grant failed");
                "The skill's bank grant couldn't be read. Try again shortly.".to_string()
            })?
            .ok_or_else(ask)?;
        if installed.grant_fingerprint().ok().as_deref() != Some(held.build.as_str()) {
            return Err(format!(
                "`{skill}` changed since the person let it read their bank. {}",
                ask()
            ));
        }
        Ok(Arc::new(Granted::new(
            held.accounts.iter().map(TickedAccount::account),
        )))
    }

    /// Notes each account `granted` read for `person` through `skill`'s
    /// call of `tool`: an audit line and a row, naming the account and
    /// nothing it said.
    pub async fn audit_reads(&self, person: &str, skill: &str, tool: &str, granted: &Granted) {
        for read in granted.read() {
            tracing::info!(
                target: "sentinel.audit",
                skill = %skill, person = %person, tool = %tool,
                connection = %read.connection, account = %read.account,
                "a skill read the person's bank"
            );
            if let Some(grants) = self.grants.as_deref() {
                if let Err(e) = grants.note_read(person, skill, &read, tool).await {
                    tracing::warn!(error = %format!("{e:#}"), skill = %skill, "noting a skill's bank read failed");
                }
            }
        }
    }
}

/// Whether `person` holds a bank grant for `skill` as it is installed now,
/// its build `build`.
pub async fn held_now(person: &str, skill: &str, build: &str) -> bool {
    match installed() {
        Some(grants) => grants
            .held(person, skill)
            .await
            .ok()
            .flatten()
            .is_some_and(|held| held.build == build),
        None => false,
    }
}

/// Checks a change that would let others reach `skill`, by `actor`: refused
/// while the actor holds its bank grant, so they are asked first; anyone
/// else's grant on it goes, as the skill won't stand to hold it after.
pub async fn reach_change(skill: &str, actor: &str) -> Result<(), String> {
    match installed() {
        Some(grants) => reach_change_in(grants.as_ref(), skill, actor).await,
        None => Ok(()),
    }
}

/// [`reach_change`], for a caller that can't await it.
pub fn reach_change_blocking(skill: &str, actor: &str) -> Result<(), String> {
    match installed() {
        Some(grants) => tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(reach_change_in(
                grants.as_ref(),
                skill,
                actor,
            ))
        }),
        None => Ok(()),
    }
}

/// [`reach_change`] against `grants`.
pub(crate) async fn reach_change_in(
    grants: &dyn BankGrants,
    skill: &str,
    actor: &str,
) -> Result<(), String> {
    let unread = |e: eyre::Report| {
        tracing::warn!(error = %format!("{e:#}"), skill = %skill, "reading a skill's bank grants failed");
        "Whether this helper can read someone's bank couldn't be checked, so nothing changed. Try again shortly.".to_string()
    };
    let holders = grants.holders(skill).await.map_err(unread)?;
    if holders.iter().any(|h| h == actor) {
        return Err(HOLDS_A_GRANT.to_string());
    }
    if !holders.is_empty() {
        let dropped = grants.forget_skill(skill).await.map_err(unread)?;
        tracing::info!(
            target: "sentinel.audit",
            skill = %skill, actor = %actor, dropped,
            "a skill's bank grants dropped: someone else widened who reaches it"
        );
    }
    Ok(())
}

/// Drops every bank grant on `skill`, as it is uninstalled.
pub async fn forget_skill(skill: &str) {
    if let Some(grants) = installed() {
        match grants.forget_skill(skill).await {
            Ok(0) => {}
            Ok(dropped) => tracing::info!(
                target: "sentinel.audit",
                skill = %skill, dropped,
                "a skill's bank grants dropped: it was uninstalled"
            ),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), skill = %skill, "dropping an uninstalled skill's bank grants failed")
            }
        }
    }
}

impl TickedAccount {
    fn account(&self) -> AccountRef {
        AccountRef::new(&self.connection, &self.account)
    }
}

#[cfg(test)]
mod tests;
