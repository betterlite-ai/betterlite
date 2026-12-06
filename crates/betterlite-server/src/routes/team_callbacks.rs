mod ports;

use std::future::Future;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, RawPathParams, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{delete, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_models::decisions::Json as WireJson;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::member_request_contracts::callbacks::AddTeamCallback;
use betterlite_server_management::team_callback_policy::audit::TeamCallbackAudit;
use betterlite_server_management::team_callbacks::TeamCallbackDeps;
use betterlite_server_management::team_callbacks::add::add_team_callback;
use betterlite_server_management::team_callbacks::delete::delete_team_callback;
use betterlite_server_management::team_callbacks::error::{CallbackFailure, CallbackRoute};
use betterlite_server_management::team_callbacks::store::TeamCallbackStore;
use serde::Serialize;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::cache_settings_read::route::stored_cipher;
use crate::key_create::caller::CreateCaller;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::search_tool_routes::body::decode_body;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

use self::ports::{
    DenyAllOrgRoles, PostgresTeamCallbackStore, UnwiredTeamCache, exception_facts,
    failure_response, team_callback_audit, validation_response,
};

const ADD_PATH: &str = "/team/{team_id}/callback";
const DELETE_PATH: &str = "/team/{team_id}/callback/{callback_name}";
const ADD_FUNCTION: &str = "add_team_callbacks";
const DELETE_FUNCTION: &str = "delete_team_callback";
const CHANGED_BY_HEADER: &str = "litellm-changed-by";

#[derive(Clone)]
struct TeamCallbackState {
    store: Option<Arc<PostgresTeamCallbackStore>>,
    access: Arc<TeamAccess>,
    cipher: Arc<DbCipher>,
    cache: Arc<UnwiredTeamCache>,
    audit: Arc<TeamCallbackAudit>,
}

#[derive(Serialize)]
struct AddReply {
    status: &'static str,
    data: LiteLLMTeamTable,
}

#[derive(Serialize)]
struct DeleteReply {
    status: &'static str,
    message: String,
    data: DeleteReplyData,
}

#[derive(Serialize)]
struct DeleteReplyData {
    team_id: String,
    success_callbacks: Vec<String>,
    failure_callbacks: Vec<String>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum CallbackReply {
    Added(AddReply),
    Deleted(DeleteReply),
}

enum CallbackOperation {
    Add(AddTeamCallback),
    Delete(String),
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store = cli_writer_store(state);
    let users = state.auth_key_validation.user_lookup(state, None);
    let access = match users {
        Some(lookup) => Arc::new(TeamAccess::from(lookup)),
        None => Arc::new(TeamAccess {
            org_roles: Arc::new(DenyAllOrgRoles),
        }),
    };
    let audit_store = store.as_ref().map_or_else(
        || PostgresStore { pool: None },
        |store| store.as_ref().clone(),
    );
    let callback_state = TeamCallbackState {
        store: store.map(|store| Arc::new(PostgresTeamCallbackStore { store })),
        access,
        cipher: stored_cipher(state.config.general_settings.cipher.clone()),
        cache: Arc::new(UnwiredTeamCache),
        audit: Arc::new(team_callback_audit(
            state.config.sections.audit_events.clone(),
            audit_store,
        )),
    };
    Router::new()
        .route(ADD_PATH, post(callback_handler))
        .route(DELETE_PATH, delete(callback_handler))
        .with_state(callback_state)
}

// One handler for both routes: the captured path parameters name the operation
async fn callback_handler(
    State(state): State<TeamCallbackState>,
    params: RawPathParams,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let mut team_id = String::new();
    let mut callback_name = None;
    for (name, value) in &params {
        match name {
            "team_id" => team_id = value.to_owned(),
            "callback_name" => callback_name = Some(value.to_owned()),
            _ => {}
        }
    }
    let route = if callback_name.is_some() {
        CallbackRoute::Delete
    } else {
        CallbackRoute::Add
    };
    let source_key = context.principal.source_key.0;
    let auth = match default_management_auth(source_key.as_ref()) {
        Ok(auth) => auth,
        Err(error) => return failed(route, &CallbackFailure::internal(&error)),
    };
    let changed_by = header_text(&headers, CHANGED_BY_HEADER);
    let operation = match operation_of(callback_name, &body) {
        Ok(operation) => operation,
        Err(response) => return response,
    };
    let function_name = match route {
        CallbackRoute::Add => ADD_FUNCTION,
        CallbackRoute::Delete => DELETE_FUNCTION,
    };
    let outcome = manage(
        function_name,
        source_key.as_ref(),
        &auth,
        callback_with_deps(&state, &auth, &team_id, changed_by.as_deref(), operation),
    )
    .await;
    match outcome {
        Ok(reply) => Json(reply).into_response(),
        Err(failure) => failed(route, &failure),
    }
}

// The add body is parsed only after the caller is authenticated
fn operation_of(captured: Option<String>, body: &Bytes) -> Result<CallbackOperation, Response> {
    let Some(callback_name) = captured else {
        let payload = match decode_body::<WireJson>(body) {
            Ok(payload) => payload,
            Err(error) => return Err(error.into_response()),
        };
        let data = match AddTeamCallback::from_value(&payload) {
            Ok(data) => data,
            Err(error) => return Err(validation_response(&error)),
        };
        return Ok(CallbackOperation::Add(data));
    };
    Ok(CallbackOperation::Delete(callback_name))
}

// B865's wrapper around one handler: the routes send no alert and no span, and evict no cached key
async fn manage<R, Fut>(
    function_name: &'static str,
    source_key: Option<&UserAPIKeyAuth>,
    auth: &UserAPIKeyAuth,
    handler: Fut,
) -> Result<R, CallbackFailure>
where
    R: Serialize + Send + Sync,
    Fut: Future<Output = Result<R, CallbackFailure>> + Send,
{
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, auth);
    let call = ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source_key,
        parent_otel_span: None,
        http_request: None,
    };
    management_endpoint_wrapper::<R, CallbackFailure, _, NoEffects, NoEffects, NoEffects>(
        call,
        deps,
        async move {
            handler.await.map_err(|failure| ManagementFailure {
                exception: exception_facts(&failure),
                error: failure,
            })
        },
    )
    .await
}

