//! The bank accounts a skill's call may read: those its person ticked when
//! they let it read their bank (DW-1084). The hub runs a skill's bank call
//! [`within`] its grant; each tool then refuses any other account before it
//! asks the bank, keeps listings to the ticked ones, and notes each account
//! it read for the audit. Outside a grant (the person's own conversation)
//! nothing changes.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::model::BankError;

/// One account of one bank connection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AccountRef {
    pub connection: String,
    pub account: String,
}

impl AccountRef {
    pub fn new(connection: impl Into<String>, account: impl Into<String>) -> Self {
        Self {
            connection: connection.into(),
            account: account.into(),
        }
    }
}

/// What a skill's grant lets one call read, and what it read.
#[derive(Debug, Default)]
pub struct Granted {
    accounts: BTreeSet<AccountRef>,
    read: Mutex<BTreeSet<AccountRef>>,
}

/// What a skill is told of an account its person didn't tick.
pub const NOT_TICKED: &str = "This skill may read only the bank accounts the person ticked for it.";

impl Granted {
    pub fn new(accounts: impl IntoIterator<Item = AccountRef>) -> Self {
        Self {
            accounts: accounts.into_iter().collect(),
            read: Mutex::default(),
        }
    }

    /// Whether `connection` holds a ticked account.
    pub fn reaches(&self, connection: &str) -> bool {
        self.accounts.iter().any(|a| a.connection == connection)
    }

    /// Whether `account` of `connection` was ticked.
    pub fn keeps(&self, connection: &str, account: &str) -> bool {
        self.accounts
            .contains(&AccountRef::new(connection, account))
    }

    /// `account` of `connection` noted as read, refused when it wasn't
    /// ticked.
    pub fn reading(&self, connection: &str, account: &str) -> Result<(), BankError> {
        match self.keeps(connection, account) {
            true => {
                self.read
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(AccountRef::new(connection, account));
                Ok(())
            }
            false => Err(BankError::Invalid(NOT_TICKED.into())),
        }
    }

    /// The accounts this call read.
    pub fn read(&self) -> Vec<AccountRef> {
        self.read
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

tokio::task_local! {
    static GRANTED: Arc<Granted>;
}

/// `fut` as a skill's call under `granted`.
pub async fn within<F: std::future::Future>(granted: Arc<Granted>, fut: F) -> F::Output {
    GRANTED.scope(granted, fut).await
}

/// The grant the call in hand reads under, if it is a skill's.
pub fn current() -> Option<Arc<Granted>> {
    GRANTED.try_with(Arc::clone).ok()
}

/// Refuses `connection` when the call in hand is a skill's and none of its
/// ticked accounts are there.
pub fn reach(connection: &str) -> Result<(), BankError> {
    match current() {
        Some(granted) if !granted.reaches(connection) => Err(BankError::Invalid(NOT_TICKED.into())),
        _ => Ok(()),
    }
}

/// Notes `account` of `connection` as read by the call in hand, refusing it
/// first when the call is a skill's and it wasn't ticked.
pub fn read(connection: &str, account: &str) -> Result<(), BankError> {
    current().map_or(Ok(()), |granted| granted.reading(connection, account))
}

/// Whether the call in hand may see `account` of `connection` in a listing,
/// noting it as read when it is a skill's and it was ticked.
pub fn shown(connection: &str, account: &str) -> bool {
    read(connection, account).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_ticked_accounts_are_read_and_each_read_is_noted() {
        assert!(read("natwest", "acc_9").is_ok(), "no grant, no scope");
        let granted = Arc::new(Granted::new([AccountRef::new("natwest", "acc_1")]));
        within(Arc::clone(&granted), async {
            assert!(reach("natwest").is_ok());
            assert!(reach("monzo").is_err());
            assert!(read("natwest", "acc_1").is_ok());
            assert!(
                matches!(read("natwest", "acc_2"), Err(BankError::Invalid(m)) if m == NOT_TICKED)
            );
            assert!(!shown("monzo", "acc_1"));
        })
        .await;
        assert_eq!(granted.read(), vec![AccountRef::new("natwest", "acc_1")]);
    }
}
