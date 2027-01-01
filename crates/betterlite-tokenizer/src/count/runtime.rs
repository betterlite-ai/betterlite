use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_http::hub_oauth::clock::{HubClock, SystemHubClock};
use betterlite_http::hub_token::{HubTokenFileReader, HubTokenResolver, TokioHubTokenFileReader};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::reload::CatalogInput;
use betterlite_models::source::CatalogStore;
use tokio::time::Instant;

use crate::count::Counter;
use crate::count::error::CountError;
use crate::count::settings::Settings as CountSettings;
use crate::engine::Engine;
use crate::engine::error::EngineError;
use crate::engine::fetch::TiktokenFetcher;
use crate::engine::hub::HubDownloader;
use crate::engine::limits::{BlockingCounter, BuildJob, ConvertJob, CountJob, CountingService};
use crate::engine::selection::Selector;

const TOKEN_COUNT_CONCURRENCY: usize = 4;

// Fixed SDK sessions supply a catalog while the proxy shares its reloadable store.
pub fn runtime_counter<Source>(
    config: &Config,
    client: &Arc<ProxiedClient>,
    source: &Arc<Source>,
) -> Result<Counter, CountError>
where
    Source: CatalogInput,
{
    let model_cost = Arc::clone(source).into_store();
    let settings = CountSettings::from_config(&config.sections.token_counting);
    let limits = settings.encode_limits()?;
    let facility: Arc<dyn BlockingCounter> = Arc::new(InlineCounter);
    let service = Arc::new(CountingService::new(
        TOKEN_COUNT_CONCURRENCY,
        facility,
        limits,
    ));
    let selector = runtime_selector(config, client, &model_cost, &service);
    Ok(Counter::new(selector, service, model_cost, settings))
}

fn runtime_selector(
    config: &Config,
    client: &Arc<ProxiedClient>,
    model_cost: &Arc<CatalogStore>,
    service: &Arc<CountingService>,
) -> Arc<Selector> {
    let fetcher = Arc::new(TiktokenFetcher::new(
        Arc::clone(client),
        None,
        Arc::clone(service),
    ));
    Arc::new(Selector::new(
        fetcher,
        hub_downloader(config, client),
        Arc::clone(model_cost),
        Arc::clone(service),
        config
            .sections
            .tokenizer_engines
            .disable_hf_tokenizer_download,
    ))
}

fn hub_downloader(config: &Config, client: &Arc<ProxiedClient>) -> Arc<HubDownloader> {
    let hub = config.sections.huggingface_hub.clone();
    let reader: Arc<dyn HubTokenFileReader> = Arc::new(TokioHubTokenFileReader);
    let hub_clock: Arc<dyn HubClock> = Arc::new(SystemHubClock::default());
    let resolver = Arc::new(HubTokenResolver::new(
        hub.clone(),
        config.sections.huggingface_oidc.clone(),
        Arc::clone(client),
        reader,
        hub_clock,
    ));
    Arc::new(HubDownloader::new(
        Arc::new(hub),
        resolver,
        Arc::new(Instant::now),
    ))
}

// Vertex counts inside block_in_place; chat recovery counts on the request task like LiteLLM token_counter
struct InlineCounter;

#[async_trait]
impl BlockingCounter for InlineCounter {
    async fn count(&self, job: CountJob) -> Result<usize, EngineError> {
        job()
    }

    async fn build(&self, job: BuildJob) -> Result<Engine, EngineError> {
        job()
    }

    async fn convert(&self, job: ConvertJob) -> Result<Vec<u8>, EngineError> {
        job()
    }
}

mod tests;
