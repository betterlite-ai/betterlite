use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_http::hub_oauth::clock::{HubClock, SystemHubClock};
use betterlite_http::hub_token::{HubTokenFileReader, HubTokenResolver, TokioHubTokenFileReader};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::messages::{count_extra, count_messages, message_params};
use betterlite_tokenizer::count::request::{Message, MessageContent, SelectedTokenizer};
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
use betterlite_tokenizer::media::count::count_token_media;
use betterlite_tokenizer::media::settings::Settings as MediaSettings;
use betterlite_tokenizer::media::wire::TokenMedia;
use betterlite_tokenizer::selection::openai_tokenizer_encoding_name;
use indexmap::IndexMap;
use serde_json::value::RawValue;

use super::TokenCountRequest;
use super::UtilityRouteError;
use crate::state::ServerState;

const OPENAI_TOKENIZER: &str = "openai_tokenizer";
const HUGGINGFACE_TOKENIZER: &str = "huggingface_tokenizer";
const TOKEN_COUNT_CONCURRENCY: usize = 4;

pub struct LocalCount {
    pub total_tokens: usize,
    pub tokenizer_type: &'static str,
}

#[derive(Debug, thiserror::Error)]
enum LocalCountError {
    #[error(transparent)]
    Count(#[from] CountError),
    #[error(transparent)]
    Selection(#[from] SelectionError),
    #[error(transparent)]
    Media(#[from] betterlite_tokenizer::media::error::MediaError),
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

impl From<EngineError> for LocalCountError {
    fn from(error: EngineError) -> Self {
        Self::Count(CountError::Engine(error))
    }
}

// litellm.token_counter over the same tokenizer chain _select_tokenizer builds, because the proxy
// reports which tokenizer answered and sizes image parts through the media counter
pub async fn count_local(
    state: &ServerState,
    model: &str,
    request: &TokenCountRequest,
) -> Result<LocalCount, UtilityRouteError> {
    count(state, model, request)
        .await
        .map_err(|error| UtilityRouteError::internal(error.to_string()))
}

async fn count(
    state: &ServerState,
    model: &str,
    request: &TokenCountRequest,
) -> Result<LocalCount, LocalCountError> {
    let config = &state.config;
    let catalog = Arc::clone(&state.executor.bundled_catalog);
    let client = Arc::new(state.shared.client.clone());
    let settings = CountSettings::from_config(&config.sections.token_counting);
    let limits = settings.encode_limits()?;
    let facility: Arc<dyn BlockingCounter> = Arc::new(InlineCounter);
    let service = Arc::new(CountingService::new(
        TOKEN_COUNT_CONCURRENCY,
        facility,
        limits,
    ));
    let selector = Arc::new(Selector::new(
        Arc::new(TiktokenFetcher::new(
            Arc::clone(&client),
            None,
            Arc::clone(&service),
        )),
        hub_downloader(config, &client),
        Arc::clone(&catalog),
        Arc::clone(&service),
        false,
    ));
    let (engine, kind) = selector.select(model, None).await?;
    let tokenizer_type = match kind {
        TokenizerType::OpenAi => OPENAI_TOKENIZER,
        TokenizerType::HuggingFace => HUGGINGFACE_TOKENIZER,
    };
    let counted = match SelectedTokenizer::from_selection(engine, kind) {
        SelectedTokenizer::OpenAi => Counted {
            engine: selector
                .encoding(openai_tokenizer_encoding_name(model, &catalog))
                .await?,
            chunks: Some(settings.chunk_chars),
        },
        SelectedTokenizer::HuggingFace(engine) => Counted {
            engine,
            chunks: None,
        },
    };
    let texter = Texter {
        counter: service.as_ref(),
        counted: &counted,
        max_exact_chars: settings.max_exact_chars,
    };
    let total_tokens = match (&request.messages, &request.prompt) {
        (Some(_), Some(_)) => return Err(LocalCountError::Count(CountError::TextAndMessages)),
        (Some(messages), None) => {
            count_messages_with_media(config, &client, &texter, &catalog, model, messages, request)
                .await?
        }
        (None, Some(prompt)) => texter.count(prompt).await?,
        (None, None) => return Err(LocalCountError::Count(CountError::MissingInput)),
    };
    Ok(LocalCount {
        total_tokens,
        tokenizer_type,
    })
}

async fn count_messages_with_media(
    config: &Config,
    client: &Arc<ProxiedClient>,
    texter: &Texter<'_>,
    catalog: &Arc<ModelCatalog>,
    model: &str,
    messages: &[JsonObject],
    request: &TokenCountRequest,
) -> Result<usize, LocalCountError> {
    let mut decoded: Vec<Message> = serde_json::from_value(serde_json::to_value(messages)?)?;
    let mut media: Vec<Vec<Box<RawValue>>> = Vec::new();
    for (message, raw) in decoded.iter_mut().zip(messages) {
        let Some(Json::List(items)) = raw.get("content") else {
            continue;
        };
        media.push(raw_items(items)?);
        message.content = Some(MessageContent::Text(String::new()));
    }
    if let Some(system) = &request.system
        && let Some(message) = system_message(system)?
    {
        if let Json::List(items) = system {
            media.push(raw_items(items)?);
        }
        decoded.insert(0, message);
    }
    let params = message_params(model, catalog);
    let mut total = count_messages(texter, params, &decoded).await?;
    if !media.is_empty() {
        let fetcher = fetcher(config, client)?;
        let media_settings = MediaSettings::default();
        for items in media {
            if items.is_empty() {
                continue;
            }
            let counted = count_token_media(
                texter,
                &TokenMedia { content: items },
                &media_settings,
                &fetcher,
            )
            .await?;
            let tokens =
                usize::try_from(counted.tokens).map_err(|_conversion| LocalCountError::Overflow)?;
            total = total.checked_add(tokens).ok_or(LocalCountError::Overflow)?;
        }
    }
    let tools: Option<Vec<Json>> = request
        .tools
        .as_ref()
        .map(|items| items.iter().cloned().map(Json::Object).collect());
    let includes_system = decoded.iter().any(|message| message.role == "system");
    total = total
        .checked_add(count_extra(texter, tools.as_deref(), None, includes_system).await?)
        .ok_or(LocalCountError::Overflow)?;
    Ok(total)
}

// LiteLLM's `_system_message`: only a non-empty string or list becomes a system message
fn system_message(system: &Json) -> Result<Option<Message>, serde_json::Error> {
    let content = match system {
        Json::Text(text) => MessageContent::Text(text.clone()),
        Json::List(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(serde_json::from_value(serde_json::to_value(item)?)?);
            }
            MessageContent::Parts(parts)
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_) => return Ok(None),
    };
    Ok(Some(Message {
        role: String::from("system"),
        content: Some(content),
        name: None,
        tool_calls: None,
        function_call: None,
        tool_call_id: None,
        reasoning_content: None,
        search_results: None,
        passthrough: IndexMap::new(),
    }))
}

fn raw_items(items: &[Json]) -> Result<Vec<Box<RawValue>>, serde_json::Error> {
    items
        .iter()
        .map(|item| RawValue::from_string(serde_json::to_string(item)?))
        .collect()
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

// B5083's fetcher: the resolved client, the user-URL policy and the image download size limit
fn fetcher(
    config: &Config,
    client: &Arc<ProxiedClient>,
) -> Result<Fetcher<SystemResolver>, LocalCountError> {
    let policy = &config.sections.user_url_policy;
    let validator = UrlValidator::new(
        SystemResolver,
        &policy.user_url_allowed_hosts,
        &Verification::Enabled,
    );
    Fetcher::new(
        client.as_ref().clone(),
        UserUrlFetcher {
            validator,
            validation: policy.user_url_validation,
        },
        config.sections.image_url_download.max_download_size_mb,
        Arc::new(|| 0.0_f64),
    )
    .map_err(|source| LocalCountError::Fetch { source })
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
