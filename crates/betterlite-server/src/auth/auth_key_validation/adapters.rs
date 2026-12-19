use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_key_validation::ports::{
    ReferencedObjects, RequestModels, ZeroCostProbe,
};
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::key_context::service::{AuthServiceEvent, AuthServiceSink};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

// Unwired model ports leave selection absent, while configured spend checks fail closed.
pub(crate) struct Ports {
    pub(crate) clock: SystemClock,
    pub(crate) durations: Durations,
    pub(crate) prefetch: Prefetch,
    pub(crate) models: Models,
    pub(crate) zero_cost: ZeroCost,
    pub(crate) spend: Spend,
    pub(crate) service: Service,
}

impl Ports {
    pub(crate) const fn new() -> Self {
        Self {
            clock: SystemClock,
            durations: Durations,
            prefetch: Prefetch,
            models: Models,
            zero_cost: ZeroCost,
            spend: Spend,
            service: Service,
        }
    }
}

pub(crate) struct Durations;

impl DurationParser for Durations {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        None
    }
}

pub(crate) struct Prefetch;

#[async_trait]
impl ReferencedObjects for Prefetch {
    async fn prefetch(&self, _token: &UserAPIKeyAuth, _end_user_id: Option<&str>) {}
}

pub(crate) struct Models;

impl RequestModels for Models {
    fn model(
        &self,
        _request_data: &JsonObject,
        _route: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<RequestedModels>, Box<AuthFailure>> {
        Ok(None)
    }
}

pub(crate) struct ZeroCost;

impl ZeroCostProbe for ZeroCost {
    fn is_zero(&self, _model: &RequestedModels) -> bool {
        false
    }
}

pub(crate) struct Spend;

#[async_trait]
impl SpendReader for Spend {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        Err(SpendReadError::Unverifiable {
            counter_key: query.counter_key.to_owned(),
        })
    }
}

pub(crate) struct Service;

impl AuthServiceSink for Service {
    fn emit(&self, _event: &AuthServiceEvent) {}
}
