mod member_add;
mod respond;

use std::future::Future;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::Uri;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::team_state::AvailableTeams;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::team_member_bulk::bulk_add::BulkTeamMemberAdd;
use betterlite_server_management::team_member_bulk::bulk_permissions::BulkTeamMemberPermissions;
use betterlite_server_management::team_member_bulk::permissions::TeamMemberPermissions;
use betterlite_server_management::team_member_bulk::ports::{BulkMemberAdd, TeamPermissionTables};
use betterlite_server_management::team_member_bulk::postgres::PostgresTeamPermissions;
use betterlite_server_management::team_member_resets::ports::ResetTeams;
use betterlite_server_management::team_member_resets::postgres::PostgresMemberResets;
use betterlite_server_management::team_member_writes::error::{InternalFailure, MemberWriteError};
use betterlite_server_management::team_request_contracts::bulk_add::BulkTeamMemberAddRequest;
use betterlite_server_management::team_request_contracts::decode_team_request;
use betterlite_server_management::team_request_contracts::permissions::{
    BulkPermissionUpdateRequest, PermissionUpdateRequest,
};
use betterlite_server_management::team_request_contracts::shared::decode_request;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::routes::team_member_writes::routes as member_write_routes;
use crate::state::ServerState;

use self::member_add::MemberAddCall;
use self::respond::{missing_query, respond_error, unprocessable};

const BULK_ADD_PATH: &str = "/team/bulk_member_add";
const PERMISSIONS_LIST_PATH: &str = "/team/permissions_list";
const PERMISSIONS_UPDATE_PATH: &str = "/team/permissions_update";
const PERMISSIONS_BULK_UPDATE_PATH: &str = "/team/permissions_bulk_update";
const BULK_ADD_FUNCTION: &str = "bulk_team_member_add";
const PERMISSIONS_LIST_FUNCTION: &str = "team_member_permissions";
const PERMISSIONS_BULK_UPDATE_FUNCTION: &str = "bulk_update_team_member_permissions";
const TEAM_ID_PARAM: &str = "team_id";

// The four routes' collaborators: B737's team read, the permission column, and the delegated team_member_add.
struct BulkState {
    lookup: Option<Arc<dyn ResetTeams>>,
    tables: Option<Arc<dyn TeamPermissionTables>>,
    member_add: Option<Arc<dyn BulkMemberAdd>>,
    access: Option<TeamAccess>,
    available_teams: AvailableTeams,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let tasks = TaskTracker::new();
    let database = cli_writer_store(state);
    let deadline = state.config.sections.database_failures.deadline_seconds;
    let lookup = database.as_ref().map(|store| -> Arc<dyn ResetTeams> {
        Arc::new(PostgresMemberResets::new(
            Arc::clone(store),
            deadline,
            tasks.clone(),
        ))
    });
    let tables = database
        .as_ref()
        .map(|store| -> Arc<dyn TeamPermissionTables> {
            Arc::new(PostgresTeamPermissions {
                store: Arc::clone(store),
            })
        });
    // bulk_team_member_add calls the mounted team_member_add handler, so its router is built here once.
    let member_add = database.as_ref().map(|store| -> Arc<dyn BulkMemberAdd> {
        Arc::new(MemberAddCall {
            store: Arc::clone(store),
            router: member_write_routes(state),
        })
    });
    let access = state
        .auth_key_validation
        .user_lookup(state, Some(&tasks))
        .map(TeamAccess::from);
    let bulk_state = BulkState {
        lookup,
        tables,
        member_add,
        access,
        available_teams: state.config.sections.team_state.available_teams.clone(),
    };
    Router::new()
        .route(BULK_ADD_PATH, post(bulk_add))
        .route(PERMISSIONS_LIST_PATH, get(permissions_list))
        .route(PERMISSIONS_UPDATE_PATH, post(permissions_update))
        .route(PERMISSIONS_BULK_UPDATE_PATH, post(permissions_bulk_update))
        .with_state(Arc::new(bulk_state))
}

