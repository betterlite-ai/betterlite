use crate::routing::router_weights;
use std::sync::Arc;

use crate::state::auth_key_lookup::{Composed, Slot};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_limit_policy::reads::PostgresKeyLimitReads;
use betterlite_server_management::key_update::changed_by::changed_by;
use betterlite_server_management::key_update_write::effects::SupervisedUpdateEvents;
use betterlite_server_management::python_hooks::PythonHooks;
use chrono::Utc;
use tokio_util::task::TaskTracker;

use super::checks::Checks;
use super::effects::ProductionEffects;
use super::events;
use super::support::NoOrgCache;
use super::wiring::{LoadedHooks, UpdateState};
use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::routes::key_regenerate::wiring::{empty_registry, limit_reads, stored_cipher};

pub(super) struct UpdateCall<'call> {
    pub(super) state: &'call UpdateState,
    pub(super) auth: &'call UserAPIKeyAuth,
    pub(super) principal: &'call Principal,
    pub(super) caller: &'call CreateCaller,
    pub(super) tasks: &'call TaskTracker,
    pub(super) python: &'call Arc<PythonHooks>,
    pub(super) changed_by: Option<&'call str>,
}

pub(super) struct UpdateContext<'deps> {
    pub(super) composed: Option<Arc<Composed>>,
    pub(super) prisma: Option<PrismaClient<'deps>>,
    pub(super) cipher: StoredCipher<OsNonces, TracingDiagnostics>,
    pub(super) registry: SharedRegistry,
    pub(super) mcp_rows: Option<McpTableStore<'deps>>,
    pub(super) models: Option<ModelRepository<'deps>>,
    pub(super) deployments: Option<DeploymentSet>,
    pub(super) reads: Option<PostgresKeyLimitReads>,
    pub(super) hooks: Arc<LoadedHooks>,
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn build_context<'deps>(
    state: &'deps UpdateState,
    python: &Arc<PythonHooks>,
    tasks: &TaskTracker,
    availability: &'deps Availability,
) -> UpdateContext<'deps> {
    let composed = Slot::composed(&state.server.auth_key_lookup);
    let prisma = state.database.as_deref().map(|store| PrismaClient {
        writer: store,
        reader: store,
        availability,
    });
    let cipher = stored_cipher(state.server.as_ref());
    let registry = empty_registry();
    let mcp_rows = prisma.and_then(|client| {
        McpTableStore::new(Some(client), redis_config_change_publisher(None)).ok()
    });
    let models = prisma.map(|client| {
        ModelRepository::new(
            Some(client),
            redis_config_change_publisher(None),
            None,
            stored_cipher(state.server.as_ref()),
        )
    });
    let deployments = router_weights::deployments(&state.server)
        .inspect_err(|error| tracing::warn!(%error, "the configured deployments could not be indexed for a key update"))
        .ok();
    let reads = state
        .database
        .as_deref()
        .map(|store| limit_reads(state.server.as_ref(), store, tasks, Arc::new(NoOrgCache)));
    let hooks = state.loaded_hooks(python).await;
    UpdateContext {
        composed,
        prisma,
        cipher,
        registry,
        mcp_rows,
        models,
        deployments,
        reads,
        hooks,
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn build_checks<'deps>(
    state: &'deps UpdateState,
    context: &'deps UpdateContext<'deps>,
) -> Checks<'deps> {
    Checks {
        store: state.database.as_deref(),
        teams: &state.teams,
        access: state.access.as_ref(),
        reads: context.reads.as_ref(),
        prisma: context.prisma,
        registry: &context.registry,
        mcp_rows: context.mcp_rows.as_ref(),
        aliases: state
            .server
            .config
            .sections
            .pre_call
            .model_alias_map
            .clone(),
        max_recurse_depth: state.server.auth_model_patterns.max_recurse_depth,
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn build_effects<'deps, 'call>(
    call: &'deps UpdateCall<'call>,
    context: &'deps UpdateContext<'deps>,
    checks: &'deps Checks<'deps>,
) -> ProductionEffects<'deps>
where
    'call: 'deps,
{
    ProductionEffects {
        state: call.state.server.as_ref(),
        store: call.state.database.as_deref(),
        prisma: context.prisma,
        caller: call.caller,
        auth: call.auth,
        principal: call.principal,
        checks,
        hooks: &context.hooks.hooks,
        hook_error: context.hooks.error.as_ref(),
        composed: context.composed.as_deref(),
        cipher: &context.cipher,
        models: context.models.as_ref(),
        deployments: context.deployments.as_ref(),
        general: &call.state.general,
        now: Utc::now(),
        changed_by: changed_by(call.caller.user_id.as_deref(), call.changed_by),
        zones: &call.state.zones,
        alias_rule: call
            .state
            .server
            .config
            .sections
            .key_policy_fields
            .alias_rule(),
        events: call
            .state
            .database
            .as_deref()
            .map(|_store| SupervisedUpdateEvents {
                tasks: call.tasks,
                delivery: Arc::new(events::configured(&call.state.server)),
            }),
    }
}
