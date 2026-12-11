use super::run::UNAVAILABLE;
use super::{events::Diagnostics, run::Executor};
use crate::{cost_estimate_route::deployments::DeploymentSet, state::auth_key_lookup::Slot};
use betterlite_auth::{
    auth_invalidation::AuthInvalidation,
    auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks},
};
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
impl Executor<'_> {
    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn with_models(
        &self,
        deps: &PatchDeps<'_>,
        teams: &TeamServices<'_>,
    ) -> Result<BulkUpdateKeyResponse, BulkError> {
        let models = ModelRepository::new(
            deps.client,
            redis_config_change_publisher(None),
            None,
            StoredCipher {
                settings: self.state.config.general_settings.cipher.clone(),
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
        );
        let deployments =
            DeploymentSet::from_config(&self.state.config).map_err(|_source| UNAVAILABLE)?;
        self.with_writes(deps, teams, (&models, &deployments)).await
    }

    #[cfg_attr(test, mutants::skip)]
    async fn with_writes(
        &self,
        deps: &PatchDeps<'_>,
        teams: &TeamServices<'_>,
        models: (&ModelRepository<'_>, &DeploymentSet),
    ) -> Result<BulkUpdateKeyResponse, BulkError> {
        let cipher = StoredCipher {
            settings: self.state.config.general_settings.cipher.clone(),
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
        let composed = Slot::composed(&self.state.auth_key_lookup).ok_or(UNAVAILABLE)?;
        let publish = PublishTasks::default();
        self.with_effects(
            deps,
            teams,
            (&cipher, &writes, &publish),
            (models, composed.invalidation.as_ref()),
        )
        .await
    }

    #[cfg_attr(test, mutants::skip)]
    async fn with_effects(
        &self,
        deps: &PatchDeps<'_>,
        teams: &TeamServices<'_>,
        ports: EffectPorts<'_>,
        views: EffectViews<'_>,
    ) -> Result<BulkUpdateKeyResponse, BulkError> {
        let groups = PostgresKeyMembership {
            client: deps.client,
        };
        let events = SupervisedUpdateEvents {
            tasks: self.call.tasks,
            delivery: Arc::clone(self.call.delivery),
        };
        let effects = ServerEffects {
            store: &self.services.store,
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
            models: Some(views.0.0),
            configured: Some(&views.0.1.catalog),
            registry: &[],
            invalidation: views.1,
            tasks: ports.2,
            endpoint: None::<&Arc<RedisAuthPubSub>>,
            groups: &groups,
            group_cache: views.1,
            events: &events,
        };
        self.with_runtime(deps, teams, &effects).await
    }
}
type EffectPorts<'a> = (
    &'a StoredCipher<OsNonces, TracingDiagnostics>,
    &'a WritePorts<'a>,
    &'a PublishTasks,
);
type EffectViews<'a> = (
    (&'a ModelRepository<'a>, &'a DeploymentSet),
    &'a AuthInvalidation,
);
