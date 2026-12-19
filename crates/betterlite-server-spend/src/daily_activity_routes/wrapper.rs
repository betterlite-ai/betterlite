use std::future::Future;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, management_endpoint_wrapper, no_effect_deps,
};
use serde::Serialize;

use crate::daily_activity_routes::error::{FailureLine, RouteError};

// management_endpoint_wrapper around the route body: the effects are the no-op transports, as the Python decorator reaches no alert, span or cache here
pub(super) async fn manage<R, Fut>(
    function_name: &'static str,
    line: FailureLine,
    auth: &UserAPIKeyAuth,
    handler: Fut,
) -> Response
where
    R: Serialize + Send + Sync,
    Fut: Future<Output = Result<R, RouteError>> + Send,
{
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, auth);
    let call = ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    // an async block, not an async fn: ManagementFailure is past result_large_err's cap
    let failure = async { handler.await.map_err(management_failure) };
    let wrapped = management_endpoint_wrapper::<R, RouteError, _, NoEffects, NoEffects, NoEffects>(
        call, deps, failure,
    );
    match Box::pin(wrapped).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(line),
    }
}

fn management_failure(error: RouteError) -> ManagementFailure<RouteError> {
    ManagementFailure {
        exception: failure_facts(
            "HTTPException",
            error.to_string(),
            Some(error.status_code()),
        ),
        error,
    }
}
