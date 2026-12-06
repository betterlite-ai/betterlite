use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::team_repository::repository::{
    TeamDatabase as RepositoryTeamDatabase, TeamRepository,
};
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::tool_spend::TokioPause;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_management::flow::DATABASE_MESSAGE;
use betterlite_server_management::key_policy_fields::KeyClock;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;

use super::cache::NoCache;
use super::effects::ProductionEffects;
use super::errors::exception_failure;
use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::key_create::caller::CreateCaller;
use crate::key_create::effects::{GeneratedDelivery, SupervisedCreateEvents};
use crate::key_create::server::ServerKeyCreateEffects;
use crate::key_create::service::{CreateRun, create_key};
use crate::key_create::settings::CreateSettings;
use crate::key_events::types::{GeneratedEvent, KeyEventCaller};
use crate::key_limit_policy::reads::PostgresKeyLimitReads;
use crate::key_persistence::settings::{KeyPersistenceSettings, KeyPersistenceState};
use crate::state::ServerState;

// The per-call collaborators: the writer, the pinned settings, the retry ports and the team and limit reads.
struct Locals<'deps> {
    store: &'deps PostgresStore,
    availability: Availability,
    deployments: Option<DeploymentSet>,
    settings: KeyPersistenceSettings,
    database_tz: TimeZoneDatabase,
    jitter: SystemJitter,
    sink: LoggedFailure,
    caller: CreateCaller,
    teams: TeamRepository<'deps>,
    reads: PostgresKeyLimitReads,
}

fn resolve_locals<'deps>(
    effects: &'deps ProductionEffects<'_>,
) -> Result<Locals<'deps>, CaughtFailure> {
    let Some(store) = effects.database else {
        return Err(exception_failure(DATABASE_MESSAGE.to_owned()));
    };
    Ok(Locals {
        store,
        availability: Availability::default(),
        deployments: DeploymentSet::from_config(&effects.state.config)
            .inspect_err(|error| {
                tracing::warn!(
                    error = %error,
                    "the configured deployments could not be indexed for key generation"
                );
            })
            .ok(),
        settings: KeyPersistenceSettings::from_config(&effects.state.config),
        database_tz: TimeZoneDatabase::from_env(),
        jitter: SystemJitter::try_new().map_err(|error| exception_failure(error.to_string()))?,
        sink: LoggedFailure,
        caller: CreateCaller::from_auth(effects.auth)
            .map_err(|error| exception_failure(error.to_string()))?,
        teams: TeamRepository {
            database: RepositoryTeamDatabase {
                db: store,
                writer_db: store,
            },
            use_writer: true,
        },
        reads: effects.limit_reads()?,
    })
}

pub(super) async fn run_create(
    effects: &ProductionEffects<'_>,
    data: &GenerateKeyRequest,
    team: Option<&LiteLLMTeamTableCachedObj>,
    changed_by: Option<&str>,
) -> Result<GenerateKeyResponse, CaughtFailure> {
    let locals = resolve_locals(effects)?;
    let prisma = PrismaClient {
        writer: locals.store,
        reader: locals.store,
        availability: &locals.availability,
    };
    let models = model_repository(prisma, stored_cipher(effects));
    let membership = PostgresKeyMembership {
        client: Some(prisma),
    };
    let cache = NoCache;
    let persistence = persistence_state(effects, &locals, &models, (&membership, &cache));
    let rows = McpTableStore::new(Some(prisma), redis_config_change_publisher(None)).ok();
    let create = create_effects(effects, &locals, prisma, &persistence, rows.as_ref());
    let events = create_events(effects);
    let run = CreateRun {
        settings: create_settings(effects.state, &locals.database_tz),
        caller: &locals.caller,
        principal: effects.principal,
        team,
        changed_by,
        now: Utc::now(),
        effects: &create,
        events: &events,
    };
    create_key(&run, data.clone())
        .await
        .map(|created| created.response)
        .map_err(CaughtFailure::from)
}

