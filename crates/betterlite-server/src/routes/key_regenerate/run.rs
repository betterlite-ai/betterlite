use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::{GatewayOrgCache, OrgCache};
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::key_policy_fields::AliasRule;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::encryption_scan::DbCipher;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_mcp::server_record::MCPServer;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_info::access_support::team_lookup;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_policy_fields::hooks::KeyHooks;
use betterlite_server_management::key_regenerate::flow::regenerate_key;
use betterlite_server_management::key_regenerate::grants::ServerResourceGrants;
use betterlite_server_management::key_regenerate::ports::{
    DatabaseDeps, EarlyDeps, GrantContext, ResourceGrants,
};
use betterlite_server_management::key_regenerate::postgres::PostgresKeyRows;
use betterlite_server_management::key_rotation_write::effects::SupervisedRotationEvents;
use betterlite_server_management::key_rotation_write::server::ServerRotationEffects;
use betterlite_server_management::key_rotation_write::service::{RotationSettings, RotationTime};
use betterlite_server_management::key_rotation_write::token::SystemRandom;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use secrecy::ExposeSecret as _;
use tokio_util::task::TaskTracker;

use super::errors::plain_exception;
use super::events::RotatedSink;
use super::master::RotatingMaster;
use super::wiring::{Collaborators, KeyCache};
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
        tasks: call.tasks,
    };
    let master_key = state
        .config
        .general_settings
        .master_key
        .as_ref()
        .map(|secret| secret.expose_secret());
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
    let Call {
        tasks,
        auth,
        key,
        data,
        changed_by,
        ..
    } = call;
    let state = collabs.server.as_ref();
    let sections = &state.config.sections;
    let availability = Availability::default();
    let prisma = prisma_client(store, &availability);
    let rows = PostgresKeyRows { store };
    let teams = team_lookup(
        store,
        sections.database_failures.deadline_seconds,
        tasks.clone(),
    );
    let parts = row_parts(state, collabs, store, auth, prisma);
    let runtime = row_runtime(state, store, tasks, &collabs.cache, prisma);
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
        changed_by,
    };
    regenerate_key(early, Some(&database), key, data).await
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
    collabs: &'deps Collaborators,
    store: &'deps PostgresStore,
    auth: &'deps UserAPIKeyAuth,
    prisma: PrismaClient<'deps>,
) -> Parts<'deps> {
    let sections = &state.config.sections;
    let registry: Vec<&MCPServer> = Vec::new();
    let mcp_rows = mcp_table_store(prisma);
    Parts {
        store,
        auth,
        prisma,
        models: model_repository(state, prisma),
        deployments: deployment_set(state),
        registry,
        mcp_rows,
        alias_rule: sections.key_policy_fields.alias_rule(),
        invalidation: &collabs.invalidation,
    }
}

#[cfg_attr(test, mutants::skip)]
fn row_runtime<'deps>(
    state: &'deps ServerState,
    store: &'deps PostgresStore,
    tasks: &'deps TaskTracker,
    cache: &'deps Arc<KeyCache>,
    prisma: PrismaClient<'deps>,
) -> Runtime<'deps> {
    Runtime {
        hooks: KeyHooks::default(),
        jwt: jwt_mappings(state, store, tasks),
        archive_clock: SystemArchiveClock,
        publish: PublishTasks::default(),
        groups: PostgresKeyMembership {
            client: Some(prisma),
        },
        events: SupervisedRotationEvents {
            tasks,
            delivery: Arc::new(RotatedSink),
        },
        reads: limit_reads(state, store, tasks, cache),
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

#[cfg_attr(test, mutants::skip)]
fn model_repository<'deps>(
    state: &ServerState,
    prisma: PrismaClient<'deps>,
) -> ModelRepository<'deps> {
    ModelRepository::new(
        Some(prisma),
        redis_config_change_publisher(None),
        None,
        stored_cipher(state),
    )
}

