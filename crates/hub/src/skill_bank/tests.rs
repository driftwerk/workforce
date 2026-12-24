use std::sync::Arc;

use workforce_agent::runner::with_desk;
use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
use workforce_core::access::{AccessWrite, Grant as Share, GrantLevel, OwnerWrite};
use workforce_wasm_runtime::SkillOwnership;

use super::*;

fn installed(owner: Option<&str>, source: &str) -> InstalledWasmSkill {
    InstalledWasmSkill {
        source: source.into(),
        ..crate::skill_consent::tests::installed_fixture("expenses", owner)
    }
}

#[test]
fn only_a_skill_of_the_persons_own_made_here_and_theirs_alone_stands() {
    let own = installed(Some("alice"), "test");
    assert_eq!(standing(&own, "alice"), Ok(()));
    assert_eq!(standing(&own, "bob"), Err(Unfit::NotTheirs));
    assert_eq!(
        standing(&installed(None, "test"), "alice"),
        Err(Unfit::NotTheirs)
    );
    for visibility in [Visibility::Team, Visibility::Global] {
        let published = InstalledWasmSkill {
            visibility,
            ..own.clone()
        };
        assert_eq!(standing(&published, "alice"), Err(Unfit::Reaches));
    }
    let shared = InstalledWasmSkill {
        shares: vec![Share::user("bob", GrantLevel::Run)],
        ..own.clone()
    };
    assert_eq!(standing(&shared, "alice"), Err(Unfit::Reaches));
    let given = InstalledWasmSkill {
        transferred: true,
        ..own.clone()
    };
    assert_eq!(standing(&given, "alice"), Err(Unfit::Transferred));
    for source in [
        "github:acme/skills@abc",
        "catalog:acme:acme/skills@abc#x",
        "import:art-1",
    ] {
        assert_eq!(
            standing(&installed(Some("alice"), source), "alice"),
            Err(Unfit::FromElsewhere),
            "{source}"
        );
    }
}

fn ticked(account: &str) -> TickedAccount {
    TickedAccount {
        connection: "natwest".into(),
        account: account.into(),
        label: format!("Current •••• {account}"),
    }
}

fn in_dm() -> Option<DeskScope> {
    Some(DeskScope {
        target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
        owner: "alice".into(),
        attended: true,
        relayed: false,
        relayed_by: None,
    })
}

/// Alice's own skill `expenses`, with her grant for `accounts` when any.
async fn bank_of(accounts: &[&str]) -> (tempfile::TempDir, SkillBank, Arc<MemoryBankGrants>) {
    let (dir, skills) = crate::skill_access::testing::store_with(&[(
        "expenses",
        SkillOwnership::owned("alice", Visibility::Private),
        Vec::new(),
    )]);
    let grants = Arc::new(MemoryBankGrants::default());
    if !accounts.is_empty() {
        let build = skills
            .get_installed("expenses")
            .unwrap()
            .grant_fingerprint()
            .unwrap();
        let ticked: Vec<_> = accounts.iter().map(|a| ticked(a)).collect();
        grants
            .grant("alice", "expenses", &build, &ticked)
            .await
            .unwrap();
    }
    let bank = SkillBank {
        grants: Some(Arc::clone(&grants) as Arc<dyn BankGrants>),
        skills: Some(skills),
    };
    (dir, bank, grants)
}

#[tokio::test]
async fn a_granted_skill_reads_the_ticked_accounts_where_its_person_is() {
    let (_dir, bank, _) = bank_of(&["1", "2"]).await;
    let granted = with_desk(in_dm(), bank.authorize("expenses", Some("alice")))
        .await
        .unwrap();
    assert!(granted.keeps("natwest", "1") && granted.keeps("natwest", "2"));
    assert!(!granted.keeps("natwest", "3"));
    assert!(
        bank.authorize("expenses", Some("alice")).await.is_err(),
        "never off Desk"
    );
    for nobody in [None, Some("")] {
        assert!(with_desk(in_dm(), bank.authorize("expenses", nobody))
            .await
            .unwrap_err()
            .contains("nobody is named"));
    }
    let missing = with_desk(in_dm(), bank.authorize("other", Some("alice"))).await;
    assert!(missing.unwrap_err().contains("No skill named `other`"));
    let no_store = SkillBank {
        grants: None,
        ..bank.clone()
    };
    assert_eq!(
        with_desk(in_dm(), no_store.authorize("expenses", Some("alice")))
            .await
            .unwrap_err(),
        NO_STORE
    );
}

