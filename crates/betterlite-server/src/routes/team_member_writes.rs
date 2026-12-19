mod budget;
mod engine;
mod respond;
mod service;

#[path = "team_member_writes/tests.rs"]
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Extension, MatchedPath, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json as JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::member_request_contracts::members::{
    TeamMemberAddRequest, TeamMemberUpdateRequest,
};
use betterlite_server_management::team_member_writes::error::{InternalFailure, MemberWriteError};
use betterlite_server_management::team_member_writes::response::{
    TeamAddMemberResponse, TeamMemberUpdateResponse,
};
use betterlite_server_management::user_fields::membership::{
    TeamAddCall, TeamAddError, TeamMemberAdder,
};
use serde::Serialize;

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
        .route(MEMBER_ADD_PATH, post(member_write))
        .route(MEMBER_UPDATE_PATH, post(member_write))
        .with_state(Arc::new(build(state)))
}

// Both endpoints share a handler and pick their body by the route the router matched.
async fn member_write(
    State(engine): State<Arc<Engine>>,
    matched: MatchedPath,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    if matched.as_str() == MEMBER_ADD_PATH {
        let request = match decode_add(&body) {
            Ok(request) => request,
            Err(response) => return *response,
        };
        let call = MemberWriteCall::Add(request);
        return respond(call_member_write(engine, source_key.0.as_ref(), call).await);
    }
    let (request, provided) = match decode_update(&body) {
        Ok(decoded) => decoded,
        Err(response) => return *response,
    };
    let call = MemberWriteCall::Update(request, provided);
    respond(call_member_write(engine, source_key.0.as_ref(), call).await)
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
    let value = serde_json::from_slice::<JsonValue>(body)
        .map_err(|error| Box::new(unprocessable(&MemberContractError::from(error))))?;
    TeamMemberAddRequest::from_value(&value).map_err(|error| Box::new(unprocessable(&error)))
}

// member_budget_patch reads pydantic's model_fields_set, so the update keeps the exact fields the body sent.
fn decode_update(
    body: &[u8],
) -> Result<(TeamMemberUpdateRequest, BTreeMap<String, JsonData>), Box<Response>> {
    let value = serde_json::from_slice::<JsonValue>(body)
        .map_err(|error| Box::new(unprocessable(&MemberContractError::from(error))))?;
    let request = TeamMemberUpdateRequest::from_value(&value)
        .map_err(|error| Box::new(unprocessable(&error)))?;
    let provided = serde_json::from_slice::<BTreeMap<String, JsonData>>(body)
        .map_err(|error| Box::new(unprocessable(&MemberContractError::from(error))))?;
    Ok((request, provided))
}

// The decoded body keeps its route's type until the call, so one wrapper serves both endpoints.
enum MemberWriteCall {
    Add(TeamMemberAddRequest),
    Update(TeamMemberUpdateRequest, BTreeMap<String, JsonData>),
}

// boxed, as team_callbacks' reply is: the expanded team row dwarfs the update's echoed limits.
#[derive(Serialize)]
#[serde(untagged)]
enum MemberResponse {
    Add(Box<TeamAddMemberResponse>),
    Update(Box<TeamMemberUpdateResponse>),
}

// The auth and database the wrapper needs, checked once before either route's call starts.
struct PreparedWrite {
    auth: UserAPIKeyAuth,
    store: Arc<PostgresStore>,
}

fn prepare(
    engine: &Engine,
    source: Option<&UserAPIKeyAuth>,
) -> Result<PreparedWrite, MemberWriteError> {
    let auth = default_management_auth(source).map_err(InternalFailure::from)?;
    let Some(store) = engine.store.clone() else {
        return Err(MemberWriteError::Detail {
            status: 500_u16,
            message: String::from("No db connected"),
        });
    };
    Ok(PreparedWrite { auth, store })
}

impl MemberWriteCall {
    const fn function_name(&self) -> &'static str {
        match self {
            Self::Add(_) => MEMBER_ADD_FUNCTION,
            Self::Update(..) => MEMBER_UPDATE_FUNCTION,
        }
    }

    async fn execute(
        self,
        engine: &Engine,
        store: &PostgresStore,
        auth: &UserAPIKeyAuth,
    ) -> Result<MemberResponse, MemberWriteError> {
        match self {
            Self::Add(request) => service::AddWiring::new(engine, store)?
                .add(&request, auth)
                .await
                .map(|response| MemberResponse::Add(Box::new(response))),
            Self::Update(request, provided) => {
                service::update(engine, store, &request, &provided, auth)
                    .await
                    .map(|response| MemberResponse::Update(Box::new(response)))
            }
        }
    }
}

async fn call_member_write(
    engine: Arc<Engine>,
    source: Option<&UserAPIKeyAuth>,
    call: MemberWriteCall,
) -> Result<MemberResponse, MemberWriteError> {
    let prepared = prepare(&engine, source)?;
    let settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&settings, &limits, &effects, &prepared.auth);
    let management = management_call(call.function_name(), source);
    let call_auth = prepared.auth.clone();
    let store = Arc::clone(&prepared.store);
    let wrapped = management_endpoint_wrapper(management, deps, async move {
        call.execute(&engine, &store, &call_auth)
            .await
            .map_err(|error| ManagementFailure {
                exception: error.facts(),
                error,
            })
    });
    Box::pin(wrapped).await
}

fn respond(result: Result<MemberResponse, MemberWriteError>) -> Response {
    match result {
        Ok(response) => Json(response).into_response(),
        Err(error) => respond_error(&error),
    }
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

pub(crate) fn enrollment(
    state: &Arc<ServerState>,
) -> (Arc<NativeEnrollment>, Option<Arc<AuditEventSink>>) {
    let engine = build(state);
    let audit = engine
        .audit
        .as_ref()
        .map(|stack| Arc::clone(&stack.created.sink));
    (Arc::new(NativeEnrollment { engine }), audit)
}

pub(crate) struct NativeEnrollment {
    engine: Engine,
}

impl NativeEnrollment {
    pub(crate) async fn add_native(&self, call: &TeamAddCall<'_>) -> Result<(), MemberWriteError> {
        let prepared = prepare(&self.engine, Some(call.caller))?;
        service::AddWiring::new(&self.engine, &prepared.store)?
            .add(call.request, &prepared.auth)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl TeamMemberAdder for NativeEnrollment {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        self.add_native(call).await.map_err(enrollment_error)
    }
}

pub(crate) fn enrollment_error(error: MemberWriteError) -> TeamAddError {
    match error {
        MemberWriteError::Detail { status, message }
        | MemberWriteError::Text { status, message } => TeamAddError::Http { status, message },
        MemberWriteError::Proxy(proxy) => TeamAddError::Proxy {
            error_type: proxy.error_type,
            message: proxy.message,
        },
        other @ (MemberWriteError::Database(_)
        | MemberWriteError::Team(_)
        | MemberWriteError::Invalidation(_)
        | MemberWriteError::Caller(_)
        | MemberWriteError::Budget(_)
        | MemberWriteError::Internal(_)) => TeamAddError::Other {
            message: other.to_string(),
        },
    }
}
