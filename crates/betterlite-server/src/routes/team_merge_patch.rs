use std::collections::BTreeMap;
use std::panic::Location;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Extension, Path, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::patch;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_management::team_merge_patch::effects::{
    TeamMergePatchCaller, TeamMergePatchEffects,
};
use betterlite_server_management::team_merge_patch::error::TeamMergePatchError;
use betterlite_server_management::team_merge_patch::patch_team;
use betterlite_server_management::team_request_contracts::update::UpdateTeamRequest;
use betterlite_server_management::team_update::execute::TeamUpdateResponse;
use betterlite_server_management::team_update::steps::DB_NOT_CONNECTED_ERROR;
use betterlite_server_ops::json_merge_patch::apply_json_merge_patch;
use serde::Deserialize;
use tower::Service as _;

use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{denial_response, unauthenticated};
use crate::routes::team_update::routes as team_update_routes;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

mod request;

const TEAM_MERGE_PATCH_PATH: &str = "/team/{team_id}";
const UPDATE_PATH: &str = "/team/update";
const CHANGED_BY_HEADER: &str = "litellm-changed-by";
const MAX_EXECUTOR_RESPONSE_BYTES: usize = 0x0080_0000;
const INTERNAL_SERVER_ERROR: &str = "internal_server_error";
const EXCEPTION: &str = "Exception";

// The collaborators one PATCH /team/{team_id} request reads, resolved once when the router is built.
pub(crate) struct TeamMergePatchRouteState {
    server: Arc<ServerState>,
    stores: Option<RoutedStores>,
    update: Router,
}

