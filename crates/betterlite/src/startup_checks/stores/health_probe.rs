use async_trait::async_trait;
use betterlite_db::auth_reconnect::probe::writer_select_one;
use betterlite_server::health_shared::error::SharedHealthError;
use betterlite_server::health_shared::probe::{SharedHealthProbe, SharedProbeCall};
use betterlite_server_management::health_cycle::endpoints::{HealthCheckResult, separate_results};
use betterlite_server_management::health_cycle::ports::{ProbeFailure, ProbeResponse};
use betterlite_server_management::health_cycle::probe::ProbeOutcome;
use betterlite_server_management::health_probe_settings::targeting::health_check_eligible;

use crate::deployment_sync::ports::DatabaseHandle;

const NO_DATABASE_MESSAGE: &str =
    "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys";

pub struct DatabaseHealthProbe {
    database: DatabaseHandle,
}

impl DatabaseHealthProbe {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10294 wires this fixed constructor
    pub const fn new(database: DatabaseHandle) -> Self {
        Self { database }
    }

    async fn probe_outcome(&self) -> ProbeOutcome {
        let Some(pool) = &self.database.store.pool else {
            return ProbeOutcome::Failed(ProbeFailure::internal(NO_DATABASE_MESSAGE.to_owned()));
        };
        match writer_select_one(pool).await {
            Ok(()) => ProbeOutcome::Healthy(ProbeResponse::default()),
            Err(error) => ProbeOutcome::Failed(ProbeFailure::internal(error.to_string())),
        }
    }
}

#[async_trait]
impl SharedHealthProbe for DatabaseHealthProbe {
    async fn probe(
        &self,
        call: SharedProbeCall<'_>,
    ) -> Result<HealthCheckResult, SharedHealthError> {
        let outcome = self.probe_outcome().await;
        let models = health_check_eligible(call.models, call.skip_disabled);
        let outcomes = vec![outcome; models.len()];
        Ok(separate_results(&models, &outcomes, call.details))
    }
}
