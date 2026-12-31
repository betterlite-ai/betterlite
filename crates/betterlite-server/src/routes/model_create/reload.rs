use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_server_management::model_block::reload::WriteReload;
use betterlite_server_management::model_reload::cache::{
    PublishedModel, ReconcileOutcome, ReloadFailure, ServingRouter, clear_cache,
};
use tokio::time::timeout;

use crate::state::shared::Shared;

mod tests;

const RELOAD_DEADLINE: Duration = Duration::from_secs(60);

pub(in crate::routes) struct SyncReload<'server> {
    shared: &'server Shared,
    patch: Option<&'server ModelRepository<'server>>,
}

impl<'server> SyncReload<'server> {
    pub(in crate::routes) fn prepare(
        shared: &'server Shared,
        patch: Option<&'server ModelRepository<'server>>,
    ) -> (Self, Option<CatalogHandle>) {
        let before = shared
            .router
            .get()
            .map(|router| CatalogHandle::new(router.catalog_snapshot()));
        (Self { shared, patch }, before)
    }
}

struct Serving<'server>(&'server Shared);

#[async_trait]
impl ServingRouter for Serving<'_> {
    fn published_models(&self) -> Vec<PublishedModel> {
        self.0.router.get().map_or_else(Vec::new, |router| {
            router
                .catalog_snapshot()
                .models
                .iter()
                .map(PublishedModel::from)
                .collect()
        })
    }

    fn delete_deployment(&mut self, model_id: &str) {
        self.0.model_sync.eviction.delete_deployment(model_id);
    }

    // The catalog delete already releases the exact tagged slot, preserving config siblings with the same name.
    fn drop_strategy_routers(&mut self, _names: &BTreeSet<String>) {}

    async fn reload(
        &mut self,
        _repository: &ModelRepository<'_>,
    ) -> Result<ReconcileOutcome, ReloadFailure> {
        Ok(self
            .0
            .model_sync
            .deployment_sync
            .add_deployment_locked()
            .await)
    }
}

#[async_trait]
impl WriteReload for SyncReload<'_> {
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        let gate = &self.shared.model_reconcile_lock;
        let reload = async {
            if let Some(repository) = self.patch {
                let mut router = self.shared.router.get().map(|_| Serving(self.shared));
                return clear_cache(gate, router.as_mut(), Some(repository)).await;
            }
            // Creation only adds deployments. The already-serving routers keep their state.
            let _guard = gate.lock().await;
            self.shared
                .model_sync
                .deployment_sync
                .add_deployment_locked()
                .await
        };
        let mut outcome = timeout(RELOAD_DEADLINE, reload).await.inspect_err(|elapsed| {
            tracing::warn!(%elapsed, "the router reload after a model write did not finish in time");
        }).unwrap_or_default();
        outcome.live_after.get_or_insert_with(|| {
            self.shared
                .router
                .get()
                .map_or_else(BTreeSet::new, |active| {
                    active.catalog_snapshot().id_index.keys().cloned().collect()
                })
        });
        outcome
    }
}
