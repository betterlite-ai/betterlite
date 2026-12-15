use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::api::vector_store_search::Settings;
use betterlite_context::resource_config_selection::vector_stores::VectorStoresConfigTag;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::vector_store_records::records::vector::{
    LiteLlmManagedVectorStore, VectorStoreSearchFailure, VectorStoreSearchResponse,
};
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_redact::secret::Redactor;
use serde::Deserialize;

use super::{Augmentation, Log};
use crate::api::vector_search_execution::config::{
    EmbeddingEntry, Params, QueryEmbeddingExecutor, SearchConfig, SearchQuery, StoreFailure,
};
use crate::api::vector_search_execution::openai::OpenAiSearchConfig;
use crate::api::vector_search_execution::service::signing::{SignFuture, SignInput, SigningSeam};
use crate::api::vector_store_http_create_read::config::CreateReadConfig;
use crate::api::vector_store_http_write::error::ClientError;
use crate::api::vector_store_http_write::service::{ClientSource, WriteTransport};
use crate::api::vector_store_registry::store::VectorStoreRegistry;
use crate::api::vector_store_search::error::VectorStoreSearchError as SdkError;
use crate::api::vector_store_search::executor::{EmbeddingExecutorSource, SelectedExecutor};
use crate::api::vector_store_search::service::{
    Entry, OptionalParamFilters, SdkDeps, SearchCall, VectorStoreConfigs, search_call::search,
};

#[async_trait]
pub trait Search: Send {
    async fn search(
        &mut self,
        registry: &VectorStoreRegistry,
        call: SearchCall<'_>,
    ) -> Result<Json, SdkError>;
}

pub struct Direct<'call, 'env, Ports> {
    pub ports: &'call Ports,
    pub settings: Settings,
    pub log: LogContext<'call, 'env>,
}

#[async_trait]
impl<Ports> Search for Direct<'_, '_, Ports>
where
    Ports: ClientSource<Client: WriteTransport>
        + VectorStoreConfigs
        + OptionalParamFilters
        + EmbeddingExecutorSource
        + SigningSeam,
{
    async fn search(
        &mut self,
        registry: &VectorStoreRegistry,
        call: SearchCall<'_>,
    ) -> Result<Json, SdkError> {
        let deps = SdkDeps {
            configs: self.ports,
            filters: self.ports,
            executors: self.ports,
            signing: self.ports,
            registry: Some(registry),
            source: self.ports,
            supplied: None,
            settings: self.settings,
        };
        search(&deps, &call, &mut self.log).await
    }
}

pub(super) struct Target<'call> {
    pub registry: &'call VectorStoreRegistry,
    pub search: &'call mut dyn Search,
    pub redactor: &'call Redactor,
}

impl Target<'_> {
    pub(super) async fn collect(
        mut self,
        stores: Vec<LiteLlmManagedVectorStore>,
        query: &str,
        log: &mut Log,
    ) -> Augmentation {
        let metadata = match log.model_call_details.get("litellm_params") {
            Some(Json::Object(params)) => params.get("metadata"),
            Some(_) | None => None,
        };
        let mut collected = Augmentation::default();
        for store in stores {
            match search_one(&mut self, store, query, metadata, &mut log.diagnostics).await {
                Ok(response) => collected.results.push(response),
                Err(failure) => collected.failures.push(failure),
            }
        }
        collected
    }
}

#[derive(Deserialize)]
struct Arguments {
    vector_store_id: String,
    custom_llm_provider: Option<String>,
    query: SearchQuery,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_body: Option<Params>,
    timeout: Option<f64>,
    #[serde(flatten)]
    kwargs: Params,
}

fn arguments(
    store: &LiteLlmManagedVectorStore,
    query: &str,
    metadata: Option<&Json>,
) -> Result<Arguments, SdkError> {
    let mut params = Params::from([
        (
            "vector_store_id".to_owned(),
            Json::Text(store.vector_store_id.clone().unwrap_or_default()),
        ),
        ("query".to_owned(), Json::Text(query.to_owned())),
        (
            "custom_llm_provider".to_owned(),
            store
                .custom_llm_provider
                .clone()
                .map_or(Json::Null, Json::Text),
        ),
        (
            "metadata".to_owned(),
            metadata
                .cloned()
                .unwrap_or_else(|| Json::Object(JsonObject::new())),
        ),
    ]);
    if let Some(overrides) = store
        .litellm_params
        .as_ref()
        .filter(|value| !value.is_null())
    {
        params.extend(Params::deserialize(overrides)?);
    }
    Ok(serde_json::from_value(serde_json::to_value(params)?)?)
}