async fn bulk_add(
    State(state): State<Arc<BulkState>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let request = match body_request::<BulkTeamMemberAddRequest>(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let source = source_key.0;
    let auth = match default_management_auth(source.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let failure = MemberWriteError::Internal(InternalFailure::from(error));
            return respond_error(&failure);
        }
    };
    let call_auth = auth.clone();
    let service = BulkTeamMemberAdd {
        member_add: state.member_add.as_deref(),
    };
    let work = async move { service.run(&request, &call_auth).await };
    managed(BULK_ADD_FUNCTION, source.as_ref(), auth, work).await
}

async fn permissions_list(
    State(state): State<Arc<BulkState>>,
    uri: Uri,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let Some(team_id) = team_id_query(&uri) else {
        return missing_query();
    };
    let source = source_key.0;
    let auth = match default_management_auth(source.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let failure = MemberWriteError::Internal(InternalFailure::from(error));
            return respond_error(&failure);
        }
    };
    let call_auth = auth.clone();
    let service = team_permissions(&state);
    let work = async move { service.read(&team_id, &call_auth).await };
    managed(PERMISSIONS_LIST_FUNCTION, source.as_ref(), auth, work).await
}

// update_team_member_permissions is the one route without management_endpoint_wrapper.
async fn permissions_update(
    State(state): State<Arc<BulkState>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let request = match body_request::<PermissionUpdateRequest>(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let source = source_key.0;
    let auth = match default_management_auth(source.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let failure = MemberWriteError::Internal(InternalFailure::from(error));
            return respond_error(&failure);
        }
    };
    let service = team_permissions(&state);
    match service.update(&request, &auth).await {
        Ok(team) => Json(team).into_response(),
        Err(error) => respond_error(&error),
    }
}

async fn permissions_bulk_update(
    State(state): State<Arc<BulkState>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let request = match body_request::<BulkPermissionUpdateRequest>(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let source = source_key.0;
    let auth = match default_management_auth(source.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let failure = MemberWriteError::Internal(InternalFailure::from(error));
            return respond_error(&failure);
        }
    };
    let call_auth = auth.clone();
    let service = BulkTeamMemberPermissions {
        tables: state.tables.as_deref(),
    };
    let work = async move { service.run(&request, &call_auth).await };
    managed(
        PERMISSIONS_BULK_UPDATE_FUNCTION,
        source.as_ref(),
        auth,
        work,
    )
    .await
}

fn team_permissions(state: &BulkState) -> TeamMemberPermissions<'_> {
    TeamMemberPermissions {
        lookup: state.lookup.as_deref(),
        tables: state.tables.as_deref(),
        access: state.access.as_ref(),
        available_teams: &state.available_teams,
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

fn body_request<T>(body: &[u8]) -> Result<T, Box<Response>>
where
    T: DeserializeOwned,
{
    let document =
        decode_team_request(body).map_err(|error| Box::new(unprocessable(&error.to_string())))?;
    decode_request::<T>(&document.json).map_err(|error| Box::new(unprocessable(&error.to_string())))
}

// A repeated team_id keeps its last value, as Starlette reads a scalar query parameter.
fn team_id_query(uri: &Uri) -> Option<String> {
    let mut found = None;
    let query = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes());
    for (name, value) in query {
        if name == TEAM_ID_PARAM {
            found = Some(value.into_owned());
        }
    }
    found
}

// B865 runs around the three decorated routes and never around update_team_member_permissions.
async fn managed<R, Handler>(
    function_name: &'static str,
    source: Option<&UserAPIKeyAuth>,
    default_auth: UserAPIKeyAuth,
    handler: Handler,
) -> Response
where
    R: Serialize + Send + Sync,
    Handler: Future<Output = Result<R, MemberWriteError>> + Send,
{
    let settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&settings, &limits, &effects, &default_auth);
    let management = management_call(function_name, source);
    let wrapped = management_endpoint_wrapper(management, deps, async move {
        handler.await.map_err(|error| ManagementFailure {
            exception: error.facts(),
            error,
        })
    });
    // the wrapper future outgrows clippy's size limit once the handler is inside it
    match Box::pin(wrapped).await {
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
