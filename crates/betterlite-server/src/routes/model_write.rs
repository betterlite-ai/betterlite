use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::resource_repository::config::ConfigRepository;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::json_body::{BodyError, decode_body};
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::member_router_writes::dependencies::MemberCatalog;
use betterlite_server_management::model_create::error::{CreateFailure, DB_NOT_CONNECTED};
use betterlite_server_management::model_create::response::failure;
use betterlite_server_management::model_patch::ports::storage_enabled;
use betterlite_server_management::model_patch::request::{PatchRequest, decode};
use betterlite_server_management::model_write::error::Failure;
use betterlite_server_management::model_write::members::Members;
use betterlite_server_management::model_write::{DeleteRequest, Service};
use betterlite_server_management::model_write_fields::access::ModelWriteAccess;
use betterlite_server_management::model_write_fields::teams::WriterTeamRows;

use self::runtime::Pod;
use super::model_create::{DenyAllOrgRoles, caller_of, codec};
use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::caller_identity::audit_identity;
use crate::config_fields::records::GENERAL_SETTINGS;
use crate::error_body::unauthenticated;
use crate::state::central_auth_checks::build::stores::invalidation_writer;
use crate::state::{ServerState, audit_sink, auth_key_lookup, shared::routed_stores};

mod runtime;
mod tests;

struct Endpoint {
    server: Arc<ServerState>,
    teams: Option<WriterTeamRows>,
    access: TeamAccess,
    availability: Availability,
}

#[derive(Clone, Copy)]
enum Action {
    Delete,
    Update,
}

enum Command {
    Delete(DeleteRequest),
    Update(Box<(PatchRequest, JsonObject)>),
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let database = state.shared.db.clone().or_else(|| cli_writer_store(state));
    let users = state.auth_key_validation.user_lookup(state, None);
    let endpoint = Endpoint {
        server: Arc::clone(state),
        teams: database.map(|writer| WriterTeamRows { writer }),
        access: users.map_or_else(
            || TeamAccess {
                org_roles: Arc::new(DenyAllOrgRoles),
            },
            TeamAccess::from,
        ),
        availability: Availability::default(),
    };
    Router::new()
        .route(
            "/model/delete",
            post(handle).layer(Extension(Action::Delete)),
        )
        .route(
            "/model/update",
            post(handle).layer(Extension(Action::Update)),
        )
        .with_state(Arc::new(endpoint))
}

impl Action {
    fn parse(self, body: &[u8]) -> Result<Command, BodyError> {
        match self {
            Self::Delete => decode_body(body).map(Command::Delete),
            // The member policy needs exactly the submitted fields, before the shared decoder adds defaults.
            Self::Update => {
                let patch = decode(body)?;
                let raw = decode_body(body)?;
                Ok(Command::Update(Box::new((patch, raw))))
            }
        }
    }
}

async fn handle(
    State(endpoint): State<Arc<Endpoint>>,
    Extension(action): Extension<Action>,
    auth: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = auth else {
        return unauthenticated();
    };
    let command = match action.parse(&body) {
        Ok(command) => command,
        Err(issue) => return issue.into_response(),
    };
    let caller = match caller_of(&context) {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let identity = match audit_identity(&context.principal) {
        Ok(identity) => identity,
        Err(error) => return failure(&Failure::Json(error).public()),
    };
    let pod = Pod {
        server: &endpoint.server,
        identity,
        audit: audit_sink::Slot::parts(&endpoint.server),
    };
    Box::pin(endpoint.execute(command, &context, &caller, &pod)).await
}

impl Endpoint {
    async fn execute(
        &self,
        command: Command,
        context: &AuthContext,
        caller: &TeamCaller,
        pod: &Pod<'_>,
    ) -> Response {
        let Some(teams) = &self.teams else {
            return failure(&CreateFailure::http(500, DB_NOT_CONNECTED.to_owned()));
        };
        let server = &self.server;
        let cache = auth_key_lookup::Slot::composed(&server.auth_key_lookup)
            .map(|keys| Arc::clone(&keys.invalidation))
            .or_else(|| invalidation_writer(server, &server.shared.auth_cache));
        let Some(invalidation) = cache else {
            return failure(&CreateFailure::http(
                400,
                "Model cache unavailable".to_owned(),
            ));
        };
        let service = self.service(teams, caller, pod, &invalidation).await;
        let result = match command {
            Command::Delete(request) => service
                .delete(&request.id)
                .await
                .map(|response| Json(response).into_response()),
            Command::Update(input) => update(server, context, teams, &service, &input)
                .await
                .map(|row| Json(row).into_response()),
        };
        result.unwrap_or_else(|error| failure(&error.public()))
    }

    async fn service<'call>(
        &'call self,
        teams: &'call WriterTeamRows,
        caller: &'call TeamCaller,
        pod: &'call Pod<'call>,
        cache: &'call AuthInvalidation,
    ) -> Service<'call, AuthInvalidation> {
        let server = &self.server;
        let shared = &server.shared;
        let client = PrismaClient {
            writer: &teams.writer,
            reader: &teams.writer,
            availability: &self.availability,
        };
        let configured = server.config.sections.model_patch.store_model_in_db;
        let settings = ConfigRepository::new(Some(client), false);
        let stored = settings
            .get_param(GENERAL_SETTINGS)
            .await
            .map(|row| row.map(|param| param.param_value));
        let cipher = &server.config.general_settings.cipher;
        let publisher = redis_config_change_publisher(shared.redis.usage.clone());
        Service {
            repository: ModelRepository::new(Some(client), publisher, None, codec(cipher)),
            access: ModelWriteAccess {
                teams,
                team_access: &self.access,
            },
            caller,
            cache,
            runtime: pod,
            enabled: storage_enabled(configured, Some(&stored)),
            environment: shared
                .environment
                .get("LITELLM_ENVIRONMENT")
                .map(String::as_str),
            cipher: codec(cipher),
            redis: shared.redis.usage.as_deref(),
            lock: &shared.model_reconcile_lock,
            eviction: shared.model_sync.eviction.as_ref(),
        }
    }
}

async fn update(
    server: &Arc<ServerState>,
    context: &AuthContext,
    teams: &WriterTeamRows,
    service: &Service<'_, AuthInvalidation>,
    input: &(PatchRequest, JsonObject),
) -> Result<Option<JsonObject>, Failure> {
    let (request, raw) = input;
    let central = server.virtual_key_auth.central_ports.install(
        server,
        || routed_stores(server),
        &server.auth_key_lookup.tasks,
    );
    let actor = context.principal.source_key.0.as_ref();
    let (Some(router), Some(ports), Some(key)) = (server.shared.router.get(), central, actor)
    else {
        return service.update(request, raw, None).await;
    };
    let checks = &ports.collaborators;
    let access = ModelAccessContext {
        view: Some(checks.view.as_ref()),
        provider: checks.provider.as_ref(),
        global_model_aliases: &checks.global_model_aliases,
        compaction: None,
        max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
    };
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let catalog = MemberCatalog {
        catalog: &snapshot,
        model_group_alias: &indexes.aliases,
        routing_groups: &indexes.routing_groups,
        inferred_provider: router.inferred.as_ref(),
    };
    let members = Members {
        actor: key,
        catalog: &catalog,
        admission: &ports.member_checks.admission(&access),
        lookup: Some(&ports.team_lookup),
        cipher: &service.cipher,
        store: &teams.writer,
    };
    service.update(request, raw, Some(&members)).await
}