fn stored_cipher(effects: &ProductionEffects<'_>) -> StoredCipher<OsNonces, TracingDiagnostics> {
    StoredCipher {
        settings: effects.state.config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

fn model_repository<'graph>(
    prisma: PrismaClient<'graph>,
    cipher: StoredCipher<OsNonces, TracingDiagnostics>,
) -> ModelRepository<'graph> {
    ModelRepository::new(
        Some(prisma),
        redis_config_change_publisher(None),
        None,
        cipher,
    )
}

// The persistence inputs: the route's two borrowed collaborators travel as one pair, the rest comes from the locals.
fn persistence_state<'graph>(
    effects: &'graph ProductionEffects<'_>,
    locals: &'graph Locals<'_>,
    models: &'graph ModelRepository<'graph>,
    tables: (&'graph PostgresKeyMembership<'graph>, &'graph NoCache),
) -> KeyPersistenceState<'graph, PostgresKeyMembership<'graph>, NoCache> {
    KeyPersistenceState {
        database: Some(locals.store),
        models: Some(models),
        configured: locals.deployments.as_ref().map(|set| &set.catalog),
        membership: tables.0,
        cache: tables.1,
        settings: &locals.settings,
        ports: WritePorts {
            clock: &SystemWriteClock,
            jitter: &locals.jitter,
            pause: &TokioPause,
            sink: &locals.sink,
        },
        clock: KeyClock {
            now: Utc::now(),
            reset: &effects.state.config.sections.budget_reset,
            database: &locals.database_tz,
        },
    }
}

fn create_effects<'graph>(
    effects: &'graph ProductionEffects<'_>,
    locals: &'graph Locals<'_>,
    prisma: PrismaClient<'graph>,
    persistence: &'graph KeyPersistenceState<'graph, PostgresKeyMembership<'graph>, NoCache>,
    rows: Option<&'graph McpTableStore<'graph>>,
) -> ServerKeyCreateEffects<
    'graph,
    'graph,
    OsNonces,
    TracingDiagnostics,
    PostgresKeyMembership<'graph>,
    NoCache,
    McpTableStore<'graph>,
> {
    ServerKeyCreateEffects {
        prisma: Some(prisma),
        caller: &locals.caller,
        auth: effects.auth,
        teams: Some(&locals.teams),
        policy_hook: None,
        cipher: effects.cipher,
        clock: persistence.clock,
        persistence,
        random: &effects.cipher.nonces,
        reads: &locals.reads,
        orgs: &locals.reads.projects,
        registry: effects.registry,
        rows,
        unified: None,
    }
}

fn create_events<'graph>(effects: &'graph ProductionEffects<'_>) -> SupervisedCreateEvents<'graph> {
    SupervisedCreateEvents {
        tasks: effects.tasks,
        delivery: Arc::new(KeyEventLog),
    }
}

fn create_settings<'settings>(
    state: &'settings ServerState,
    database_tz: &'settings TimeZoneDatabase,
) -> CreateSettings<'settings> {
    let sections = &state.config.sections;
    CreateSettings {
        defaults: sections.key_create.default_key_generate_params.as_ref(),
        upperbounds: sections
            .key_limit_policy
            .upperbound_key_generate_params
            .as_ref(),
        budget_reset: &sections.budget_reset,
        database_tz,
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        key_access: &sections.key_access,
        minimum_custom_key_length: sections.auth_context_sources.minimum_custom_key_length,
        admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
        alias_rule: sections.key_policy_fields.alias_rule(),
    }
}

// the write retry's failure_handler: a failed key write is logged and never retried past its budget
struct LoggedFailure;

impl FailureSink for LoggedFailure {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!(
            call_type = event.call_type.as_str(),
            traceback = %event.traceback,
            duration = ?event.duration,
            "LiteLLM Prisma Client Exception: {}",
            event.error
        );
        Box::pin(async {})
    }
}

// async_key_generated_hook is scheduled off the request; the sinks themselves have no port in this tree yet.
struct KeyEventLog;

#[async_trait]
impl GeneratedDelivery for KeyEventLog {
    async fn deliver(
        self: Arc<Self>,
        _event: GeneratedEvent,
        _caller: KeyEventCaller,
        _changed_by: Option<String>,
    ) {
        tracing::debug!("no key event sink is configured for a generated key");
    }
}
