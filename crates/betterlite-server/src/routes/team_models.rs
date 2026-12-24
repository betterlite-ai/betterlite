use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::envelope::DetailBody;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use betterlite_server_management::team_models::decode::decode_request;
use betterlite_server_management::team_models::request::TeamModelsRequest;
use betterlite_server_management::team_models::service::{team_model_add, team_model_delete};
use betterlite_server_management::team_models::store::PostgresTeamModels;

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

use self::error::RouteError;

pub(crate) const ADD_PATH: &str = "/team/model/add";
pub(crate) const DELETE_PATH: &str = "/team/model/delete";

struct TeamModelsState {
    database: Option<Arc<PostgresStore>>,
    access: Option<Arc<TeamAccess>>,
    body_settings: RequestBodySettings,
    limits: ApiLimits,
    effects: NoEffects,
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
        body_settings: RequestBodySettings::default(),
        limits: ApiLimits::default(),
        effects: NoEffects,
    });
    Router::new()
        .route(ADD_PATH, post(team_model_handler))
        .route(DELETE_PATH, post(team_model_handler))
        .with_state(team_models)
}

async fn team_model_handler(
    State(state): State<Arc<TeamModelsState>>,
    caller: Option<Extension<AuthContext>>,
    uri: Uri,
    body: Bytes,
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
                Json(DetailBody { detail: issues }),
            )
                .into_response();
        }
    };
    let operation = Operation::for_path(uri.path());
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
    let caller = TeamCaller::try_from(&auth).map_err(RouteError::Access)?;
    let deps: ManagementDeps<'_, NoEffects, NoEffects, NoEffects> =
        no_effect_deps(&state.body_settings, &state.limits, &state.effects, &auth);
    let call = ManagementCall {
        function_name: operation.function_name(),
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
    let wrapped = management_endpoint_wrapper(call, deps, async move {
        let database = store.as_ref();
        let result = match operation {
            Operation::Add => team_model_add(database, access, &cache, &caller, &request).await,
            Operation::Delete => {
                team_model_delete(database, access, &cache, &caller, &request).await
            }
        };
        result.map_err(|error| {
            let route_error = RouteError::Models(error);
            ManagementFailure {
                exception: route_error.facts(),
                error: route_error,
            }
        })
    });
    // the wrapper future is past clippy's 16 KiB limit, so it lives on the heap here
    Box::pin(wrapped).await
}

#[derive(Clone, Copy)]
enum Operation {
    Add,
    Delete,
}

impl Operation {
    // Each route registers one path, so the path names its operation
    fn for_path(path: &str) -> Self {
        if path == ADD_PATH {
            Self::Add
        } else {
            Self::Delete
        }
    }

    // The LiteLLM function name the wrapper's span and alert effects report
    const fn function_name(self) -> &'static str {
        match self {
            Self::Add => "team_model_add",
            Self::Delete => "team_model_delete",
        }
    }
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
