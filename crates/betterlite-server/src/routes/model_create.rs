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
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{CipherSettings, OsNonces};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
use betterlite_server_management::model_block::reload::PodReload;
use betterlite_server_management::model_create::checks::{ModelWriteChecks, NoMemberRouter};
use betterlite_server_management::model_create::error::{
    CheckRefusal, CreateFailure, DB_NOT_CONNECTED, field_refusal,
};
use betterlite_server_management::model_create::request::{CreateModelRequest, decode};
use betterlite_server_management::model_create::response::{created_row, failure};
use betterlite_server_management::model_create::service::{Dependencies, create_stored_model};
use betterlite_server_management::model_create::slack::NoSlackAlerts;
use betterlite_server_management::model_team_assignment::store::PostgresModelTable;
use betterlite_server_management::model_team_assignment::types::{
    ModelWriter, StoredDeployment, TeamAssignment,
};
use betterlite_server_management::model_write_fields::access::ModelWriteAccess;
use betterlite_server_management::model_write_fields::teams::WriterTeamRows;
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use betterlite_server_management::team_models::store::PostgresTeamModels;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::model_effective_fields::rate_limits::check_rate_limits;
use crate::model_effective_fields::strategy::check_strategy_router_write;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

const NEW_MODEL_PATH: &str = "/model/new";

struct ModelCreateState {
    database: Option<Arc<PostgresStore>>,
    availability: Availability,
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
        database: cli_writer_store(state),
        availability: Availability::default(),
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

struct DenyAllOrgRoles;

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
struct UnwiredModelCache;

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
    run(&state, &context, &request).await
}

// The stores and checks one /model/new call reads; every borrow outlives the request's own locals.
struct Ports<'a> {
    table: PostgresModelTable<'a>,
    repository: ModelRepository<'a>,
    team_store: PostgresTeamModels<'a>,
    team_rows: WriterTeamRows,
    cache: UnwiredModelCache,
    checks: RouteChecks,
    alerts: NoSlackAlerts,
    writer_cipher: DbCipher,
}

impl<'a> Ports<'a> {
    #[cfg_attr(test, mutants::skip)]
    fn new(state: &'a ModelCreateState, database: &'a Arc<PostgresStore>) -> Self {
        let client = PrismaClient {
            writer: database.as_ref(),
            reader: database.as_ref(),
            availability: &state.availability,
        };
        Self {
            table: PostgresModelTable::new(
                Some(client),
                redis_config_change_publisher::<TableError>(None),
                codec(&state.cipher),
            ),
            repository: ModelRepository::new(
                Some(client),
                redis_config_change_publisher::<TableError>(None),
                None,
                codec(&state.cipher),
            ),
            team_store: PostgresTeamModels {
                store: database.as_ref(),
            },
            team_rows: WriterTeamRows {
                writer: Arc::clone(database),
            },
            cache: UnwiredModelCache,
            checks: RouteChecks {
                cipher: codec(&state.cipher),
                limits: state.limits.clone(),
            },
            alerts: NoSlackAlerts,
            writer_cipher: codec(&state.cipher),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    async fn create(
        &self,
        state: &ModelCreateState,
        caller: &TeamCaller,
        request: &CreateModelRequest,
    ) -> Result<StoredDeployment, CreateFailure> {
        let mut reload = PodReload::new(&self.repository);
        let writer = ModelWriter {
            table: &self.table,
            slot: None,
            cipher: &self.writer_cipher,
            new_master_key: None,
            actor: caller.user_id.as_deref(),
        };
        let write_access = ModelWriteAccess {
            teams: &self.team_rows,
            team_access: state.access.as_ref(),
        };
        let teams = TeamAssignment {
            store: Some(&self.team_store),
            deployments: None,
            access: Some(state.access.as_ref()),
            cache: &self.cache,
            caller,
        };
        let dependencies: Dependencies<'_, NoMemberRouter, PostgresTeamModels<'_>> = Dependencies {
            writer: Some(writer),
            store_model_in_db: state.store_model_in_db,
            access: &write_access,
            member_router: None::<&NoMemberRouter>,
            teams,
            checks: &self.checks,
            attribution: state.attribution.as_ref(),
            catalog: None,
            environment: state.environment.as_deref(),
            alerting: &state.alerting,
            alerts: &self.alerts,
        };
        create_stored_model(request, caller, &dependencies, &mut reload).await
    }
}

#[cfg_attr(test, mutants::skip)]
async fn run(
    state: &ModelCreateState,
    context: &AuthContext,
    request: &CreateModelRequest,
) -> Response {
    let Some(database) = state.database.clone() else {
        return failure(&CreateFailure::http(500, DB_NOT_CONNECTED.to_owned()));
    };
    let caller = match caller_of(context) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let ports = Ports::new(state, &database);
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
fn caller_of(context: &AuthContext) -> Result<TeamCaller, Response> {
    let source_auth = context.principal.source_key.0.clone();
    let management = match default_management_auth(source_auth.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            return Err(failure(&CreateFailure::http(
                400,
                format!("Authentication Error, {error}"),
            )));
        }
    };
    match TeamCaller::try_from(&management) {
        Ok(caller) => Ok(caller),
        Err(error) => Err(failure(&CreateFailure::http(
            400,
            format!("Authentication Error, {error}"),
        ))),
    }
}

// ModelRepository::new takes the cipher by value while cache_settings_read::stored_cipher hands out an Arc
#[cfg_attr(test, mutants::skip)]
fn codec(settings: &CipherSettings) -> DbCipher {
    DbCipher {
        settings: settings.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}
