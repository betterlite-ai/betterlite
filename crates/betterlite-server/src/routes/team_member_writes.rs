mod budget;
mod engine;
mod respond;
mod service;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::member_request_contracts::members::{
    TeamMemberAddRequest, TeamMemberUpdateRequest,
};
use betterlite_server_management::team_member_writes::error::MemberWriteError;
use betterlite_server_management::team_member_writes::response::{
    TeamAddMemberResponse, TeamMemberUpdateResponse,
};

use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

use self::engine::{Engine, build};
use self::respond::{respond_error, unprocessable};

const MEMBER_ADD_PATH: &str = "/team/member_add";
const MEMBER_UPDATE_PATH: &str = "/team/member_update";
const MEMBER_ADD_FUNCTION: &str = "team_member_add";
const MEMBER_UPDATE_FUNCTION: &str = "team_member_update";

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(MEMBER_ADD_PATH, post(add_member))
        .route(MEMBER_UPDATE_PATH, post(update_member))
        .with_state(Arc::new(build(state)))
}

async fn add_member(
    State(engine): State<Arc<Engine>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let request = match decode_add(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    match call_add(engine, source_key.0, request).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => respond_error(&error),
    }
}

async fn update_member(
    State(engine): State<Arc<Engine>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let (request, provided) = match decode_update(&body) {
        Ok(decoded) => decoded,
        Err(response) => return *response,
    };
    match call_update(engine, source_key.0, request, provided).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => respond_error(&error),
    }
}

// LiteLLM hands the endpoint the token its auth dependency resolved; the dev-mode token carries no user
fn source_key_of(
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
) -> Option<SourceKey> {
    if let Some(Extension(context)) = caller {
        return Some(context.principal.source_key);
    }
    let Extension(resolved) = token?;
    Some(SourceKey(Some(resolved)))
}

fn decode_add(body: &[u8]) -> Result<TeamMemberAddRequest, Box<Response>> {
    let value = serde_json::from_slice::<Json>(body)
        .map_err(|error| Box::new(unprocessable(&MemberContractError::from(error))))?;
    TeamMemberAddRequest::from_value(&value).map_err(|error| Box::new(unprocessable(&error)))
}

// member_budget_patch reads pydantic's model_fields_set, so the update keeps the exact fields the body sent.
fn decode_update(
    body: &[u8],
) -> Result<(TeamMemberUpdateRequest, BTreeMap<String, JsonData>), Box<Response>> {
    let value = serde_json::from_slice::<Json>(body)
        .map_err(|error| Box::new(unprocessable(&MemberContractError::from(error))))?;
    let request = TeamMemberUpdateRequest::from_value(&value)
        .map_err(|error| Box::new(unprocessable(&error)))?;
    let provided = serde_json::from_slice::<BTreeMap<String, JsonData>>(body)
        .map_err(|error| Box::new(unprocessable(&MemberContractError::from(error))))?;
    Ok((request, provided))
}

async fn call_add(
    engine: Arc<Engine>,
    source: Option<UserAPIKeyAuth>,
    request: TeamMemberAddRequest,
) -> Result<TeamAddMemberResponse, MemberWriteError> {
    let auth =
        default_management_auth(source.as_ref()).map_err(|error| MemberWriteError::Internal {
            message: error.to_string(),
        })?;
    let Some(store) = engine.store.clone() else {
        return Err(MemberWriteError::Detail {
            status: 500_u16,
            message: String::from("No db connected"),
        });
    };
    let settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&settings, &limits, &effects, &auth);
    let call = management_call(MEMBER_ADD_FUNCTION, source.as_ref());
    let call_auth = auth.clone();
    let wrapped = management_endpoint_wrapper(call, deps, async move {
        service::add(&engine, &store, &request, &call_auth)
            .await
            .map_err(|error| ManagementFailure {
                exception: error.facts(),
                error,
            })
    });
    Box::pin(wrapped).await
}

async fn call_update(
    engine: Arc<Engine>,
    source: Option<UserAPIKeyAuth>,
    request: TeamMemberUpdateRequest,
    provided: BTreeMap<String, JsonData>,
) -> Result<TeamMemberUpdateResponse, MemberWriteError> {
    let auth =
        default_management_auth(source.as_ref()).map_err(|error| MemberWriteError::Internal {
            message: error.to_string(),
        })?;
    let Some(store) = engine.store.clone() else {
        return Err(MemberWriteError::Detail {
            status: 500_u16,
            message: String::from("No db connected"),
        });
    };
    let settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&settings, &limits, &effects, &auth);
    let call = management_call(MEMBER_UPDATE_FUNCTION, source.as_ref());
    let call_auth = auth.clone();
    let wrapped = management_endpoint_wrapper(call, deps, async move {
        service::update(&engine, &store, &request, &provided, &call_auth)
            .await
            .map_err(|error| ManagementFailure {
                exception: error.facts(),
                error,
            })
    });
    Box::pin(wrapped).await
}

fn management_call<'call>(
    function_name: &'call str,
    source: Option<&'call UserAPIKeyAuth>,
) -> ManagementCall<'call> {
    ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source,
        parent_otel_span: None,
        http_request: None,
    }
}