impl Arguments {
    async fn send(&self, target: &mut Target<'_>) -> Result<VectorStoreSearchResponse, SdkError> {
        let call = SearchCall {
            vector_store_id: &self.vector_store_id,
            query: &self.query,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            optional: &Params::new(),
            kwargs: &self.kwargs,
            extra_headers: self.extra_headers.as_ref(),
            extra_body: self.extra_body.as_ref(),
            timeout: self.timeout,
            executor: None,
            entry: Entry::Asynchronous,
        };
        let result = target.search.search(target.registry, call).await?;
        Ok(serde_json::from_value(serde_json::to_value(result)?)?)
    }
}

async fn search_one(
    target: &mut Target<'_>,
    store: LiteLlmManagedVectorStore,
    query: &str,
    metadata: Option<&Json>,
    diagnostics: &mut Vec<String>,
) -> Result<VectorStoreSearchResponse, VectorStoreSearchFailure> {
    let result = match arguments(&store, query, metadata) {
        Ok(args) => args.send(target).await,
        Err(error) => Err(error),
    };
    let id = store.vector_store_id.unwrap_or_default();
    match result {
        Ok(response) => {
            let count = response.data.as_ref().map_or(0, Vec::len);
            let message = format!(
                "Vector store search completed for vector_store_id={id}. Added context from {count} results"
            );
            tracing::debug!("{message}");
            diagnostics.push(message);
            Ok(response)
        }
        Err(source) => {
            let error = target.redactor.redact_string(&source.to_string());
            let message = format!(
                "Vector store search failed for vector_store_id={id}, continuing without its context: {error}"
            );
            tracing::warn!("{message}");
            diagnostics.push(message);
            Err(VectorStoreSearchFailure {
                vector_store_id: id,
                custom_llm_provider: store.custom_llm_provider,
                error,
                extra: BTreeMap::new(),
            })
        }
    }
}

pub struct OpenAi {
    pub client: ProxiedClient,
    pub config: Arc<OpenAiSearchConfig>,
}

impl ClientSource for OpenAi {
    type Client = ProxiedClient;
    fn client(&self, _verify: Option<bool>) -> Result<Self::Client, ClientError> {
        Ok(self.client.clone())
    }
}

impl VectorStoreConfigs for OpenAi {
    fn create_config(&self, _tag: VectorStoresConfigTag) -> Option<Box<dyn CreateReadConfig + '_>> {
        None
    }
    fn search_config(&self, tag: VectorStoresConfigTag) -> Option<Arc<dyn SearchConfig>> {
        if tag == VectorStoresConfigTag::OpenAI {
            let config = Arc::clone(&self.config);
            return Some(config);
        }
        None
    }
}

impl OptionalParamFilters for OpenAi {
    // The search-only binding has no create config and leaves those arguments untouched.
    fn create_params(&self, params: &Params) -> Params {
        params.clone()
    }
    fn search_params(&self, params: &Params, _tag: VectorStoresConfigTag) -> Params {
        let mut requested = Params::new();
        for key in [
            "max_num_results",
            "ranking_options",
            "filters",
            "rewrite_query",
        ] {
            if let Some(value) = params.get(key).filter(|value| !matches!(value, Json::Null)) {
                requested.insert(key.to_owned(), value.clone());
            }
        }
        requested
    }
}

impl SigningSeam for OpenAi {
    fn sign(&self, config: Arc<dyn SearchConfig>, request: SignInput) -> SignFuture<'_> {
        Box::pin(ready(Ok(config.sign_request(request.request()))))
    }
}

impl EmbeddingExecutorSource for OpenAi {
    fn select<'selection>(
        &'selection self,
        supplied: Option<&'selection dyn QueryEmbeddingExecutor>,
        _kwargs: &Params,
    ) -> SelectedExecutor<'selection> {
        SelectedExecutor::Supplied(supplied.unwrap_or(self))
    }
}

#[async_trait]
impl QueryEmbeddingExecutor for OpenAi {
    async fn embed(
        &self,
        _entry: EmbeddingEntry,
        _model: &str,
        _query: &str,
        _configuration: &Params,
    ) -> Result<EmbeddingResponse, StoreFailure> {
        Err(StoreFailure::from(
            "OpenAI vector stores embed the query remotely",
        ))
    }
}
