use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::compatible_models::{ModelList, ModelListCache};
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_router::deployment_model_info::refresh::{RefreshContext, refresh_model_info};

use super::ProductionStartup;
use crate::job_scheduler::{BoxFuture, JobFn};
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{Env, StepResult};

struct NoModelListCache;

impl ModelListCache for NoModelListCache {
    fn get(&self, _key: &str) -> Option<ModelList> {
        None
    }

    fn set(&self, _key: &str, _list: ModelList, _ttl: Duration) {}
}

pub(super) fn router_refresh(
    steps: &ProductionStartup,
    cfg: &Config,
    env: &Env,
) -> StepResult<Option<JobFn>> {
    let policy = Arc::new(
        ProxyPolicy::resolve(&cfg.litellm_settings.proxy_trust, env)
            .map_err(|error| StepError::new("router_refresh", error))?,
    );
    let router = Arc::clone(&steps.router.lock().unwrap_or_else(PoisonError::into_inner));
    let refresh: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
        let active_router = Arc::clone(&router);
        let outbound_policy = Arc::clone(&policy);
        Box::pin(async move {
            let Some(active) = active_router.get() else {
                return;
            };
            let Ok(client) = ProxiedClient::outbound(&outbound_policy) else {
                tracing::warn!("the model info refresh could not build its HTTP client");
                return;
            };
            let catalogs: CatalogHandle = CatalogHandle::new(active.catalog_snapshot());
            let resolution = active.lookup.resolution();
            let credentials = CredentialSnapshot::default();
            let cache = NoModelListCache;
            let context = RefreshContext {
                catalogs: &catalogs,
                discovery: &active.discovery,
                credentials: &credentials,
                resolution: &resolution,
                invalidation: &active.group_info,
                client: &client,
                model_list_cache: &cache,
            };
            refresh_model_info(&context).await;
        })
    });
    Ok(Some(refresh))
}