#[tokio::test]
async fn no_grant_or_a_changed_skill_asks_again() {
    let (_dir, bank, grants) = bank_of(&[]).await;
    let refused = with_desk(in_dm(), bank.authorize("expenses", Some("alice"))).await;
    assert!(refused.unwrap_err().contains("wasm_skill.ask_grant"));
    grants
        .grant("alice", "expenses", "an older build", &[ticked("1")])
        .await
        .unwrap();
    let stale = with_desk(in_dm(), bank.authorize("expenses", Some("alice"))).await;
    let said = stale.unwrap_err();
    assert!(said.contains("changed since"), "{said}");
    assert!(said.contains("wasm_skill.ask_grant"), "{said}");
}

/// A rebuild that changes only the skill's code, its consent contract the
/// same, reads nothing under the grant the build before it was given.
#[tokio::test]
async fn a_grant_is_of_one_build_alone() {
    let (_dir, bank, _) = bank_of(&["1"]).await;
    assert!(
        with_desk(in_dm(), bank.authorize("expenses", Some("alice")))
            .await
            .is_ok()
    );
    let skills = bank.skills.as_ref().unwrap();
    let before = skills.get_installed("expenses").unwrap();
    let rebuilt = skills
        .install_prebuilt(
            before.manifest.clone(),
            b"other bytes",
            None,
            "test".into(),
            Default::default(),
            SkillOwnership::owned("alice", Visibility::Private),
        )
        .unwrap();
    assert_eq!(
        rebuilt.contract_fingerprint(),
        before.contract_fingerprint()
    );
    let said = with_desk(in_dm(), bank.authorize("expenses", Some("alice")))
        .await
        .unwrap_err();
    assert!(said.contains("changed since"), "{said}");
}

#[tokio::test]
async fn a_skill_that_no_longer_stands_loses_its_grant() {
    let (_dir, bank, grants) = bank_of(&["1"]).await;
    bank.skills
        .as_ref()
        .unwrap()
        .set_access(
            "expenses",
            AccessWrite::kept(
                Visibility::Private,
                vec![Share::user("bob", GrantLevel::Run)],
            ),
        )
        .unwrap();
    let refused = with_desk(in_dm(), bank.authorize("expenses", Some("alice"))).await;
    assert_eq!(refused.unwrap_err(), Unfit::Reaches.words("expenses"));
    assert_eq!(grants.held("alice", "expenses").await.unwrap(), None);

    let (_dir, bank, grants) = bank_of(&["1"]).await;
    bank.skills
        .as_ref()
        .unwrap()
        .set_access(
            "expenses",
            AccessWrite {
                owner: OwnerWrite::To("bob".into()),
                visibility: Visibility::Private,
                grants: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        with_desk(in_dm(), bank.authorize("expenses", Some("alice")))
            .await
            .is_err()
    );
    assert_eq!(grants.held("alice", "expenses").await.unwrap(), None);
}

#[tokio::test]
async fn each_read_is_noted_with_its_account_alone() {
    let (_dir, bank, grants) = bank_of(&["1"]).await;
    let granted = Granted::new([AccountRef::new("natwest", "1")]);
    granted.reading("natwest", "1").unwrap();
    bank.audit_reads("alice", "expenses", "bank.transactions", &granted)
        .await;
    assert!(grants
        .held("alice", "expenses")
        .await
        .unwrap()
        .unwrap()
        .last_read_at
        .is_some());
}

#[tokio::test]
async fn widening_a_skill_asks_its_grant_holder_first_and_drops_anyone_elses() {
    let grants = MemoryBankGrants::default();
    assert_eq!(reach_change_in(&grants, "expenses", "alice").await, Ok(()));
    grants
        .grant("alice", "expenses", "c1", &[ticked("1")])
        .await
        .unwrap();
    assert_eq!(
        reach_change_in(&grants, "expenses", "alice").await,
        Err(HOLDS_A_GRANT.to_string())
    );
    assert!(grants.held("alice", "expenses").await.unwrap().is_some());
    assert_eq!(reach_change_in(&grants, "expenses", "admin").await, Ok(()));
    assert!(grants.holders("expenses").await.unwrap().is_empty());
}

#[test]
fn a_skill_reads_the_bank_when_it_declares_one_of_its_tools() {
    let mut manifest = crate::skill_access::testing::manifest("expenses");
    assert!(!reads_bank(&manifest));
    manifest
        .permissions
        .push(workforce_wasm_runtime::manifest::ManifestPermission {
            tool: "bank.transactions".into(),
            description: String::new(),
            allowed_hosts: Vec::new(),
        });
    assert!(reads_bank(&manifest));
}
