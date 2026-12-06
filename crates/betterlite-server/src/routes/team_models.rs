use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use betterlite_server_management::team_models::request::TeamModelsRequest;
use betterlite_server_management::team_models::service::{team_model_add, team_model_delete};
use betterlite_server_management::team_models::store::{PostgresTeamModels, TeamModelStore};
use chrono::Utc;
use serde::Serialize;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

mod error;
mod tests;

use self::error::{Issue, IssuesBody, RouteError};

pub(crate) const ADD_PATH: &str = "/team/model/add";
pub(crate) const DELETE_PATH: &str = "/team/model/delete";

// the writer store and B800 access the two routes share, resolved once when the router is built
struct TeamModelsState {
    database: Option<Arc<PostgresStore>>,
    access: Option<Arc<TeamAccess>>,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let access = state
        .auth_key_validation
        .user_lookup(state, None)
        .map(TeamAccess::from);
    let team_models = Arc::new(TeamModelsState {
        database: cli_writer_store(state),
        access: access.map(Arc::new),
    });
    Router::new()
        .route(ADD_PATH, post(team_model_add_handler))
        .route(DELETE_PATH, post(team_model_delete_handler))
        .with_state(team_models)
}

async fn team_model_add_handler(
    State(state): State<Arc<TeamModelsState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    serve(state, caller, body, Operation::Add).await
}

async fn team_model_delete_handler(
    State(state): State<Arc<TeamModelsState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    serve(state, caller, body, Operation::Delete).await
}

async fn serve(
    state: Arc<TeamModelsState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
    operation: Operation,
) -> Response {
    // FastAPI authenticates before it validates the body
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let request = match decode_request(&body) {
        Ok(request) => request,
        Err(issues) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(IssuesBody { detail: issues }),
            )
                .into_response();
        }
    };
    match run(&state, &context, request, operation).await {
        Ok(team) => Json(team).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn run(
    state: &TeamModelsState,
    context: &AuthContext,
    request: TeamModelsRequest,
    operation: Operation,
) -> Result<LiteLLMTeamTable, RouteError> {
    let access = state.access.as_deref();
    let source_auth = context.principal.source_key.0.clone();
    let auth = default_management_auth(source_auth.as_ref()).map_err(RouteError::DefaultAuth)?;
    let body_auth = auth.clone();
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps: ManagementDeps<'_, NoEffects, NoEffects, NoEffects> =
        no_effect_deps(&body_settings, &limits, &effects, &auth);
    let call = ManagementCall {
        function_name: match operation {
            Operation::Add => "team_model_add",
            Operation::Delete => "team_model_delete",
        },
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source_auth.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let store = state
        .database
        .as_deref()
        .map(|database| PostgresTeamModels { store: database });
    // B734 does not install an AuthInvalidation in ServerState yet; docs/deviations/B814.yaml records it
    let cache = UnwiredTeamCache;
    management_endpoint_wrapper(call, deps, async move {
        let caller = TeamCaller::try_from(&body_auth).map_err(RouteError::Access)?;
        let now = Utc::now();
        let database = store.as_ref().map(|found| found as &dyn TeamModelStore);
        let result = match operation {
            Operation::Add => {
                team_model_add(database, access, &cache, &caller, &request, now).await
            }
            Operation::Delete => {
                team_model_delete(database, access, &cache, &caller, &request, now).await
            }
        };
        result.map_err(|error| management_failure(RouteError::Models(error)))
    })
    .await
}

fn management_failure(error: RouteError) -> ManagementFailure<RouteError> {
    let exception = error.facts();
    ManagementFailure { exception, error }
}

#[derive(Clone, Copy)]
enum Operation {
    Add,
    Delete,
}

// The auth cache object the refresh writes; until B734 wires the shared cache this write is a no-op.
struct UnwiredTeamCache;

#[async_trait]
impl TeamObjectCache for UnwiredTeamCache {
    async fn store_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }
}

fn decode_request(body: &[u8]) -> Result<TeamModelsRequest, Vec<Issue>> {
    if body.is_empty() {
        return Err(vec![Issue {
            kind: "missing",
            loc: vec![LocSegment::Field("body")],
            msg: "Field required",
        }]);
    }
    let parsed: JsonData = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => {
            return Err(vec![Issue {
                kind: "json_invalid",
                loc: vec![LocSegment::Field("body")],
                msg: "JSON decode error",
            }]);
        }
    };
    let JsonData::Object(fields) = parsed else {
        return Err(vec![Issue {
            kind: "model_attributes_type",
            loc: vec![LocSegment::Field("body")],
            msg: "Input should be a valid dictionary or object to extract fields from",
        }]);
    };
    match (team_id_field(&fields), models_field(&fields)) {
        (Ok(team_id), Ok(models)) => Ok(TeamModelsRequest { team_id, models }),
        (team_id, models) => {
            let mut issues = Vec::new();
            if let Err(mut found) = team_id {
                issues.append(&mut found);
            }
            if let Err(mut found) = models {
                issues.append(&mut found);
            }
            Err(issues)
        }
    }
}

fn team_id_field(fields: &BTreeMap<String, JsonData>) -> Result<String, Vec<Issue>> {
    match fields.get("team_id") {
        None => Err(vec![missing_field("team_id")]),
        Some(JsonData::String(team_id)) => Ok(team_id.clone()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        ) => Err(vec![string_type(&["team_id"])]),
    }
}

fn models_field(fields: &BTreeMap<String, JsonData>) -> Result<Vec<String>, Vec<Issue>> {
    let Some(value) = fields.get("models") else {
        return Err(vec![missing_field("models")]);
    };
    let JsonData::Array(items) = value else {
        return Err(vec![Issue {
            kind: "list_type",
            loc: vec![LocSegment::Field("body"), LocSegment::Field("models")],
            msg: "Input should be a valid list",
        }]);
    };
    let mut models = Vec::with_capacity(items.len());
    let mut issues = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match item {
            JsonData::String(model) => models.push(model.clone()),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => {
                issues.push(Issue {
                    kind: "string_type",
                    loc: vec![
                        LocSegment::Field("body"),
                        LocSegment::Field("models"),
                        LocSegment::Index(index),
                    ],
                    msg: "Input should be a valid string",
                });
            }
        }
    }
    if issues.is_empty() {
        return Ok(models);
    }
    Err(issues)
}

fn missing_field(field: &'static str) -> Issue {
    Issue {
        kind: "missing",
        loc: vec![LocSegment::Field("body"), LocSegment::Field(field)],
        msg: "Field required",
    }
}

fn string_type(field: &'static str) -> Issue {
    Issue {
        kind: "string_type",
        loc: vec![LocSegment::Field("body"), LocSegment::Field(field)],
        msg: "Input should be a valid string",
    }
}

// FastAPI's loc holds a string key or an integer list index
#[derive(Clone, Copy, Serialize)]
#[serde(untagged)]
enum LocSegment {
    Field(&'static str),
    Index(usize),
}
