use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_db::resource_repository::model::ModelRepository;
use tokio::sync::Mutex;

use crate::model_reload::cache::{
    PublishedModel, ReconcileOutcome, ReloadFailure, ServingRouter, clear_cache,
};

// The reload a blocked-status write triggers: clear_cache() in LiteLLM, canned in behavior tests and the oracle helper.
#[async_trait]
pub trait WriteReload: Send {
    async fn reload_after_write(&mut self) -> ReconcileOutcome;
}

// This pod's clear_cache. No route state carries the serving router yet, so the write's reload sees none and
// clear_cache answers the empty outcome exactly as proxy_server does with llm_router None.
pub struct PodReload<'repository, 'db> {
    gate: Mutex<()>,
    repository: Option<&'repository ModelRepository<'db>>,
}

impl<'repository, 'db> PodReload<'repository, 'db> {
    // the route's object graph; no nextest test can hold a live repository and this pod's router is B841's seam
    #[cfg_attr(test, mutants::skip)]
    #[must_use]
    pub const fn new(repository: &'repository ModelRepository<'db>) -> Self {
        Self {
            gate: Mutex::const_new(()),
            repository: Some(repository),
        }
    }
}

#[async_trait]
impl WriteReload for PodReload<'_, '_> {
    // clear_cache's None-router answer, exercised only through a real route and a live repository
    #[cfg_attr(test, mutants::skip)]
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        clear_cache(&self.gate, None::<&mut ()>, self.repository).await
    }
}

// The empty router a pod with no serving deployments reloads: clear_cache only ever sees it as None here.
#[async_trait]
impl ServingRouter for () {
    #[cfg_attr(test, mutants::skip)]
    fn published_models(&self) -> Vec<PublishedModel> {
        Vec::new()
    }

    #[cfg_attr(test, mutants::skip)]
    fn delete_deployment(&mut self, _model_id: &str) {}

    #[cfg_attr(test, mutants::skip)]
    fn drop_strategy_routers(&mut self, _model_names: &BTreeSet<String>) {}

    #[cfg_attr(test, mutants::skip)]
    async fn reload(
        &mut self,
        _repository: &ModelRepository<'_>,
    ) -> Result<ReconcileOutcome, ReloadFailure> {
        Ok(ReconcileOutcome::default())
    }
}
