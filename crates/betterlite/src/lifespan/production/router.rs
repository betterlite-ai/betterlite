use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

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

const MODEL_LIST_CACHE_LIMIT: usize = 256;

#[derive(Default)]
pub(super) struct SharedModelListCache {
    entries: Mutex<Vec<(String, Instant, ModelList)>>,
}

impl SharedModelListCache {
    pub(super) fn get_at(&self, key: &str, now: Instant) -> Option<ModelList> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let (_stored, expires, list) = entries
            .iter()
            .find(|(stored, _expires, _list)| stored.as_str() == key)?;
        let cached = (*expires > now).then(|| list.clone());
        drop(entries);
        cached
    }

    pub(super) fn set_at(&self, key: &str, list: ModelList, ttl: Duration, now: Instant) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|(stored, expires, _list)| *expires > now && stored.as_str() != key);
        let oldest = entries
            .iter()
            .enumerate()
            .min_by_key(|(_index, (_stored, expires, _list))| *expires)
            .map(|(index, _entry)| index);
        if entries.len() >= MODEL_LIST_CACHE_LIMIT
            && let Some(index) = oldest
        {
            entries.swap_remove(index);
        }
        let expires = now.checked_add(ttl).unwrap_or(now);
        entries.push((key.to_owned(), expires, list));
    }
}

impl ModelListCache for SharedModelListCache {
    fn get(&self, key: &str) -> Option<ModelList> {
        self.get_at(key, Instant::now())
    }

    fn set(&self, key: &str, list: ModelList, ttl: Duration) {
        self.set_at(key, list, ttl, Instant::now());
    }
}

pub(super) fn router_refresh(
    steps: &ProductionStartup,
    cfg: &Config,
    env: &Env,
) -> StepResult<Option<JobFn>> {
    let resolved = ProxyPolicy::resolve(&cfg.litellm_settings.proxy_trust, env)
        .map_err(|error| StepError::new("router_refresh", error))?;
    let policy = Arc::new(resolved);
    let outbound = ProxiedClient::outbound(&policy)
        .map_err(|error| StepError::new("router_refresh", error))?;
    let client = Arc::new(outbound);
    let router_handle = Arc::clone(&steps.router.lock().unwrap_or_else(PoisonError::into_inner));
    let credential_source = Arc::clone(&steps.creds.lock().unwrap_or_else(PoisonError::into_inner));
    let model_cache = Arc::clone(&steps.models.lock().unwrap_or_else(PoisonError::into_inner));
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
            let resolution = active.lookup.resolution();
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
