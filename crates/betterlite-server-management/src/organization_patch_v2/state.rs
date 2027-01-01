use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use super::error::PatchError;
use super::store::{PatchWrite, RawUpdate};

// the user_api_key_dict fields this handler reads, resolved from the request principal
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchCaller {
    pub user_id: Option<String>,
    pub admin_view: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum PatchAccessError {
    #[error("You do not have access to this organization")]
    Denied,
    #[error("the database is not connected")]
    DatabaseNotConnected,
    #[error("the organization access check failed")]
    Internal(#[source] Box<dyn Error + Send + Sync>),
}

#[async_trait]
pub trait OrganizationAccess: Send + Sync {
    fn caller(&self, principal: &Principal) -> Result<PatchCaller, PatchAccessError>;
    async fn verify(
        &self,
        organization_id: &str,
        caller: &PatchCaller,
        store: &PostgresStore,
    ) -> Result<(), PatchAccessError>;
}

// the transaction step, so a test can watch preparation finish before any write starts
#[async_trait]
pub trait PatchWrites: Send + Sync {
    async fn apply(
        &self,
        store: &PostgresStore,
        write: &PatchWrite,
    ) -> Result<RawUpdate, PatchError>;
}

pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    // wall clock glue: no test can pin the instant a mutation would change
    #[cfg_attr(test, mutants::skip)]
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

pub struct OrganizationPatchState {
    pub database: Option<RoutedStores>,
    pub access: Arc<dyn OrganizationAccess>,
    pub writes: Arc<dyn PatchWrites>,
    pub budget_reset: BudgetResetSettings,
    pub timezone_database: TimeZoneDatabase,
    pub clock: Arc<dyn Clock>,
}
