use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::future::ready;
use std::sync::Arc;
use tokio::sync::OnceCell;

use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use async_trait::async_trait;
use betterlite_config::api::vector_store_search::Settings;
use betterlite_config::tls::TlsPolicyError;
use betterlite_context::resource_config_selection::vector_stores::VectorStoresConfigTag as Tag;
use betterlite_core::api::vector_search_execution::config::{
    EmbeddingEntry, Params, QueryEmbeddingExecutor, SearchConfig, SearchQuery, StoreFailure,
};
use betterlite_core::api::vector_search_execution::error::{DirectFailure, SearchError};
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
use betterlite_http::tls::TlsError;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::python_json::dumps_object;
use betterlite_models::decisions::Json;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_provider::studio_dispatch::file_search::FileSearch;
use betterlite_provider::vertex_service_dispatch::VertexServicePrepared as Deployment;
use betterlite_provider::vertex_service_dispatch::retrieval::{Backend, Retrieval};
use betterlite_transcribe::vector_store_contracts::filters::requested_create_params;
use betterlite_vertex::studio_file_search::create::create_request;
use secrecy::SecretString;
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::AcquireError;
use tokio::task::JoinError;
use tokio::time::error::Elapsed;
pub(super) mod studio;
pub(super) mod transport;
use self::transport::Clients;

use super::registry::Stores;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

#[derive(Deserialize)]
pub(super) struct Arguments {
    query: Option<SearchQuery>,
    extra_body: Option<Params>,
    vector_store_id: Option<String>,
    custom_llm_provider: Option<String>,
    timeout: Option<f64>,
    request_timeout: Option<f64>,
    extra_headers: Option<BTreeMap<String, String>>,
    #[serde(flatten)]
    params: Params,
}

#[derive(Debug, Error)]
pub(super) enum InvokeError {
    #[error(transparent)]
    Policy(#[from] TlsPolicyError),
    #[error(transparent)]
    Transport(#[from] TlsError),
    #[error(transparent)]
    Deadline(#[from] Elapsed),
    #[error(transparent)]
    Closed(#[from] AcquireError),
    #[error(transparent)]
    Worker(#[from] JoinError),
    #[error(transparent)]
    Sdk(#[from] SdkError),
}

struct Runtime<'server> {
    transport: Pending<'server>,
    studio: &'server FileSearch,
    vertex: Option<Retrieval>,
}

#[derive(Clone, Copy)]
pub(super) struct Pending<'server> {
    pub(super) server: &'server ServerState,
    pub(super) pool: &'server Clients,
    pub(super) failure: &'server OnceCell<InvokeError>,
    pub(super) studio_create: Option<&'server [u8]>,
    pub(super) verify: Option<bool>,
}

impl<'server> ClientSource for Runtime<'server> {
    type Client = Pending<'server>;

    fn client(&self, ssl_verify: Option<bool>) -> Result<Self::Client, ClientError> {
        Ok(Pending {
            verify: ssl_verify,
            ..self.transport
        })
    }
}

impl Runtime<'_> {
    #[rustfmt::skip]
    fn provider<T, Studio, OpenAi>(&self, tag: Tag, studio: Studio, openai: OpenAi) -> Option<T>
    where Studio: FnOnce(FileSearch) -> T, OpenAi: FnOnce(LiteLlmGlobals, Option<SecretString>, Option<String>) -> T {
        match tag {
            Tag::Gemini => return Some(studio(self.studio.clone())),
            Tag::OpenAI => {}
            Tag::AzureOpenAI | Tag::Vertex | Tag::VertexSearchAPI | Tag::Bedrock | Tag::PGVector | Tag::AzureAI
            | Tag::Milvus | Tag::RAGFlow | Tag::S3Vectors | Tag::Valkey | Tag::MongoDB => return None,
        }
        let settings = &self.transport.server.config.sections.resource_sdk_settings;
        let globals = LiteLlmGlobals {
            api_base: settings.api_base.clone(),
            api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            organization: settings.organization.clone().or_else(|| settings.openai_organization.clone()),
        };
        Some(openai(globals, settings.openai_api_key.clone(), settings.api_base.clone()))
    }
}

impl VectorStoreConfigs for Runtime<'_> {
    #[rustfmt::skip]
    fn create_config(&self, tag: Tag) -> Option<Box<dyn CreateReadConfig + '_>> {
        if let Some(config) = &self.vertex { return Some(Box::new(config.clone())); }
        let credentials = &self.transport.server.config.sections.openai_credentials;
        self.provider::<Box<dyn CreateReadConfig + '_>, _, _>(tag, |studio| Box::new(studio), |globals, key, base| Box::new(OpenAiCreateReadConfig::new(credentials, globals, key, base)))
    }

    #[rustfmt::skip]
    fn search_config(&self, tag: Tag) -> Option<Arc<dyn SearchConfig>> {
        if let Some(config) = &self.vertex { return Some(Arc::new(config.clone())); }
        let credentials = self.transport.server.config.sections.openai_credentials.clone();
        self.provider::<Arc<dyn SearchConfig>, _, _>(tag, |studio| Arc::new(studio), |globals, key, base| Arc::new(OpenAiSearchConfig::new(credentials, globals, key, base)))
    }
}

impl OptionalParamFilters for Runtime<'_> {
    fn create_params(&self, params: &Params) -> Params {
        requested_create_params(params)
    }

