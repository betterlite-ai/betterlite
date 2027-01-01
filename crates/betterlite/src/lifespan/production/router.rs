use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::Config;
use betterlite_context::dynamic_logging_cache::{Clock, lookup_marked, store_marked};
use betterlite_context::local_ttl_cache::LocalTtlCache;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::compatible_models::{ModelList, ModelListCache};
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_router::deployment_model_info::refresh::{RefreshContext, refresh_model_info};
use tokio::task::JoinSet;

use super::{IN_MEMORY_CACHE_KIB, ProductionStartup};
use crate::job_scheduler::{BoxFuture, JobFn};
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{Env, StepResult};

struct CacheInner {
    markers: Option<LocalTtlCache>,
    values: BTreeMap<String, ModelList>,
}

pub(super) struct SharedModelListCache(Mutex<CacheInner>);
impl SharedModelListCache {
    pub(super) fn with_clock(clock: Clock) -> Self {
        let markers = LocalTtlCache::with_clock(None, None, None, IN_MEMORY_CACHE_KIB, clock).ok();
        let values = BTreeMap::new();
        Self(Mutex::new(CacheInner { markers, values }))
    }
}
impl Default for SharedModelListCache {
    fn default() -> Self {
        let clock: Clock = Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64()
        });
        Self::with_clock(clock)
    }
}
impl ModelListCache for SharedModelListCache {
    fn get(&self, key: &str) -> Option<ModelList> {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let CacheInner { markers, values } = &mut *inner;
        let cache = markers.as_mut()?;
        let result = lookup_marked(cache, values, key);
        drop(inner);
        result.ok()?.0
    }

    fn set(&self, key: &str, list: ModelList, ttl: Duration) {
        let cache_key = key.to_owned();
        let seconds = ttl.as_secs_f64();
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let CacheInner { markers, values } = &mut *inner;
        let Some(cache) = markers.as_mut() else {
            return;
        };
        let result = store_marked(cache, values, cache_key, list, Some(seconds));
        drop(inner);
        if let Err(error) = result {
            tracing::debug!(%error, "the model list cache rejected an entry");
        }
    }
}
async fn resolved_http_client(
    steps: &ProductionStartup,
    cfg: &Config,
    env: &Env,
) -> StepResult<Arc<ProxiedClient>> {
    let installed = {
        let slot = &steps.resources;
        let held = slot.lock().unwrap_or_else(PoisonError::into_inner);
        held.http_client.clone()
    };
    if let Some(client) = installed {
        return Ok(client);
    }
    let trust = cfg.litellm_settings.proxy_trust;
    let environment = proxy_environment(env);
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || -> StepResult<Arc<ProxiedClient>> {
        let policy = Arc::new(
            ProxyPolicy::resolve(&trust, &environment)
                .map_err(|error| StepError::new("router_refresh", error))?,
        );
        let outbound = ProxiedClient::outbound(&policy)
            .map_err(|error| StepError::new("router_refresh", error))?;
        Ok(Arc::new(outbound))
    });
    let Some(joined) = tasks.join_next().await else {
        return Err(StepError::new(
            "router_refresh",
            io::Error::other("the outbound client builder did not run"),
        ));
    };
    joined.map_err(|error| StepError::new("router_refresh", error))?
}

pub(super) async fn router_refresh(
    steps: &ProductionStartup,
    cfg: &Config,
    env: &Env,
) -> StepResult<Option<JobFn>> {
    let client = resolved_http_client(steps, cfg, env).await?;
    let slot = &steps.resources;
    let resources = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let router_handle = Arc::clone(&resources.router);
    let credential_source = Arc::clone(&resources.credentials);
    let model_cache = Arc::clone(&resources.model_list_cache);
    drop(resources);
    let refresh: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
        let active_router = Arc::clone(&router_handle);
        let source = Arc::clone(&credential_source);
        let cache = Arc::clone(&model_cache);
        let http_client = Arc::clone(&client);
        Box::pin(async move {
            let Some(active) = active_router.get() else {
                return;
            };
            let catalogs: CatalogHandle = CatalogHandle::new(active.catalog_snapshot());
            let cost_snapshot = active.lookup.model_cost.load();
            let resolution = active.lookup.resolution(&cost_snapshot);
            let credentials = source();
            let context = RefreshContext {
                catalogs: &catalogs,
                discovery: &active.discovery,
                credentials: &credentials,
                resolution: &resolution,
                invalidation: &active.group_info,
                client: &http_client,
                model_list_cache: cache.as_ref(),
            };
            refresh_model_info(&context).await;
        })
    });
    Ok(Some(refresh))
}

pub(super) fn proxy_environment(env: &Env) -> Env {
    env.iter()
        .filter(|(name, _)| {
            matches!(
                name.as_str(),
                "AIOHTTP_TRUST_ENV"
                    | "DISABLE_AIOHTTP_TRUST_ENV"
                    | "HOME"
                    | "NETRC"
                    | "REQUEST_METHOD"
            ) || matches!(
                name.to_ascii_lowercase().as_str(),
                "http_proxy" | "https_proxy" | "all_proxy" | "no_proxy"
            )
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}
