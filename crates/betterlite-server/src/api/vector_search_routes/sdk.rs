use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::api::vector_store_search::Settings;
use betterlite_config::types::Config;
use betterlite_context::resource_config_selection::vector_stores::VectorStoresConfigTag as Tag;
use betterlite_core::api::vector_search_execution::config::{
    EmbeddingEntry, Params, QueryEmbeddingExecutor, SearchConfig, SearchQuery, StoreFailure,
};
use betterlite_core::api::vector_search_execution::openai::OpenAiSearchConfig;
use betterlite_core::api::vector_search_execution::service::signing::{
    SignFuture, SignInput, SigningSeam,
};
use betterlite_core::api::vector_store_http_create_read::config::{
    CreateReadConfig, OpenAiCreateReadConfig,
};
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service::ClientSource;
use betterlite_core::api::vector_store_search::error::VectorStoreSearchError as SdkError;
use betterlite_core::api::vector_store_search::executor::{
    EmbeddingExecutorSource, SelectedExecutor,
};
use betterlite_core::api::vector_store_search::provider::resolve_provider;
use betterlite_core::api::vector_store_search::service::create_call::create;
use betterlite_core::api::vector_store_search::service::search_call::search;
use betterlite_core::api::vector_store_search::service::{
    CreateCall, Entry, OptionalParamFilters, SdkDeps, SearchCall, VectorStoreConfigs,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_provider::studio_dispatch::file_search::{FileSearch, Transport};
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::studio_file_search::create::create_request;
use jiff::tz::TimeZone;
use secrecy::SecretString;
use serde::Deserialize;

use super::registry::Stores;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

#[derive(Deserialize)]
pub(super) struct Arguments {
    query: Option<SearchQuery>,
    vector_store_id: Option<String>,
    custom_llm_provider: Option<String>,
    timeout: Option<f64>,
    request_timeout: Option<f64>,
    extra_headers: Option<BTreeMap<String, String>>,
    #[serde(flatten)]
    params: Params,
}

struct Runtime<'config> {
    config: &'config Config,
    studio: FileSearch,
    transport: Transport,
}

impl ClientSource for Runtime<'_> {
    type Client = Transport;

    fn client(&self, _verify: Option<bool>) -> Result<Transport, ClientError> {
        Ok(self.transport.clone())
    }
}

impl Runtime<'_> {
    fn provider<T, Studio, OpenAi>(&self, tag: Tag, studio: Studio, openai: OpenAi) -> Option<T>
    where
        Studio: FnOnce(FileSearch) -> T,
        OpenAi: FnOnce(LiteLlmGlobals, Option<SecretString>, Option<String>) -> T,
    {
        if matches!(tag, Tag::Gemini) {
            return Some(studio(self.studio.clone()));
        }
        if !matches!(tag, Tag::OpenAI) {
            return None;
        }
        let settings = &self.config.sections.resource_sdk_settings;
        let globals = LiteLlmGlobals {
            api_base: settings.api_base.clone(),
            api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            organization: settings
                .organization
                .clone()
                .or_else(|| settings.openai_organization.clone()),
        };
        Some(openai(
            globals,
            settings.openai_api_key.clone(),
            settings.api_base.clone(),
        ))
    }
}

impl VectorStoreConfigs for Runtime<'_> {
    fn create_config(&self, tag: Tag) -> Option<Box<dyn CreateReadConfig + '_>> {
        let credentials = &self.config.sections.openai_credentials;
        self.provider::<Box<dyn CreateReadConfig + '_>, _, _>(
            tag,
            |studio| Box::new(studio),
            |globals, key, base| {
                Box::new(OpenAiCreateReadConfig::new(credentials, globals, key, base))
            },
        )
    }

    fn search_config(&self, tag: Tag) -> Option<Arc<dyn SearchConfig>> {
        self.provider::<Arc<dyn SearchConfig>, _, _>(
            tag,
            |studio| Arc::new(studio),
            |globals, key, base| {
                let credentials = self.config.sections.openai_credentials.clone();
                Arc::new(OpenAiSearchConfig::new(credentials, globals, key, base))
            },
        )
    }
}

impl OptionalParamFilters for Runtime<'_> {
    fn create_params(&self, params: &Params) -> Params {
        selected(
            params,
            &[
                "name",
                "expires_after",
                "file_ids",
                "chunking_strategy",
                "metadata",
            ],
        )
    }
    fn search_params(&self, params: &Params, _tag: Tag) -> Params {
        selected(
            params,
            &[
                "filters",
                "max_num_results",
                "ranking_options",
                "rewrite_query",
            ],
        )
    }
}