    #[rustfmt::skip]
    fn search_params(&self, params: &Params, _tag: Tag) -> Params {
        ["filters", "max_num_results", "ranking_options", "rewrite_query"]
            .into_iter()
            .filter_map(|name| {
                let value = params.get(name)?;
                (!matches!(value, Json::Null)).then(|| (name.to_owned(), value.clone()))
            })
            .collect()
    }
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

#[rustfmt::skip]
pub(super) async fn execute(server: &ServerState, stores: &Stores, route: RouteType, mut data: Arguments, log: &mut LogContext<'_, '_>) -> Result<Json, InvokeError> {
    let failure = OnceCell::new();
    let operation = if route == RouteType::VectorStoreCreate { "create" } else { "search" };
    let tag = resolve_provider(operation, data.custom_llm_provider.as_deref())?.tag;
    let vertex = if matches!(tag, Tag::Vertex | Tag::VertexSearchAPI) {
        let backend = if tag == Tag::Vertex { Backend::Rag } else { Backend::Discovery };
        data.vertex(server, stores, backend, route).await?
    } else { None };
    let payload = data.create_payload(route, tag, vertex.as_ref())?;
    let runtime = Runtime {
        transport: Pending { server, pool: &stores.clients, failure: &failure, studio_create: payload.as_deref(), verify: None },
        studio: &stores.studio, vertex,
    };
    let settings = Settings { request_timeout_seconds: server.config.sections.routing_timeouts.global.seconds };
    let deps = SdkDeps {
        configs: &runtime, filters: &runtime, executors: &runtime, signing: &runtime,
        registry: Some(&stores.registry), source: &runtime, supplied: None, settings,
    };
    let result = data.run(&deps, route, log).await.map_err(InvokeError::Sdk);
    failure.into_inner().map_or(result, Err)
}

fn vertex_failure<E>(error: E) -> SdkError
where
    E: StdError + Send + Sync + 'static,
{
    SdkError::Search {
        provider: "vertex_ai".to_owned(),
        source: SearchError::Direct(DirectFailure(Box::new(error))),
    }
}

impl Arguments {
    async fn vertex(
        &mut self,
        server: &ServerState,
        stores: &Stores,
        backend: Backend,
        route: RouteType,
    ) -> Result<Option<Retrieval>, SdkError> {
        let settings = &server.config.sections.vertex_credential_sources;
        let search = route == RouteType::VectorStoreSearch;
        if let Some(id) = self.vector_store_id.as_ref().filter(|_| search) {
            self.params
                .insert("vector_store_id".to_owned(), Json::Text(id.clone()));
        }
        match (search, self.params.get("mock_response")) {
            (true, Some(Json::List(items))) if !items.is_empty() => return Ok(None),
            (true, Some(Json::Text(text))) if !text.is_empty() => return Ok(None),
            (false, Some(Json::Object(fields))) if !fields.is_empty() => return Ok(None),
            _ => {}
        }
        let base = self.params.get("api_base").and_then(|param| match param {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        });
        let deployment = Deployment::configured(settings, base, &|key| {
            let value = self.params.get(key).filter(|_| search)?;
            match value {
                Json::Text(text) => Some(text.clone()),
                Json::Object(fields) => Some(dumps_object(fields)),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => None,
            }
        })
        .map_err(vertex_failure)?;
        let cache = vertex_credential_cache(server);
        let auth = Retrieval::authorize(backend, deployment, &cache, &stores.studio.local);
        auth.await.map(Some).map_err(vertex_failure)
    }

    #[rustfmt::skip]
    fn create_payload(&self, route: RouteType, tag: Tag, vertex: Option<&Retrieval>) -> Result<Option<Vec<u8>>, SdkError> {
        if matches!(route, RouteType::VectorStoreSearch) { return Ok(None); }
        if let Some(config) = vertex {
            let corpus = config.corpus(&requested_create_params(&self.params)).map_err(vertex_failure)?;
            return Ok(Some(serde_json::to_vec(&corpus.body)?));
        }
        if !matches!(tag, Tag::Gemini) { return Ok(None); }
        let name = self.params.get("name").and_then(|value| match value {
            Json::Text(text) => Some(text.as_str()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        });
        Ok(Some(serde_json::to_vec(&create_request(name, "").body)?))
    }

    #[rustfmt::skip]
    async fn run(&self, deps: &SdkDeps<'_, Runtime<'_>>, route: RouteType, log: &mut LogContext<'_, '_>) -> Result<Json, SdkError> {
        let provider = self.custom_llm_provider.as_deref();
        let optional = Params::new();
        if route == RouteType::VectorStoreCreate {
            let call = CreateCall {
                optional: &optional, kwargs: &self.params, extra_headers: self.extra_headers.as_ref(), extra_body: None,
                timeout: self.timeout.or(self.request_timeout), custom_llm_provider: provider, entry: Entry::Asynchronous,
            };
            return create(deps, &call, log).await;
        }
        let call = SearchCall {
            vector_store_id: self.vector_store_id.as_deref().ok_or(SdkError::Field { field: "vector_store_id", expected: "a string" })?,
            query: self.query.as_ref().ok_or(SdkError::Field { field: "query", expected: "a string or list of strings" })?,
            optional: &optional, kwargs: &self.params, extra_headers: self.extra_headers.as_ref(), extra_body: self.extra_body.as_ref(),
            timeout: self.timeout.or(self.request_timeout), custom_llm_provider: provider, executor: None, entry: Entry::Asynchronous,
        };
        search(deps, &call, log).await
    }
}