#[cfg_attr(test, mutants::skip)]
impl TeamMergePatchRouteState {
    fn build(state: &Arc<ServerState>) -> Self {
        Self {
            server: Arc::clone(state),
            stores: routed_stores(state),
            // the concrete B806 executor lives behind its own router, which this adapter calls in process
            update: team_update_routes(state),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(TEAM_MERGE_PATCH_PATH, patch(merge_patch))
        .with_state(Arc::new(TeamMergePatchRouteState::build(state)))
}

// patch_team: B052's AuthContext names the caller, B1231's PatchTeamRequest decodes the body, and the adapter runs.
#[cfg_attr(test, mutants::skip)]
async fn merge_patch(
    State(state): State<Arc<TeamMergePatchRouteState>>,
    authenticated: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(team_id): Path<String>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = authenticated else {
        return unauthenticated();
    };
    let request = match request::decode(body.as_ref()) {
        Ok(request) => request,
        Err(request::BodyError::Validation(response)) => return *response,
        Err(request::BodyError::Failure(error)) => return failure_response(&state, error),
    };
    let changed_by = headers
        .get(CHANGED_BY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let caller = TeamMergePatchCaller {
        principal: &context.principal,
        litellm_changed_by: changed_by.as_deref(),
    };
    let effects = MergeEffects {
        stores: state.stores.as_ref(),
        update: &state.update,
        context: &context,
    };
    match patch_team(&team_id, request, &caller, &effects).await {
        Ok(table) => Json(table).into_response(),
        Err(error) => failure_response(&state, error),
    }
}

#[cfg_attr(test, mutants::skip)]
fn failure_response(state: &TeamMergePatchRouteState, error: TeamMergePatchError) -> Response {
    let exception = match error {
        TeamMergePatchError::Http { status, message } => handle_exception_on_proxy(
            CaughtException::Http(HttpFailure {
                status_code: status,
                detail: message,
            }),
            None,
            &*state.server.proxy_diagnostics.notices,
            None,
        ),
        TeamMergePatchError::Proxy(exception) => handle_exception_on_proxy(
            CaughtException::Proxy(*exception),
            None,
            &*state.server.proxy_diagnostics.notices,
            None,
        ),
        TeamMergePatchError::Failure {
            status_code,
            message,
        } => {
            let facts = FailureFacts {
                message: &message,
                exception_type: EXCEPTION,
                status_code,
                param: None,
                database_error: None,
                location: Location::caller(),
            };
            handle_exception_on_proxy(
                CaughtException::Failure(facts),
                None,
                &*state.server.proxy_diagnostics.notices,
                None,
            )
        }
    };
    denial_response(&exception)
}

struct MergeEffects<'state> {
    stores: Option<&'state RoutedStores>,
    update: &'state Router,
    context: &'state AuthContext,
}

#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl TeamMergePatchEffects for MergeEffects<'_> {
    fn database_connected(&self) -> bool {
        self.stores.is_some()
    }

    async fn find_team_metadata(
        &self,
        team_id: &str,
    ) -> Result<Option<JsonData>, TeamMergePatchError> {
        let Some(database) = self.stores else {
            return Err(TeamMergePatchError::failure(None, DB_NOT_CONNECTED_ERROR));
        };
        // LiteLLM's _team_db reads through the client's db handle, not the writer
        let repository = TeamRepository {
            database: TeamDatabase {
                db: database.read_target(),
                writer_db: database.writer.as_ref(),
            },
            use_writer: false,
        };
        let record = repository
            .table()
            .find_unique(team_id)
            .await
            .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
        Ok(record.map(|found| {
            found
                .fields
                .get("metadata")
                .cloned()
                .unwrap_or(JsonData::Null)
        }))
    }

    fn merge_metadata(
        &self,
        stored: &JsonData,
        patch: &JsonData,
    ) -> Result<JsonData, TeamMergePatchError> {
        let target: JsonValue = serde_json::to_value(stored)
            .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
        let patch_value: JsonValue = serde_json::to_value(patch)
            .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
        let merged = apply_json_merge_patch(&target, &patch_value)
            .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
        serde_json::from_value(merged)
            .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))
    }

    async fn execute(
        &self,
        request: &UpdateTeamRequest,
        caller: &TeamMergePatchCaller<'_>,
    ) -> Result<TeamUpdateResponse, TeamMergePatchError> {
        let body = serde_json::to_vec(&request.raw)
            .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
        let mut internal = Request::builder()
            .method("POST")
            .uri(UPDATE_PATH)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
        internal.extensions_mut().insert(self.context.clone());
        if let Some(changed_by) = caller.litellm_changed_by
            && let Ok(value) = HeaderValue::try_from(changed_by)
        {
            internal.headers_mut().insert(CHANGED_BY_HEADER, value);
        }
        let mut update = self.update.clone();
        let response = match update.call(internal).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let status = response.status();
        let bytes = to_bytes(response.into_body(), MAX_EXECUTOR_RESPONSE_BYTES)
            .await
            .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
        if !status.is_success() {
            return Err(envelope_error(status, &bytes));
        }
        let decoded: ExecutorBody = serde_json::from_slice(&bytes)
            .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
        Ok(TeamUpdateResponse {
            team_id: decoded.team_id,
            data: decoded.data,
        })
    }
}

#[derive(Deserialize)]
struct ExecutorBody {
    team_id: String,
    data: LiteLLMTeamTable,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: WireError,
}

#[derive(Deserialize)]
struct WireError {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: String,
}

// The executor already answered through B2400: an HTTPException-shaped body maps to Http, anything else is a ProxyException.
#[cfg_attr(test, mutants::skip)]
fn envelope_error(status: StatusCode, bytes: &[u8]) -> TeamMergePatchError {
    let Ok(envelope) = serde_json::from_slice::<ErrorEnvelope>(bytes) else {
        return TeamMergePatchError::failure(
            Some(status.as_u16()),
            "the team update executor failed",
        );
    };
    let code = envelope
        .error
        .code
        .parse::<u16>()
        .unwrap_or(status.as_u16());
    if envelope.error.error_type == INTERNAL_SERVER_ERROR && envelope.error.param.is_none() {
        return TeamMergePatchError::http(code, &envelope.error.message);
    }
    TeamMergePatchError::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: envelope.error.message,
        error_type: envelope.error.error_type,
        param: envelope.error.param,
        code: ExceptionCode::Text(envelope.error.code),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}
