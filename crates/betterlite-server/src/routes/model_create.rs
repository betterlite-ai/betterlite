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
use betterlite_config::sections::model_effective_fields::Settings as RateLimitSettings;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_models::model_registration::JsonObject;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{CipherSettings, OsNonces};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
use betterlite_server_management::model_create::checks::ModelWriteChecks;
use betterlite_server_management::model_create::error::{
    CheckRefusal, CreateFailure, DB_NOT_CONNECTED, field_refusal,
};
use betterlite_server_management::model_create::request::{CreateModelRequest, decode};
use betterlite_server_management::model_create::response::{created_row, failure};
use betterlite_server_management::team_fields::rows::TeamObjectCache;

use crate::auth::auth_identity::AuthContext;
use crate::auth::route_match::member_write::Submission;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::default_management_auth;
use crate::model_effective_fields::rate_limits::check_rate_limits;
use crate::model_effective_fields::strategy::check_strategy_router_write;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

mod ports;
pub(super) mod reload;

use self::ports::Ports;

const NEW_MODEL_PATH: &str = "/model/new";

struct ModelCreateState {
    server: Arc<ServerState>,
    database: Option<RoutedStores>,
    access: Arc<TeamAccess>,
    attribution: Arc<dyn PtuAttribution>,
    cipher: CipherSettings,
    store_model_in_db: bool,
    environment: Option<String>,
    alerting: Vec<String>,
    limits: RateLimitSettings,
}

// POST /model/new, filled by B1215; the oracle cases exercise it through the server
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let users = state.auth_key_validation.user_lookup(state, None);
    let access = Arc::new(users.map_or_else(
        || TeamAccess {
            org_roles: Arc::new(DenyAllOrgRoles),
        },
        TeamAccess::from,
    ));
    let route_state = Arc::new(ModelCreateState {
        server: Arc::clone(state),
        database: routed_stores(state),
        access,
        attribution: Arc::clone(&state.ptu_rollup.attribution),
        cipher: state.config.general_settings.cipher.clone(),
        store_model_in_db: state
            .config
            .sections
            .model_public_settings
            .store_model_in_db,
        environment: state.shared.environment.get("LITELLM_ENVIRONMENT").cloned(),
        alerting: state.config.sections.model_create.alerting.clone(),
        limits: state.config.sections.model_effective_fields.clone(),
    });
    Router::new()
        .route(NEW_MODEL_PATH, post(add_model))
        .with_state(route_state)
}

pub(super) struct DenyAllOrgRoles;

#[async_trait]
impl OrgRoles for DenyAllOrgRoles {
    #[cfg_attr(test, mutants::skip)]
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

// The B1213 checks run as one port because LiteLLM raises the strategy violation before the rate limits.
struct RouteChecks {
    cipher: DbCipher,
    limits: RateLimitSettings,
}

impl ModelWriteChecks for RouteChecks {
    #[cfg_attr(test, mutants::skip)]
    fn check(&self, params: &JsonObject) -> Result<(), CheckRefusal> {
        check_strategy_router_write(&self.cipher, Some(params), None)
            .and_then(|()| check_rate_limits(params, &self.limits))
            .map_err(|error| field_refusal(&error))
    }
}

// The auth cache object the team grant refreshes; the shared cache is not installed in ServerState yet.
pub(super) struct UnwiredModelCache;

#[async_trait]
impl TeamObjectCache for UnwiredModelCache {
    async fn store_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }
}

#[cfg_attr(test, mutants::skip)]
async fn add_model(
    State(state): State<Arc<ModelCreateState>>,
    auth: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    // FastAPI authenticates before it validates the body
    let Some(Extension(context)) = auth else {
        return unauthenticated();
    };
    let request = match decode(&body) {
        Ok(request) => request,
        Err(issue) => return issue.into_response(),
    };
    run(&state, &context, &request, &body).await
}

#[cfg_attr(test, mutants::skip)]
async fn run(
    state: &ModelCreateState,
    context: &AuthContext,
    request: &CreateModelRequest,
    body: &[u8],
) -> Response {
    let Some(database) = state.database.clone() else {
        return failure(&CreateFailure::http(500, DB_NOT_CONNECTED.to_owned()));
    };
    let caller = match caller_of(context) {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let submission = context
        .principal
        .source_key
        .0
        .as_ref()
        .map(|actor| Submission { actor, body });
    let ports = Ports::new(state, &database, submission);
    match ports.create(state, &caller, request).await {
        Ok(row) => (
            StatusCode::OK,
            Json(created_row(&row, caller.user_id.as_deref())),
        )
            .into_response(),
        Err(error) => failure(&error),
    }
}

// default_management_auth and TeamCaller::try_from both answer LiteLLM's 400 Authentication Error, before any storage is touched.
#[cfg_attr(test, mutants::skip)]
pub(super) fn caller_of(context: &AuthContext) -> Result<TeamCaller, Box<Response>> {
    let management = match default_management_auth(context.principal.source_key.0.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            return Err(Box::new(failure(&CreateFailure::http(
                400,
                format!("Authentication Error, {error}"),
            ))));
        }
    };
    match TeamCaller::try_from(&management) {
        Ok(caller) => Ok(caller),
        Err(error) => Err(Box::new(failure(&CreateFailure::http(
            400,
            format!("Authentication Error, {error}"),
        )))),
    }
}

// ModelRepository::new takes the cipher by value while cache_settings_read::stored_cipher hands out an Arc
#[cfg_attr(test, mutants::skip)]
pub(super) fn codec(settings: &CipherSettings) -> DbCipher {
    DbCipher {
        settings: settings.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}
