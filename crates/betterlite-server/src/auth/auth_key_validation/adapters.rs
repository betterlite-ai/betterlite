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

// The ports validate_resolved_virtual_key reads but no task has wired yet.
// Each one stands in for a service another task owns: B889's access enforcer, B735's prefetch,
// B881's model resolver, B750's zero-cost probe, B753's spend and key budgets, and B8481's
// user and end-user limiters. With no model and no configured reader they never decide a request,
// while a configured budget still fails closed through the unverifiable spend answer.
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
    ) -> Result<Option<RequestedModels>, AuthFailure> {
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
