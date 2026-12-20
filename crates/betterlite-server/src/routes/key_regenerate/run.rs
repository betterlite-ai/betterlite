use crate::routing::router_weights;
use std::sync::{Arc, Mutex};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_auth::auth_org_lookup::ports::GatewayOrgCache;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::key_policy_fields::AliasRule;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::encryption_scan::DbCipher;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_mcp::server_record::MCPServer;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_info::access_support::team_lookup;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_policy_fields::hooks::KeyHooks;
use betterlite_server_management::key_regenerate::flow::regenerate_key;
use betterlite_server_management::key_regenerate::grants::{
    NoResourceGrants, ServerResourceGrants,
};
use betterlite_server_management::key_regenerate::ports::{DatabaseDeps, EarlyDeps};
use betterlite_server_management::key_regenerate::postgres::PostgresKeyRows;
use betterlite_server_management::key_rotation_write::effects::{
    RotatedDelivery, SupervisedRotationEvents,
};
use betterlite_server_management::key_rotation_write::server::ServerRotationEffects;
use betterlite_server_management::key_rotation_write::token::SystemRandom;
use jiff::tz::TimeZoneDatabase;
use secrecy::ExposeSecret;
use tokio_util::task::TaskTracker;

use super::errors::plain_exception;
use super::master::RotatingMaster;
use super::wiring::{
    Collaborators, KeyCache, limit_reads, rotation_settings, rotation_time, stored_cipher,
};
use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::key_archive::clock::SystemArchiveClock;
use crate::key_limit_policy::reads::PostgresKeyLimitReads;
use crate::state::ServerState;

// The caller and request one regeneration runs for: everything regenerate_key_fn receives besides the collaborators.
pub(super) struct Call<'call> {
    pub(super) tasks: &'call TaskTracker,
    pub(super) auth: &'call UserAPIKeyAuth,
    pub(super) principal: &'call Principal,
    pub(super) key: Option<&'call str>,
    pub(super) data: Option<&'call mut RegenerateKeyRequest>,
    pub(super) changed_by: Option<&'call str>,
}

// The owned collaborators the row branch builds once: the models and deployments the effects read, and the MCP rows.
struct Parts<'deps> {
    store: &'deps PostgresStore,
    auth: &'deps UserAPIKeyAuth,
    prisma: PrismaClient<'deps>,
    models: ModelRepository<'deps>,
    deployments: Option<DeploymentSet>,
    registry: Vec<&'deps MCPServer>,
    mcp_rows: Option<McpTableStore<'deps>>,
    alias_rule: Option<AliasRule<'deps>>,
    invalidation: &'deps AuthInvalidation,
}

// The per-call collaborators the effects own: the JWT mappings, the publish tasks and the rotation events.
struct Runtime<'deps> {
    hooks: KeyHooks,
    jwt: DatabaseJwtMappings,
    archive_clock: SystemArchiveClock,
    publish: PublishTasks,
    groups: PostgresKeyMembership<'deps>,
    events: SupervisedRotationEvents<'deps>,
    reads: PostgresKeyLimitReads,
}

// One regeneration as regenerate_key_fn runs it, with every production collaborator behind the flow's ports.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn regenerate(
    collabs: &Collaborators,
    call: Call<'_>,
) -> Result<GenerateKeyResponse, CaughtFailure> {
    let state = collabs.server.as_ref();
    let caller =
        CreateCaller::from_auth(call.auth).map_err(|error| plain_exception(&error.to_string()))?;
    let cipher = Arc::new(stored_cipher(state));
    let master = RotatingMaster {
        store: collabs.database.as_deref(),
        cipher: &cipher,
        environment: &state.shared.environment,
        secrets: &state.shared.secrets,
        tasks: call.tasks,
    };
    let master_key = state
        .config
        .general_settings
        .master_key
        .as_ref()
        .map(ExposeSecret::expose_secret);
    let early = EarlyDeps {
        caller: &caller,
        principal: call.principal,
        master: &master,
        master_key,
        has_database: collabs.database.is_some(),
    };
    let Some(store) = collabs.database.as_deref() else {
        return regenerate_key::<NoResourceGrants>(&early, None, call.key, call.data).await;
    };
    with_database(collabs, store, &early, &cipher, call).await
}

