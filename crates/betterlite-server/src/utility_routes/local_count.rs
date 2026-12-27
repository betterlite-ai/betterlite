use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_http::hub_oauth::clock::{HubClock, SystemHubClock};
use betterlite_http::hub_token::{HubTokenFileReader, HubTokenResolver, TokioHubTokenFileReader};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{SelectedTokenizer, TextInput, TokenRequest};
use betterlite_tokenizer::count::settings::Settings as CountSettings;
use betterlite_tokenizer::count::text::{Counted, Texter};
use betterlite_tokenizer::engine::Engine;
use betterlite_tokenizer::engine::error::EngineError;
use betterlite_tokenizer::engine::fetch::TiktokenFetcher;
use betterlite_tokenizer::engine::hub::HubDownloader;
use betterlite_tokenizer::engine::limits::{
    BlockingCounter, BuildJob, ConvertJob, CountJob, CountingService,
};
use betterlite_tokenizer::engine::selection::{SelectionError, Selector, TokenizerType};
use betterlite_tokenizer::media::error::MediaError;
use betterlite_tokenizer::selection::openai_tokenizer_encoding_name;
use tokio::time::Instant;

use super::TokenCountRequest;
use super::UtilityRouteError;
use super::internal;
use super::local_content::{media_total, prepared_messages, used_tools};
use crate::state::ServerState;

const OPENAI_TOKENIZER: &str = "openai_tokenizer";
const HUGGINGFACE_TOKENIZER: &str = "huggingface_tokenizer";
const TOKEN_COUNT_CONCURRENCY: usize = 4;

pub(super) struct LocalCount {
    pub total_tokens: usize,
    pub tokenizer_type: &'static str,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum LocalCountError {
    #[error(transparent)]
    Route(#[from] UtilityRouteError),
    #[error(transparent)]
    Count(#[from] CountError),
    #[error(transparent)]
    Selection(#[from] SelectionError),
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error("the image fetcher could not be built: {source}")]
    Fetch {
        #[source]
        source: CacheError,
    },
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("the token count does not fit in a machine word")]
    Overflow,
}

impl LocalCountError {
    fn into_route(self) -> UtilityRouteError {
        if let Self::Route(error) = self {
            return error;
        }
        internal(&self)
    }
}

// litellm.token_counter over B195's selection and B196's counter, because the proxy reports which tokenizer answered
pub(super) async fn count_local(
    state: &ServerState,
    model: &str,
    request: &TokenCountRequest,
) -> Result<LocalCount, UtilityRouteError> {
    count(state, model, request)
        .await
        .map_err(LocalCountError::into_route)
}

struct Prepared<'scope> {
    config: &'scope Config,
    client: Arc<ProxiedClient>,
    service: Arc<CountingService>,
    counter: Counter,
    selected: SelectedTokenizer,
    counted: Counted,
    tokenizer_type: &'static str,
    max_exact_chars: NonZeroUsize,
}

async fn count(
    state: &ServerState,
    model: &str,
    request: &TokenCountRequest,
) -> Result<LocalCount, LocalCountError> {
    let catalog = Arc::clone(&state.executor.model_cost.load().catalog);
    let prepared = prepare(&state.config, &state.shared.client, &catalog, model).await?;
    let (messages, media) = prepared_messages(request)?;
    let text = request
        .prompt
        .as_ref()
        .map(|prompt| TextInput::One(prompt.clone()));
    let tools = used_tools(request, messages.is_some());
    let token_request = TokenRequest {
        model,
        custom_tokenizer: Some(&prepared.selected),
        text: text.as_ref(),
        messages: messages.as_deref(),
        count_response_tokens: Some(false),
        tools: tools.as_deref(),
        tool_choice: None,
    };
    let texter = Texter {
        counter: prepared.service.as_ref(),
        counted: &prepared.counted,
        max_exact_chars: prepared.max_exact_chars,
    };
    let total = prepared.counter.count(&token_request).await?;
    let total_tokens =
        media_total(&texter, prepared.config, &prepared.client, media, total).await?;
    Ok(LocalCount {
        total_tokens,
        tokenizer_type: prepared.tokenizer_type,
    })
}

async fn prepare<'scope>(
    config: &'scope Config,
    client: &ProxiedClient,
    catalog: &Arc<ModelCatalog>,
    model: &str,
) -> Result<Prepared<'scope>, LocalCountError> {
    let settings = CountSettings::from_config(&config.sections.token_counting);
    let service = Arc::new(CountingService::new(
        TOKEN_COUNT_CONCURRENCY,
        Arc::new(InlineCounter),
        settings.encode_limits()?,
    ));
    let owned_client = Arc::new(client.clone());
    let tokenizer = tokenizer_selector(config, &owned_client, catalog, &service);
    let (engine, kind) = tokenizer.select(model, None).await?;
    let tokenizer_type = match kind {
        TokenizerType::OpenAi => OPENAI_TOKENIZER,
        TokenizerType::HuggingFace => HUGGINGFACE_TOKENIZER,
    };
    let selected = SelectedTokenizer::from_selection(engine, kind);
    let engine_count =
        counted_engine(&tokenizer, &selected, model, catalog, settings.chunk_chars).await?;
    let counter = Counter::new(
        tokenizer,
        Arc::clone(&service),
        Arc::clone(catalog),
        settings,
    );
    Ok(Prepared {
        config,
        client: owned_client,
        service,
        counter,
        selected,
        counted: engine_count,
        tokenizer_type,
        max_exact_chars: settings.max_exact_chars,
    })
}

// B195 selection hands OpenAi models no engine: LiteLLM re-derives their encoding from the model name
async fn counted_engine(
    tokenizer: &Arc<Selector>,
    selected: &SelectedTokenizer,
    model: &str,
    catalog: &Arc<ModelCatalog>,
    chunk_chars: NonZeroUsize,
) -> Result<Counted, LocalCountError> {
    match selected {
        SelectedTokenizer::OpenAi => {
            let encoding = openai_tokenizer_encoding_name(model, catalog);
            Ok(Counted {
                engine: tokenizer.encoding(encoding).await?,
                chunks: Some(chunk_chars),
            })
        }
        SelectedTokenizer::HuggingFace(engine) => Ok(Counted {
            engine: engine.clone(),
            chunks: None,
        }),
    }
}

fn tokenizer_selector(
    config: &Config,
    client: &Arc<ProxiedClient>,
    catalog: &Arc<ModelCatalog>,
    service: &Arc<CountingService>,
) -> Arc<Selector> {
    Arc::new(Selector::new(
        Arc::new(TiktokenFetcher::new(
            Arc::clone(client),
            None,
            Arc::clone(service),
        )),
        hub_downloader(config, client),
        Arc::clone(catalog),
        Arc::clone(service),
        false,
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

// counts on the request task, like LiteLLM's token_counter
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