// The caller's role, team roster and identity for one domain call
async fn callback_with_deps(
    state: &TeamCallbackState,
    auth: &UserAPIKeyAuth,
    team_id: &str,
    litellm_changed_by: Option<&str>,
    operation: CallbackOperation<'_>,
) -> Result<CallbackReply, CallbackFailure> {
    let caller =
        CreateCaller::from_auth(auth).map_err(|error| CallbackFailure::internal(&error))?;
    let team_caller = caller.team_caller();
    let identity = caller.identity();
    let deps = deps_of(state, &team_caller, &identity, litellm_changed_by);
    match operation {
        CallbackOperation::Add(data) => {
            let row = add_team_callback(&deps, team_id, &data).await?;
            Ok(CallbackReply::Added(AddReply {
                status: "success",
                data: row,
            }))
        }
        CallbackOperation::Delete(callback_name) => {
            let deleted = delete_team_callback(&deps, team_id, &callback_name).await?;
            Ok(CallbackReply::Deleted(DeleteReply {
                status: "success",
                message: deleted.message,
                data: DeleteReplyData {
                    team_id: team_id.to_owned(),
                    success_callbacks: deleted.success_callbacks,
                    failure_callbacks: deleted.failure_callbacks,
                },
            }))
        }
    }
}

fn deps_of<'deps>(
    state: &'deps TeamCallbackState,
    caller: &'deps TeamCaller,
    identity: &'deps CallerIdentity,
    litellm_changed_by: Option<&'deps str>,
) -> TeamCallbackDeps<'deps> {
    TeamCallbackDeps {
        store: state
            .store
            .as_deref()
            .map(|store| store as &dyn TeamCallbackStore),
        access: state.access.as_ref(),
        cipher: state.cipher.as_ref(),
        cache: state.cache.as_ref(),
        audit: state.audit.as_ref(),
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        caller,
        identity,
        litellm_changed_by,
    }
}

fn failed(route: CallbackRoute, failure: &CallbackFailure) -> Response {
    failure.log(route);
    failure_response(failure)
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}
