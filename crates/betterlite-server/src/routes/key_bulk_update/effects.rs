use super::run::UNAVAILABLE;
use super::{events::Diagnostics, run::Executor};
use crate::routing::router_weights;
use crate::{cost_estimate_route::deployments::DeploymentSet, state::auth_key_lookup::Slot};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_db::{
    key_user_writes::{WritePorts, retry::SystemWriteClock},
    migration_ledger::lock::SystemJitter,
    resource_repository::model::ModelRepository,
    tool_spend::TokioPause,
};
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher, diagnostics::TracingDiagnostics};
use betterlite_server_base::key_fields::bulk::BulkUpdateKeyResponse;
use betterlite_server_management::{
    access_group_sync::key::postgres::PostgresKeyMembership,
    key_bulk_update::error::BulkError,
    key_patch_policy::deps::PatchDeps,
    key_policy_fields::KeyClock,
    key_update_write::{
        effects::SupervisedUpdateEvents, server::ServerEffects, teams::TeamServices,
    },
};
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(super) async fn with_models(
    executor: &Executor<'_>,
    deps: &PatchDeps<'_>,
    teams: &TeamServices<'_>,
) -> Result<BulkUpdateKeyResponse, BulkError> {
    let models = ModelRepository::new(
        deps.client,
        redis_config_change_publisher(None),
        None,
        StoredCipher {
            settings: executor.state.config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
    );
    let deployments = router_weights::deployments(executor.state).map_err(|_source| UNAVAILABLE)?;
    with_ports(executor, deps, teams, (&models, &deployments)).await
}

#[cfg_attr(test, mutants::skip)]
async fn with_ports(
    executor: &Executor<'_>,
    deps: &PatchDeps<'_>,
    teams: &TeamServices<'_>,
    models: (&ModelRepository<'_>, &DeploymentSet),
) -> Result<BulkUpdateKeyResponse, BulkError> {
    let cipher = StoredCipher {
        settings: executor.state.config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    let jitter = SystemJitter::try_new().map_err(|_source| UNAVAILABLE)?;
    let writes = WritePorts {
        clock: &SystemWriteClock,
        jitter: &jitter,
        pause: &TokioPause,
        sink: &Diagnostics,
    };
    let composed = Slot::composed(&executor.state.auth_key_lookup).ok_or(UNAVAILABLE)?;
    let ports = (&cipher, &writes);
    let views = (models.0, models.1, composed.invalidation.as_ref());
    with_effects(executor, deps, teams, ports, views).await
}

#[cfg_attr(test, mutants::skip)]
async fn with_effects(
    executor: &Executor<'_>,
    deps: &PatchDeps<'_>,
    teams: &TeamServices<'_>,
    ports: (&StoredCipher<OsNonces, TracingDiagnostics>, &WritePorts<'_>),
    views: (&ModelRepository<'_>, &DeploymentSet, &AuthInvalidation),
) -> Result<BulkUpdateKeyResponse, BulkError> {
    let publish = PublishTasks::default();
    let groups = PostgresKeyMembership {
        client: deps.client,
    };
    let events = SupervisedUpdateEvents {
        tasks: executor.call.tasks,
        delivery: Arc::clone(executor.call.delivery),
    };
    let effects = ServerEffects {
        store: &executor.services.stores.writer,
        writes: ports.1,
        cipher: ports.0,
        clock: KeyClock {
            now: deps.clocks.reset_now,
            reset: deps.reset,
            database: deps.timezones,
        },
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        models: Some(views.0),
        configured: Some(&views.1.catalog),
        registry: &[],
        invalidation: views.2,
        tasks: &publish,
        endpoint: None::<&Arc<RedisAuthPubSub>>,
        groups: &groups,
        group_cache: views.2,
        events: &events,
    };
    executor.with_runtime(deps, teams, &effects).await
}
