use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::{GatewayOrgCache, OrgCache};
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::availability::Availability;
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

// One regeneration as regenerate_key_fn runs it, with every production collaborator behind the flow's ports.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn regenerate(
    collabs: &Collaborators,
    tasks: &TaskTracker,
    auth: &UserAPIKeyAuth,
    principal: &Principal,
    key: Option<&str>,
    data: Option<&mut RegenerateKeyRequest>,
    changed_by: Option<&str>,
) -> Result<GenerateKeyResponse, CaughtFailure> {
    let state = collabs.server.as_ref();
    let caller =
        CreateCaller::from_auth(auth).map_err(|error| plain_exception(&error.to_string()))?;
    let cipher = stored_cipher(state);
    let master = RotatingMaster {
        store: collabs.database.as_deref(),
        cipher: &cipher,
        environment: &state.shared.environment,
        tasks,
    };
    let master_key = state
        .config
        .general_settings
        .master_key
        .as_ref()
        .map(|secret| secret.expose_secret().as_str());
    let early = EarlyDeps {
        caller: &caller,
        principal,
        master: &master,
        master_key,
        has_database: collabs.database.is_some(),
    };
    let Some(store) = collabs.database.as_deref() else {
        return regenerate_key::<NoResourceGrants>(&early, None, key, data).await;
    };
    let sections = &state.config.sections;
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    let rows = PostgresKeyRows { store };
    let teams = team_lookup(
        store,
        sections.database_failures.deadline_seconds,
        tasks.clone(),
    );
    let models = ModelRepository::new(
        Some(prisma),
        redis_config_change_publisher(None),
        None,
        stored_cipher(state),
    );
    let deployments = DeploymentSet::from_config(&state.config)
        .inspect_err(|error| {
            tracing::warn!(%error, "the configured deployments could not be indexed for key regeneration");
        })
        .ok();
    let registry: Vec<&MCPServer> = Vec::new();
    let mcp_rows = McpTableStore::new(Some(prisma), redis_config_change_publisher(None)).ok();
    let grants = ServerResourceGrants {
        client: Some(prisma),
        registry: &collabs.registry,
        rows: mcp_rows.as_ref(),
    };
    let hooks = KeyHooks::default();
    let alias_rule = sections.key_policy_fields.alias_rule();
    let jwt = DatabaseJwtMappings {
        reader: store.clone(),
        default_deadline_seconds: sections.database_failures.deadline_seconds,
        tracker: Arc::new(DbLookupStallTracker {
            clock: DatabaseClock,
            last_hit: Mutex::new(None),
        }),
        tasks: tasks.clone(),
    };
    let archive_clock = SystemArchiveClock;
    let publish = PublishTasks::default();
    let endpoint: Option<&Arc<RedisAuthPubSub>> = None;
    let groups = PostgresKeyMembership {
        client: Some(prisma),
    };
    let events = SupervisedRotationEvents {
        tasks,
        delivery: Arc::new(RotatedSink),
    };
    let reads = limit_reads(state, store, tasks, &collabs.cache);
    let effects = ServerRotationEffects {
        auth,
        reads: &reads,
        prisma: Some(prisma),
        hooks: &hooks,
        cipher: &cipher,
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        models: Some(&models),
        configured: deployments.as_ref().map(|set| &set.catalog),
        registry: registry.as_slice(),
        alias_rule: alias_rule.as_ref(),
        jwt: &jwt,
        store,
        archive_clock: &archive_clock,
        invalidation: &collabs.invalidation,
        tasks: &publish,
        endpoint,
        groups: &groups,
        group_cache: &collabs.invalidation,
        events: &events,
    };
    let policy = &sections.key_access;
    let randomness = SystemRandom;
    let settings = RotationSettings {
        config: &sections.key_rotation_write,
        upperbounds: sections
            .key_limit_policy
            .upperbound_key_generate_params
            .as_ref(),
        policy,
        randomness: &randomness,
    };
    let database_tz = TimeZoneDatabase::from_env();
    let time = RotationTime {
        now: Utc::now(),
        reset: &sections.budget_reset,
        timezone: None,
        database: &database_tz,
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
    regenerate_key(&early, Some(&database), key, data).await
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
