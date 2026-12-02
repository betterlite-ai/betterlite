use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_key_validation::ports::{
    ReferencedObjects, RequestModels, ZeroCostProbe,
};
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, PortError};
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::key_context::service::{AuthServiceEvent, AuthServiceSink};
use betterlite_auth::master_database_auth::ports::{MasterKeyCacheSink, MasterKeyResolver};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::request_batch::lock;
use chrono::{DateTime, FixedOffset, Utc};
use rust_decimal::Decimal;

// expiry and the success event read the instant every case fixes, so neither depends on the wall clock
pub(crate) struct FixedClock {
    pub(crate) now: DateTime<FixedOffset>,
}

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.now
    }
}

// B734's cache task: the stage schedules under the master hash and the case reads what it received
#[derive(Default)]
pub(crate) struct RecordingCache {
    scheduled: Mutex<Vec<(String, UserAPIKeyAuth)>>,
}

impl RecordingCache {
    pub(crate) fn scheduled(&self) -> Vec<(String, UserAPIKeyAuth)> {
        lock(&self.scheduled).clone()
    }
}

impl MasterKeyCacheSink for RecordingCache {
    fn schedule(&self, hashed_token: String, token: &UserAPIKeyAuth) {
        lock(&self.scheduled).push((hashed_token, token.clone()));
    }
}

// B870's identity store over the case's combined_view row, with no cache in front of it
pub(crate) struct DbResolver {
    pub(crate) token: Option<UserAPIKeyAuth>,
}

#[async_trait]
impl MasterKeyResolver for DbResolver {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        let Some(token) = &self.token else {
            return Err(AuthFailure::Other {
                message: format!("no database row for {hashed_token}"),
                param: None,
            });
        };
        Ok(token.clone())
    }
}

// B736's row cache: only the seeded user exists, and reaching the database is the absent-user answer
pub(crate) struct SeededUsers {
    pub(crate) user: Option<LiteLLMUserTable>,
}

#[async_trait]
impl UserCache for SeededUsers {
    async fn read(&self, key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        let Some(user) = &self.user else {
            return Ok(None);
        };
        if user.user_id == key {
            return Ok(Some(user.clone()));
        }
        Ok(None)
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
        0.0
    }
}

// B2317 computes the reset time and validation never creates a user, so the port refuses instead of inventing one
pub(crate) struct NoBudgetReset;

impl BudgetResetCalculator for NoBudgetReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new("the budget reset time is not wired yet"))
    }
}

pub(crate) struct NoDurations;

impl DurationParser for NoDurations {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        None
    }
}

pub(crate) struct NoPrefetch;

#[async_trait]
impl ReferencedObjects for NoPrefetch {
    async fn prefetch(&self, _token: &UserAPIKeyAuth, _end_user_id: Option<&str>) {}
}

pub(crate) struct NoModels;

impl RequestModels for NoModels {
    fn model(
        &self,
        _request_data: &JsonObject,
        _route: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<RequestedModels>, AuthFailure> {
        Ok(None)
    }
}

pub(crate) struct NeverZero;

impl ZeroCostProbe for NeverZero {
    fn is_zero(&self, _model: &RequestedModels) -> bool {
        false
    }
}

// the stand-in reader keeps a configured budget failing closed, and no case configures one
pub(crate) struct NoSpend;

#[async_trait]
impl SpendReader for NoSpend {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        Err(SpendReadError::Unverifiable {
            counter_key: query.counter_key.to_owned(),
        })
    }
}

pub(crate) struct NoService;

impl AuthServiceSink for NoService {
    fn emit(&self, _event: &AuthServiceEvent) {}
}
