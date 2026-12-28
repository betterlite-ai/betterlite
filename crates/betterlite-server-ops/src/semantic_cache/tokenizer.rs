use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_http::hub_oauth::clock::SystemHubClock;
use betterlite_http::hub_token::{HubTokenResolver, TokioHubTokenFileReader};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_tokenizer::engine::Engine;
use betterlite_tokenizer::engine::error::EngineError;
use betterlite_tokenizer::engine::fetch::TiktokenFetcher;
use betterlite_tokenizer::engine::hub::HubDownloader;
use betterlite_tokenizer::engine::limits::{
    BlockingCounter, BuildJob, ConvertJob, CountJob, CountingService, EncodeLimits,
};
use betterlite_tokenizer::engine::selection::Selector;
use tokio::task::JoinSet;
use tokio::time::Instant;

pub(super) struct Worker;

async fn run_job<T, Job>(job: Job) -> Result<T, EngineError>
where
    T: Send + 'static,
    Job: FnOnce() -> T + Send + 'static,
{
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(job);
    match tasks.join_next().await {
        Some(Ok(answer)) => Ok(answer),
        Some(Err(_)) | None => Err(EngineError::PoolClosed),
    }
}

#[async_trait]
impl BlockingCounter for Worker {
    async fn count(&self, job: CountJob) -> Result<usize, EngineError> {
        run_job(job).await?
    }
    async fn build(&self, job: BuildJob) -> Result<Engine, EngineError> {
        run_job(job).await?
    }
    async fn convert(&self, job: ConvertJob) -> Result<Vec<u8>, EngineError> {
        run_job(job).await?
    }
}

#[must_use]
pub fn selector(client: &ProxiedClient, config: Option<&Config>) -> Arc<Selector> {
    let http = Arc::new(client.clone());
    let sections = config.map(|settings| &settings.sections);
    let hub = sections
        .map(|section| section.huggingface_hub.clone())
        .unwrap_or_default();
    let engine = sections
        .map(|section| section.tokenizer_engines.clone())
        .unwrap_or_default();
    let resolver = HubTokenResolver::new(
        hub.clone(),
        sections
            .map(|section| section.huggingface_oidc.clone())
            .unwrap_or_default(),
        Arc::clone(&http),
        Arc::new(TokioHubTokenFileReader),
        Arc::new(SystemHubClock::default()),
    );
    let downloader = HubDownloader::new(Arc::new(hub), Arc::new(resolver), Arc::new(Instant::now));
    let service = Arc::new(CountingService::new(
        engine.max_concurrent_counts,
        Arc::new(Worker),
        EncodeLimits::default(),
    ));
    let fetch = TiktokenFetcher::new(http, engine.custom_tiktoken_cache_dir, Arc::clone(&service));
    Arc::new(Selector::new(
        Arc::new(fetch),
        Arc::new(downloader),
        BundledCatalog::default().get(),
        service,
        engine.disable_hf_tokenizer_download,
    ))
}
