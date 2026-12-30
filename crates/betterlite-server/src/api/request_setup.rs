mod tests;

use std::fmt::Display;
use std::mem;
use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::{IntakePrincipal, RequestIntakeResult};
use betterlite_core::api::request_setup::error::RequestSetupError;
use betterlite_core::api::request_setup::input::{ClientAddress, RequestSetupInput};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::request_intake::{self, IntakeCaller, IntakeFailure};
use crate::state::ServerState;

const BUDGET_FIELDS: [&str; 7] = [
    "spend",
    "max_budget",
    "user_spend",
    "user_max_budget",
    "team_spend",
    "team_max_budget",
    "end_user_max_budget",
];
const FORWARDED_FOR_HEADER: &str = "x-forwarded-for";

// add_litellm_data_to_request for the routes whose LiteLLM handler runs the proxy steps itself
pub(crate) trait RoutePreparation: Send + Sync {
    fn prepare(&self, caller: &IntakeCaller, body: &[u8]) -> Result<RequestData, IntakeFailure>;
}

pub(crate) struct ServerPreparation {
    pub(crate) server: Arc<ServerState>,
}

impl RoutePreparation for ServerPreparation {
    fn prepare(&self, caller: &IntakeCaller, body: &[u8]) -> Result<RequestData, IntakeFailure> {
        Ok(prepare(&self.server, caller, body)?.data)
    }
}

pub(crate) fn prepare(
    server: &ServerState,
    caller: &IntakeCaller,
    body: &[u8],
) -> Result<RequestIntakeResult, IntakeFailure> {
    let mut result = request_intake::run(server, caller, body)?;
    let finished = server
        .request_setup
        .run(RequestSetupInput {
            data: mem::take(&mut result.data),
            source: source_data(body)?,
            principal: principal(caller)?,
            metadata_variable_name: result.metadata_variable_name,
            client: ClientAddress {
                forwarded_for: header(&caller.headers, FORWARDED_FOR_HEADER),
                client_host: caller.client_host.clone(),
            },
        })
        .map_err(|error| failure(&error))?;
    result.data = finished.data;
    result.excluded_policies = finished.excluded_policies;
    Ok(result)
}

// the body the intake callable already decoded, decoded again for the fields its tail consumed
fn source_data(body: &[u8]) -> Result<RequestData, IntakeFailure> {
    if body.is_empty() {
        return Ok(RequestData::new());
    }
    serde_json::from_slice::<RequestData>(body).map_err(|error| IntakeFailure {
        status: StatusCode::BAD_REQUEST,
        error_type: "invalid_request_error",
        param: None,
        message: error.to_string(),
    })
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

// the authenticated key as the tail's typed principal; the budget fields auth serializes as null stay omitted
fn principal(caller: &IntakeCaller) -> Result<IntakePrincipal, IntakeFailure> {
    let Some(auth_key) = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.as_ref())
    else {
        return Ok(IntakePrincipal::default());
    };
    let mut fields = auth_fields(auth_key)?;
    for field in BUDGET_FIELDS {
        if matches!(fields.get(field), Some(Json::Null)) {
            fields.shift_remove(field);
        }
    }
    let encoded = serde_json::to_string(&Json::Object(fields)).map_err(|error| internal(&error))?;
    let mut principal =
        serde_json::from_str::<IntakePrincipal>(&encoded).map_err(|error| internal(&error))?;
    // the edge authenticated this key through the virtual-key path
    principal.via_virtual_key = true;
    Ok(principal)
}

fn auth_fields(auth_key: &UserAPIKeyAuth) -> Result<IndexMap<String, Json>, IntakeFailure> {
    let encoded = serde_json::to_string(auth_key).map_err(|error| internal(&error))?;
    match serde_json::from_str::<Json>(&encoded).map_err(|error| internal(&error))? {
        Json::Object(fields) => Ok(fields),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            Err(internal("the authenticated key fields are not an object"))
        }
    }
}

fn failure(error: &RequestSetupError) -> IntakeFailure {
    let facts = error.facts();
    IntakeFailure {
        status: StatusCode::from_u16(facts.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        error_type: facts.error_type,
        param: facts.param,
        message: error.to_string(),
    }
}

fn internal<E>(error: &E) -> IntakeFailure
where
    E: Display + ?Sized,
{
    IntakeFailure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        error_type: "internal_server_error",
        param: None,
        message: error.to_string(),
    }
}