fn selected(params: &Params, fields: &[&str]) -> Params {
    fields
        .iter()
        .filter_map(|&name| {
            let value = params.get(name)?;
            (!matches!(value, Json::Null)).then(|| (name.to_owned(), value.clone()))
        })
        .collect()
}

impl SigningSeam for Runtime<'_> {
    fn sign(&self, config: Arc<dyn SearchConfig>, request: SignInput) -> SignFuture<'_> {
        Box::pin(ready(Ok(config.sign_request(request.request()))))
    }
}

impl EmbeddingExecutorSource for Runtime<'_> {
    fn select<'selection>(
        &'selection self,
        supplied: Option<&'selection dyn QueryEmbeddingExecutor>,
        _kwargs: &Params,
    ) -> SelectedExecutor<'selection> {
        SelectedExecutor::Supplied(supplied.unwrap_or(self))
    }
}

// Both supported providers embed on their server. A new local-embedding config must install its own executor.
#[async_trait]
impl QueryEmbeddingExecutor for Runtime<'_> {
    async fn embed(
        &self,
        _entry: EmbeddingEntry,
        _model: &str,
        _query: &str,
        _config: &Params,
    ) -> Result<EmbeddingResponse, StoreFailure> {
        Err(Box::new(SdkError::InvalidEmbeddingExecutor))
    }
}

pub(super) async fn execute(
    server: &ServerState,
    stores: &Stores,
    route: RouteType,
    data: Arguments,
    log: &mut LogContext<'_, '_>,
) -> Result<Json, SdkError> {
    let runtime = Runtime {
        config: &server.config,
        studio: FileSearch {
            settings: server.config.sections.studio_identity.clone(),
            local: LocalTimeContext {
                zone: TimeZone::UTC,
            },
        },
        transport: Transport {
            client: server.shared.client.clone(),
            studio_create: data.studio_payload(route)?,
        },
    };
    let settings = Settings {
        request_timeout_seconds: server.config.sections.routing_timeouts.global.seconds,
    };
    let deps = SdkDeps {
        configs: &runtime,
        filters: &runtime,
        executors: &runtime,
        signing: &runtime,
        registry: Some(&stores.registry),
        source: &runtime,
        supplied: None,
        settings,
    };
    data.run(&deps, route, log).await
}

impl Arguments {
    fn studio_payload(&self, route: RouteType) -> Result<Option<Vec<u8>>, SdkError> {
        if matches!(route, RouteType::VectorStoreSearch) {
            return Ok(None);
        }
        let provider = resolve_provider("create", self.custom_llm_provider.as_deref())?;
        if matches!(provider.tag, Tag::Gemini) {
            let name = self.params.get("name").and_then(|value| match value {
                Json::Text(text) => Some(text.as_str()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            });
            Ok(Some(serde_json::to_vec(&create_request(name, "").body)?))
        } else {
            Ok(None)
        }
    }

    async fn run(
        &self,
        deps: &SdkDeps<'_, Runtime<'_>>,
        route: RouteType,
        log: &mut LogContext<'_, '_>,
    ) -> Result<Json, SdkError> {
        let provider = self.custom_llm_provider.as_deref();
        let optional = Params::new();
        if route == RouteType::VectorStoreCreate {
            let call = CreateCall {
                optional: &optional,
                kwargs: &self.params,
                extra_headers: self.extra_headers.as_ref(),
                extra_body: None,
                timeout: self.timeout.or(self.request_timeout),
                custom_llm_provider: provider,
                entry: Entry::Asynchronous,
            };
            return create(deps, &call, log).await;
        }
        let call = SearchCall {
            vector_store_id: self.vector_store_id.as_deref().ok_or(SdkError::Field {
                field: "vector_store_id",
                expected: "a string",
            })?,
            query: self.query.as_ref().ok_or(SdkError::Field {
                field: "query",
                expected: "a string or list of strings",
            })?,
            optional: &optional,
            kwargs: &self.params,
            extra_headers: self.extra_headers.as_ref(),
            extra_body: None,
            timeout: self.timeout.or(self.request_timeout),
            custom_llm_provider: provider,
            executor: None,
            entry: Entry::Asynchronous,
        };
        search(deps, &call, log).await
    }
}
