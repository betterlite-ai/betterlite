use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Extension, RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::effective_user_role;
use betterlite_models::capture_rate::report::CheckResult;
use betterlite_models::capture_rate::settings::SpendCaptureProvider;
use betterlite_provider::billing::BillingHttpGet;
use rust_decimal::Decimal;

use super::error::{CaptureRouteError, MAX_RANGE_DAYS};
use super::query::{CaptureQuery, decode_capture_query};
use crate::auth::auth_identity::AuthContext;
use crate::plugin_routes::routes::caller_identity;
use crate::spend::capture_rate::credentials::BillingCredentials;
use crate::spend::capture_rate::report::{ProviderCheck, capture_rate_report};
use crate::spend::capture_rate::store::CapturedSpendSource;
use crate::spend::capture_rate::{
    CaptureRateAlert, CaptureRateJob, CaptureRateJobError, CaptureRatePublisher,
};
use crate::spend::visibility::roles::is_admin_view_safe;
use crate::team_access::caller::TeamCaller;
use crate::tracing_routes::router::unauthenticated;

#[derive(Clone)]
pub struct CaptureRateHandle {
    pub spend: Option<Arc<dyn CapturedSpendSource>>,
    pub http_get: Arc<dyn BillingHttpGet>,
    pub credentials: Arc<dyn BillingCredentials>,
}

struct UnusedPublisher;

impl CaptureRatePublisher for UnusedPublisher {
    fn publish(&self, _provider: SpendCaptureProvider, _rate: Option<Decimal>) {}
}

struct UnusedAlert;

#[async_trait]
impl CaptureRateAlert for UnusedAlert {
    type Error = Infallible;

    async fn alert(&self, _message: &str) -> Result<(), Infallible> {
        Ok(())
    }
}

// get_spend_capture_rate: framework decoding, then the admin gate, the database, the window, and the provider bill
pub(super) async fn capture_rate(
    State(handle): State<CaptureRateHandle>,
    identity: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(caller) = identity else {
        return unauthenticated();
    };
    let requested = match decode_capture_query(raw_query.as_deref().unwrap_or_default().as_bytes())
    {
        Ok(requested) => requested,
        Err(error) => return CaptureRouteError::Validation(error).into_response(),
    };
    if !is_admin(&caller.principal) {
        return CaptureRouteError::Forbidden.into_response();
    }
    let Some(spend) = handle.spend.as_deref() else {
        return CaptureRouteError::NoDatabase.into_response();
    };
    if requested.end_date < requested.start_date {
        return CaptureRouteError::ReversedRange.into_response();
    }
    if requested
        .end_date
        .signed_duration_since(requested.start_date)
        .num_days()
        >= MAX_RANGE_DAYS
    {
        return CaptureRouteError::RangeTooLarge.into_response();
    }
    match report(&handle, spend, &requested).await {
        Ok(CheckResult::Report(report)) => Json(report).into_response(),
        Ok(CheckResult::CredentialMissing { provider, env_var }) => {
            CaptureRouteError::CredentialMissing { provider, env_var }.into_response()
        }
        Ok(CheckResult::RequestFailed { provider, detail }) => {
            CaptureRouteError::RequestFailed { provider, detail }.into_response()
        }
        Err(error) => {
            tracing::error!(%error, "the capture rate report could not be built");
            CaptureRouteError::InternalFailure.into_response()
        }
    }
}

async fn report(
    handle: &CaptureRateHandle,
    spend: &dyn CapturedSpendSource,
    requested: &CaptureQuery,
) -> Result<CheckResult, CaptureRateJobError<Infallible>> {
    let publisher = UnusedPublisher;
    let alert = UnusedAlert;
    let job = CaptureRateJob {
        spend,
        http_get: handle.http_get.as_ref(),
        credentials: handle.credentials.as_ref(),
        publisher: &publisher,
        alert: &alert,
    };
    capture_rate_report(
        &job,
        &ProviderCheck {
            provider: requested.provider,
            start_date: requested.start_date,
            end_date: requested.end_date,
            threshold: requested.threshold,
            openai_project_ids: &requested.project_ids,
        },
    )
    .await
}

// B1704's _is_admin_view_safe over the identity the key carries; a caller it cannot read is not an admin.
fn is_admin(principal: &Principal) -> bool {
    let Ok(identity) = caller_identity(principal) else {
        return false;
    };
    let caller = TeamCaller {
        user_id: identity.user_id,
        user_role: Some(effective_user_role(identity.user_role.as_deref())),
        team_id: None,
        team_service_account: false,
    };
    is_admin_view_safe(&caller)
}
