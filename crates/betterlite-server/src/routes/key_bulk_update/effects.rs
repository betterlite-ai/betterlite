use super::run::UNAVAILABLE;
use super::{events::Diagnostics, run::Executor};
use crate::{cost_estimate_route::deployments::DeploymentSet, state::auth_key_lookup::Slot};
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
    let deployments =
        DeploymentSet::from_config(&executor.state.config).map_err(|_source| UNAVAILABLE)?;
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
    let publish = PublishTasks::default();
    let groups = PostgresKeyMembership {
        client: deps.client,
    };
    let events = SupervisedUpdateEvents {
        tasks: executor.call.tasks,
        delivery: Arc::clone(executor.call.delivery),
    };
    let effects = ServerEffects {
        store: &executor.services.store,
        writes: &writes,
        cipher: &cipher,
        clock: KeyClock {
            now: deps.clocks.reset_now,
            reset: deps.reset,
            database: deps.timezones,
        },
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        models: Some(&models),
        configured: Some(&deployments.catalog),
        registry: &[],
        invalidation: composed.invalidation.as_ref(),
        tasks: &publish,
        endpoint: None::<&Arc<RedisAuthPubSub>>,
        groups: &groups,
        group_cache: composed.invalidation.as_ref(),
        events: &events,
    };
    executor.with_runtime(deps, teams, &effects).await
}
