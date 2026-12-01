use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::agent_policy::inference::{
    ManagedInferenceRequest, ModelResolver, managed_inference_request,
};
use crate::agent_policy::routes::managed_agent_route_allowed;
use crate::auth_admission::error::{
    MANAGED_ROUTE_DENIED, MANAGED_ROUTE_DENIED_STATUS, http_failure,
};
use crate::auth_admission::ports::ManagedAdmission;
use crate::auth_errors::conversion::AuthFailure;
use crate::resolved_key::auth::UserAPIKeyAuth;

pub const BILLABLE_METHODS: [&str; 4] = [
    "message/send",
    "message/stream",
    "SendMessage",
    "SendStreamingMessage",
];

// `if user_api_key_auth_obj.agent_id is not None`: even the empty string admits the managed actor
pub async fn admit_actor(
    auth: &mut UserAPIKeyAuth,
    port: &dyn ManagedAdmission,
) -> Result<(), AuthFailure> {
    if auth.view.token.agent_id.is_none() {
        return Ok(());
    }
    port.admit(auth)
        .await
        .map_err(|error| http_failure(error.detail, error.status))
}

#[must_use]
pub fn managed_route_gate(
    route: &str,
    method: Option<&str>,
    auth: &UserAPIKeyAuth,
) -> Result<(), AuthFailure> {
    if auth.extra.managed_agent_policy.is_some() && !managed_agent_route_allowed(route, method) {
        return Err(http_failure(
            MANAGED_ROUTE_DENIED.to_owned(),
            MANAGED_ROUTE_DENIED_STATUS,
        ));
    }
    Ok(())
}

// The body `_run_centralized_common_checks` consumes: for a managed policy the model is resolved
// from the body, the CLI model, the path model or model_name and the query model, in that precedence.
pub struct AuthorizedBody<'request> {
    pub route: &'request str,
    pub body: &'request JsonObject,
    pub cli_model: Option<&'request str>,
    pub path_model: Option<&'request str>,
    pub path_model_name: Option<&'request str>,
    pub query: &'request JsonObject,
    pub resolve_model: &'request ModelResolver<'request>,
}

#[must_use]
pub fn authorized_body(
    request: &AuthorizedBody<'_>,
    managed: bool,
) -> Result<Option<JsonObject>, AuthFailure> {
    if !managed {
        return Ok(None);
    }
    let endpoint_model = request
        .path_model
        .filter(|value| !value.is_empty())
        .or(request.path_model_name);
    managed_inference_request(
        &ManagedInferenceRequest {
            route: request.route,
            body: request.body,
            cli_model: request.cli_model,
            path_model: endpoint_model,
            query_model: text_field(request.query, "model"),
        },
        request.resolve_model,
    )
    .map(Some)
    .map_err(|error| http_failure(error.message, error.status))
}

// `billable=request_data.get("method") in (None, ...)`: an absent or JSON-null method is billable
#[must_use]
pub fn billable(body: &JsonObject) -> bool {
    match body.get("method") {
        None | Some(Json::Null) => true,
        Some(Json::Text(method)) => BILLABLE_METHODS.contains(&method.as_str()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => false,
    }
}

#[must_use]
pub fn text_field<'value>(body: &'value JsonObject, key: &str) -> Option<&'value str> {
    match body.get(key) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

pub async fn prepare_invocation(
    auth: &mut UserAPIKeyAuth,
    target_name: &str,
    billable: bool,
    port: &dyn ManagedAdmission,
) -> Result<(), AuthFailure> {
    port.prepare(auth, target_name, billable)
        .await
        .map_err(|error| http_failure(error.detail, error.status))
}