#[cfg_attr(test, mutants::skip)]
async fn with_database(
    collabs: &Collaborators,
    store: &PostgresStore,
    early: &EarlyDeps<'_>,
    cipher: &Arc<DbCipher>,
    call: Call<'_>,
) -> Result<GenerateKeyResponse, CaughtFailure> {
    let state = collabs.server.as_ref();
    let Some(invalidation) = collabs.invalidation.as_deref() else {
        return Err(plain_exception(
            "the shared auth invalidation could not be built",
        ));
    };
    let Some(cache) = collabs.cache.as_ref() else {
        return Err(plain_exception(
            "the shared gateway cache could not be built",
        ));
    };
    let availability = Availability::default();
    let prisma = prisma_client(store, &availability);
    let rows = PostgresKeyRows { store };
    let deadline = state.config.sections.database_failures.deadline_seconds;
    let teams = team_lookup(store, deadline, call.tasks.clone());
    let parts = row_parts(state, invalidation, store, call.auth, prisma);
    let runtime = row_runtime(collabs, store, call.tasks, cache, prisma);
    let effects = row_effects(&parts, &runtime, cipher);
    let randomness = SystemRandom;
    let settings = rotation_settings(state, &randomness);
    let database_tz = TimeZoneDatabase::from_env();
    let time = rotation_time(state, &database_tz);
    let grants = ServerResourceGrants {
        client: Some(prisma),
        registry: &collabs.registry,
        rows: parts.mcp_rows.as_ref(),
    };
    let database = DatabaseDeps {
        rows: &rows,
        teams: &teams,
        grants: &grants,
        effects: &effects,
        settings: &settings,
        time: &time,
        changed_by: call.changed_by,
    };
    regenerate_key(early, Some(&database), call.key, call.data).await
}

#[cfg_attr(test, mutants::skip)]
const fn prisma_client<'deps>(
    store: &'deps PostgresStore,
    availability: &'deps Availability,
) -> PrismaClient<'deps> {
    PrismaClient {
        writer: store,
        reader: store,
        availability,
    }
}

#[cfg_attr(test, mutants::skip)]
fn row_parts<'deps>(
    state: &'deps ServerState,
    invalidation: &'deps AuthInvalidation,
    store: &'deps PostgresStore,
    auth: &'deps UserAPIKeyAuth,
    prisma: PrismaClient<'deps>,
) -> Parts<'deps> {
    let sections = &state.config.sections;
    let registry: Vec<&MCPServer> = Vec::new();
    let mcp_rows = McpTableStore::new(Some(prisma), redis_config_change_publisher(None)).ok();
    let models = ModelRepository::new(
        Some(prisma),
        redis_config_change_publisher(None),
        None,
        stored_cipher(state),
    );
    let deployments = router_weights::deployments(state)
        .inspect_err(|error| {
            tracing::warn!(%error, "the configured deployments could not be indexed for key regeneration");
        })
        .ok();
    Parts {
        store,
        auth,
        prisma,
        models,
        deployments,
        registry,
        mcp_rows,
        alias_rule: sections.key_policy_fields.alias_rule(),
        invalidation,
    }
}

#[cfg_attr(test, mutants::skip)]
fn row_runtime<'deps>(
    collabs: &'deps Collaborators,
    store: &'deps PostgresStore,
    tasks: &'deps TaskTracker,
    cache: &'deps Arc<KeyCache>,
    prisma: PrismaClient<'deps>,
) -> Runtime<'deps> {
    let state = collabs.server.as_ref();
    let deadline = state.config.sections.database_failures.deadline_seconds;
    let tracker = Arc::new(DbLookupStallTracker {
        clock: DatabaseClock,
        last_hit: Mutex::new(None),
    });
    let dispatch = Arc::clone(&collabs.events);
    let rotated_events: Arc<dyn RotatedDelivery> = dispatch;
    Runtime {
        hooks: KeyHooks::default(),
        jwt: DatabaseJwtMappings {
            reader: store.clone(),
            default_deadline_seconds: deadline,
            tracker,
            tasks: tasks.clone(),
        },
        archive_clock: SystemArchiveClock,
        publish: PublishTasks::default(),
        groups: PostgresKeyMembership {
            client: Some(prisma),
        },
        events: SupervisedRotationEvents {
            tasks,
            delivery: rotated_events,
        },
        reads: limit_reads(
            state,
            store,
            tasks,
            Arc::new(GatewayOrgCache {
                cache: Arc::clone(cache),
            }),
        ),
    }
}

#[cfg_attr(test, mutants::skip)]
fn row_effects<'deps>(
    parts: &'deps Parts<'deps>,
    runtime: &'deps Runtime<'deps>,
    cipher: &'deps Arc<DbCipher>,
) -> ServerRotationEffects<
    'deps,
    OsNonces,
    TracingDiagnostics,
    RedisAuthPubSub,
    PostgresKeyMembership<'deps>,
    AuthInvalidation,
> {
    ServerRotationEffects {
        auth: parts.auth,
        reads: &runtime.reads,
        prisma: Some(parts.prisma),
        hooks: &runtime.hooks,
        cipher: cipher.as_ref(),
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        models: Some(&parts.models),
        configured: parts.deployments.as_ref().map(|set| &set.catalog),
        registry: parts.registry.as_slice(),
        alias_rule: parts.alias_rule.as_ref(),
        jwt: &runtime.jwt,
        store: parts.store,
        archive_clock: &runtime.archive_clock,
        invalidation: parts.invalidation,
        tasks: &runtime.publish,
        endpoint: None,
        groups: &runtime.groups,
        group_cache: parts.invalidation,
        events: &runtime.events,
    }
}
