#![cfg(test)]

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, NoDefaultTeams, PortError};
use betterlite_auth::auth_user_lookup::rows::UserCreateData;
use betterlite_auth::auth_user_lookup::store::{UserStore, UserStoreError, UserStoreResult};
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use std::io;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

struct Cache(Option<LiteLLMUserTable>);

#[async_trait]
impl UserCache for Cache {
    async fn read(&self, key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        assert_eq!(key, "caller");
        Ok(self.0.clone())
    }
    async fn write(
        &self,
        _key: &str,
        _user: &LiteLLMUserTable,
        _ttl: f64,
    ) -> Result<(), UserCacheError> {
        Ok(())
    }
    fn management_ttl(&self) -> f64 {
        60.0
    }
}

struct NoReset;
impl BudgetResetCalculator for NoReset {
    fn reset_time(&self, _duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new("no reset expected"))
    }
}

struct MissingStore;
#[async_trait]
impl UserStore for MissingStore {
    async fn find_by_id(
        &self,
        user_id: &str,
        use_writer: bool,
    ) -> UserStoreResult<Option<JsonData>> {
        assert_eq!(user_id, "caller");
        assert!(!use_writer);
        Ok(None)
    }
    async fn find_by_sso_id(&self, _id: &str) -> UserStoreResult<Option<JsonData>> {
        Ok(None)
    }
    async fn find_by_email(&self, _email: &str) -> UserStoreResult<Option<JsonData>> {
        Ok(None)
    }
    async fn create(&self, _data: UserCreateData) -> UserStoreResult<JsonData> {
        Err(UserStoreError::Other(Box::new(io::Error::other(
            "list must not create users",
        ))))
    }
    async fn update_sso_user_id(&self, _id: &str, _sso: &str) -> UserStoreResult<()> {
        Ok(())
    }
    async fn backfill_null_email(&self, _id: &str, _email: &str) -> UserStoreResult<()> {
        Ok(())
    }
    async fn reread_for_backfill(&self, _id: &str) -> UserStoreResult<Option<LiteLLMUserTable>> {
        Ok(None)
    }
}

pub(crate) fn lookup(cached: Option<LiteLLMUserTable>) -> UserLookup {
    UserLookup {
        cache: Arc::new(Cache(cached)),
        store: Some(Arc::new(MissingStore)),
        cadence: Arc::new(Cadence::new(8, Arc::new(WallClock))),
        db_cache_expiry: 60,
        budget_reset: Arc::new(NoReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    }
}
