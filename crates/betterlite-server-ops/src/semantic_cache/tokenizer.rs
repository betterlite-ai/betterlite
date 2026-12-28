use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_http::hub_oauth::clock::SystemHubClock;
use betterlite_http::hub_token::{HubTokenResolver, TokioHubTokenFileReader};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_tokenizer::engine::error::EngineError;
use betterlite_tokenizer::engine::fetch::TiktokenFetcher;
use betterlite_tokenizer::engine::hub::HubDownloader;
use betterlite_tokenizer::engine::limits::{
    BlockingCounter, BuildJob, ConvertJob, CountJob, CountingService, EncodeLimits,
};
use betterlite_tokenizer::engine::selection::Selector;
use betterlite_tokenizer::engine::tiktoken::{Encoding, TiktokenEngine};
use betterlite_tokenizer::engine::{Engine, assets};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::embedder::CallError;

pub(super) struct Worker;

async fn run_job<T, Job>(job: Job, permit: Option<OwnedSemaphorePermit>) -> Result<T, EngineError>
where
    T: Send + 'static,
    Job: FnOnce() -> T + Send + 'static,
{
    let mut jobs = JoinSet::new();
    // Tokio cannot abort a blocking job once it has started.
    // Keep its permit in the worker until the job returns.
    jobs.spawn_blocking(move || {
        let _held = permit;
        job()
    });
    match jobs.join_next().await {
        Some(Ok(result)) => Ok(result),
        Some(Err(_error)) | None => Err(EngineError::PoolClosed),
    }
}

pub struct EmbeddingTokens {
    permits: Arc<Semaphore>,
    cached: OnceCell<Engine>,
}

impl Default for EmbeddingTokens {
    fn default() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(4)),
            cached: OnceCell::new(),
        }
    }
}

impl EmbeddingTokens {
    pub(super) async fn run<T, Job>(&self, job: Job) -> Result<T, EngineError>
    where
        T: Send + 'static,
        Job: FnOnce() -> T + Send + 'static,
    {
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_error| EngineError::PoolClosed)?;
        run_job(job, Some(permit)).await
    }

    pub(super) async fn encoding(&self) -> Result<&Engine, CallError> {
        self.cached
            .get_or_try_init(|| async { self.run(build_encoding).await.map_err(Box::new)? })
            .await
    }
}

fn build_encoding() -> Result<Engine, CallError> {
    let encoding = Encoding::Cl100kBase;
    let data = assets::bundled(encoding).ok_or(CallError::Vocabulary)?;
    let engine = TiktokenEngine::from_bpe_file(encoding, &data).map_err(Box::new)?;
    Ok(Engine::Tiktoken(Arc::new(engine)))
}

#[async_trait]
impl BlockingCounter for Worker {
    async fn count(&self, job: CountJob) -> Result<usize, EngineError> {
        run_job(job, None).await?
    }
    async fn build(&self, job: BuildJob) -> Result<Engine, EngineError> {
        run_job(job, None).await?
    }
    async fn convert(&self, job: ConvertJob) -> Result<Vec<u8>, EngineError> {
        run_job(job, None).await?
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