#[cfg_attr(test, mutants::skip)]
fn deployment_set(state: &ServerState) -> Option<DeploymentSet> {
    DeploymentSet::from_config(&state.config)
        .inspect_err(|error| {
            tracing::warn!(%error, "the configured deployments could not be indexed for key regeneration");
        })
        .ok()
}

#[cfg_attr(test, mutants::skip)]
fn mcp_table_store(prisma: PrismaClient<'_>) -> Option<McpTableStore<'_>> {
    McpTableStore::new(Some(prisma), redis_config_change_publisher(None)).ok()
}

#[cfg_attr(test, mutants::skip)]
fn jwt_mappings(
    state: &ServerState,
    store: &PostgresStore,
    tasks: &TaskTracker,
) -> DatabaseJwtMappings {
    DatabaseJwtMappings {
        reader: store.clone(),
        default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        tracker: Arc::new(DbLookupStallTracker {
            clock: DatabaseClock,
            last_hit: Mutex::new(None),
        }),
        tasks: tasks.clone(),
    }
}

#[cfg_attr(test, mutants::skip)]
fn rotation_settings<'run>(
    state: &'run ServerState,
    randomness: &'run SystemRandom,
) -> RotationSettings<'run> {
    let sections = &state.config.sections;
    RotationSettings {
        config: &sections.key_rotation_write,
        upperbounds: sections
            .key_limit_policy
            .upperbound_key_generate_params
            .as_ref(),
        policy: &sections.key_access,
        randomness,
    }
}

#[cfg_attr(test, mutants::skip)]
fn rotation_time<'run>(
    state: &'run ServerState,
    database: &'run TimeZoneDatabase,
) -> RotationTime<'run> {
    RotationTime {
        now: Utc::now(),
        reset: &state.config.sections.budget_reset,
        timezone: None,
        database,
    }
}

// The no-database path answers 500 before any grant runs, so the flow's grant port is never reached.
struct NoResourceGrants;

#[async_trait]
impl ResourceGrants for NoResourceGrants {
    async fn mcp_servers(
        &self,
        _permission: Option<&mut JsonData>,
        _team: Option<&TeamFields>,
        _is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        Ok(())
    }

    async fn search_tools(&self, _grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        Ok(())
    }

    async fn vector_stores(&self, _grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        Ok(())
    }
}

#[cfg_attr(test, mutants::skip)]
fn stored_cipher(state: &ServerState) -> StoredCipher<OsNonces, TracingDiagnostics> {
    StoredCipher {
        settings: state.config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

// get_org_object and the caller's user and budget limits, over the shared gateway cache.
#[cfg_attr(test, mutants::skip)]
fn limit_reads(
    state: &ServerState,
    store: &PostgresStore,
    tasks: &TaskTracker,
    cache: &Arc<KeyCache>,
) -> PostgresKeyLimitReads {
    let deadline = state.config.sections.database_failures.deadline_seconds;
    let availability = Arc::new(Availability::default());
    let tracker = Arc::new(DbLookupStallTracker {
        clock: DatabaseClock,
        last_hit: Mutex::new(None),
    });
    let org_cache: Arc<dyn OrgCache> = Arc::new(GatewayOrgCache {
        cache: Arc::clone(cache),
    });
    let projects = OrgLookup {
        store: Some(Arc::new(DatabaseOrgStore {
            reader: store.clone(),
            writer: store.clone(),
            availability: Arc::clone(&availability),
            default_deadline_seconds: deadline,
            tracker: Arc::clone(&tracker),
            tasks: tasks.clone(),
        })),
        cache: org_cache,
        in_memory_ttl: 0.0,
    };
    let users = Arc::new(DatabaseUserStore {
        reader: store.clone(),
        writer: store.clone(),
        availability,
        default_deadline_seconds: deadline,
        tracker,
        tasks: tasks.clone(),
    });
    PostgresKeyLimitReads {
        store: store.clone(),
        projects,
        users,
        now: timestamp(),
    }
}

#[cfg_attr(test, mutants::skip)]
fn timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}
