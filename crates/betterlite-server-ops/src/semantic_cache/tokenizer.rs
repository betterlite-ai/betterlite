use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::huggingface_hub::Settings;
use betterlite_config::sections::huggingface_oidc::Settings as OidcSettings;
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

async fn run_job<T: Send + 'static>(
    job: Box<dyn FnOnce() -> Result<T, EngineError> + Send>,
) -> Result<T, EngineError> {
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(job);
    jobs.join_next()
        .await
        .and_then(Result::ok)
        .ok_or(EngineError::PoolClosed)?
}

#[async_trait]
impl BlockingCounter for Worker {
    async fn count(&self, job: CountJob) -> Result<usize, EngineError> {
        run_job(job).await
    }
    async fn build(&self, job: BuildJob) -> Result<Engine, EngineError> {
        run_job(job).await
    }
    async fn convert(&self, job: ConvertJob) -> Result<Vec<u8>, EngineError> {
        run_job(job).await
    }
}

pub(super) fn selector(client: &ProxiedClient) -> Arc<Selector> {
    let http = Arc::new(client.clone());
    let hub = Settings::default();
    let resolver = HubTokenResolver::new(
        hub.clone(),
        OidcSettings::default(),
        Arc::clone(&http),
        Arc::new(TokioHubTokenFileReader),
        Arc::new(SystemHubClock::default()),
    );
    let downloader = HubDownloader::new(Arc::new(hub), Arc::new(resolver), Arc::new(Instant::now));
    let service = Arc::new(CountingService::new(
        4,
        Arc::new(Worker),
        EncodeLimits::default(),
    ));
    let fetch = TiktokenFetcher::new(http, None, Arc::clone(&service));
    Arc::new(Selector::new(
        Arc::new(fetch),
        Arc::new(downloader),
        BundledCatalog::default().get(),
        service,
        false,
    ))
}
