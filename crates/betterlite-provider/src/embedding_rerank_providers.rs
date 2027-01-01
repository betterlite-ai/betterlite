use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::{embedding_host_settings, embedding_provider_settings::Settings};
use betterlite_context::chat_config_selection::cohere::CohereRoute;
use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::cohere_chat_v1::reply::CohereV1Reply;
use betterlite_openai::cohere_chat_v2::reply::CohereV2Reply;
use betterlite_openai::cohere_embedding::response::CohereEmbeddingResponse;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_openai::infinity_embedding::InfinityEmbeddingResponse;
use betterlite_openai::jina_embedding;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers, Object as BaseObject};
use betterlite_openai::voyage_embedding::{
    VOYAGE_AI_API_KEY, VOYAGE_AI_TOKEN, VOYAGE_API_KEY, VoyageEmbeddingVariant,
};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use betterlite_tokenizer::engine::Engine;
use http::{HeaderMap, Method};
use secrecy::SecretString;
use url::Url;

use crate::operation::{OperationError, OperationRequest, OperationResult, RequestKind, success};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::provider::credentials::read_failure;

pub mod answer;
pub mod chat;
mod decode;
pub mod embedding;
pub mod error;
mod request;
pub mod rerank;
mod stream;
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingRerank {
    provider: ProviderId,
}

// tests build this variant from its bare name; the call's data is Common
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbeddingRerankRequest;

// The two config sections the family's leaves read once per request.
#[derive(Debug, Clone)]
pub struct FamilySettings {
    pub provider: Settings,
    pub host: embedding_host_settings::Settings,
}

#[derive(Clone)]
pub struct EmbeddingRerankPrepared(Call);

impl From<&EmbeddingRerankPrepared> for OutboundRequest {
    fn from(prepared: &EmbeddingRerankPrepared) -> Self {
        let call = &prepared.0;
        Self {
            method: Method::POST,
            url: call.url.clone(),
            query: Vec::new(),
            headers: call.headers.clone(),
            body: RequestBody::Json(call.body.clone()),
            deadline: call.timeout,
        }
    }
}

impl fmt::Debug for EmbeddingRerankPrepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddingRerankPrepared")
            .field("stream", &self.0.stream)
            .finish_non_exhaustive()
    }
}

impl EmbeddingRerankPrepared {
    pub(crate) fn apply_headers(&mut self, headers: &Headers) -> Result<(), OperationError> {
        if matches!(&self.0.decode, Decode::CohereEmbedding(_)) {
            self.0.headers.extend(request::http_headers(headers)?);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Call {
    url: Url,
    headers: HeaderMap,
    body: Vec<u8>,
    timeout: Duration,
    stream: bool,
    client_model: Option<String>,
    decode: Decode,
}

#[derive(Debug, Clone)]
enum Decode {
    CohereChat(Box<CohereChatDecode>),
    CohereEmbedding(Box<CohereEmbeddingDecode>),
    VoyageEmbedding(VoyageEmbeddingVariant),
    JinaEmbedding(Box<JinaEmbeddingDecode>),
    InfinityEmbedding,
    Rerank(RerankConfig),
}

#[derive(Debug, Clone)]
struct CohereChatDecode {
    version: CohereRoute,
    model: String,
    created: u64,
    id: String,
    // the stream shapes its frames from the call's own request options
    request: ChatRequest,
}

#[derive(Debug, Clone)]
struct CohereEmbeddingDecode {
    model: String,
    api_key: Option<SecretString>,
    request_data: Object,
    input: Vec<String>,
    encoding: Engine,
}

#[derive(Debug, Clone)]
struct JinaEmbeddingDecode {
    api_key: Option<SecretString>,
    request_data: BaseObject,
}

// every family leaf answers with its own typed reply, so each reaches the caller unchanged
#[derive(Debug)]
pub enum EmbeddingRerankResult {
    CohereV1Chat(Box<CohereV1Reply>),
    CohereV2Chat(Box<CohereV2Reply>),
    CohereEmbedding(Box<CohereEmbeddingResponse>),
    VoyageEmbedding(Box<Json>),
    JinaEmbedding(Box<EmbeddingResponse>),
    InfinityEmbedding(Box<InfinityEmbeddingResponse>),
    Rerank(Box<RerankResponse>),
}

fn unavailable() -> OperationError {
    OperationError::UnavailableAdapter {
        provider: <EmbeddingRerank as Adapter>::NAME.to_owned(),
    }
}

// the process-wide values main.py reads while it prepares a family call, shared by the three forms
pub struct Common<'request> {
    pub provider: ProviderId,
    pub model: &'request str,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub headers: Option<&'request Headers>,
    pub extra_headers: &'request Headers,
    pub settings: &'request Settings,
    pub host: &'request embedding_host_settings::Settings,
    pub environment: &'request (dyn EnvironmentLookup + Send + Sync),
    pub timeout: Duration,
}

impl Adapter for EmbeddingRerank {
    const NAME: &'static str = "embedding_rerank";

    // the five slugs main.py serves through its embedding and rerank families
    fn from_slug(slug: &str) -> Option<Self> {
        let provider = slug.parse::<ProviderId>().ok()?;
        matches!(
            provider,
            ProviderId::Cohere
                | ProviderId::CohereChat
                | ProviderId::Voyage
                | ProviderId::JinaAi
                | ProviderId::Infinity
        )
        .then_some(Self { provider })
    }

    // Voyage's embedding config reads its key chain through get_secret_str only when the call has no key
    async fn credentials<'call>(
        &'call self,
        _request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> Result<(), OperationError> {
        if self.provider != ProviderId::Voyage || deployment.api_key.is_some() {
            return Ok(());
        }
        let Some(runtime) = deployment.regional.clone() else {
            return Ok(());
        };
        let names = [VOYAGE_API_KEY, VOYAGE_AI_API_KEY, VOYAGE_AI_TOKEN];
        deployment.api_key = runtime.secrets.first_str(&names).await.map_err(|source| {
            read_failure(SecretTextError::Lookup {
                name: names.join(" or "),
                source,
            })
        })?;
        Ok(())
    }

    fn prepare(
        &self,
        operation: &OperationRequest,
        deployment: &Deployment,
        _catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        let Some(runtime) = deployment.regional.as_deref() else {
            return Err(OperationError::UnavailableAdapter {
                provider: self.provider.to_string(),
            });
        };
        let family = &runtime.embedding_rerank;
        let mut base = Some(deployment.api_base.clone()).filter(|value| !value.is_empty());
        let mut key = deployment.api_key.clone();
        if self.provider == ProviderId::JinaAi {
            // get_llm_provider fills a jina_ai deployment's base and key from its own environment first
            let jina_base = base
                .take()
                .or_else(|| family.host.jina_ai_api_base.clone())
                .unwrap_or_else(|| jina_embedding::DEFAULT_API_BASE.to_owned());
            key = key.or_else(|| family.host.jina_ai_api_key.clone());
            base = Some(jina_base);
        }
        let extra_headers = Headers::new();
        let environment: BTreeMap<String, String> = BTreeMap::new();
        let common = Common {
            provider: self.provider,
            model: &deployment.model,
            api_key: key.as_ref(),
            api_base: base.as_deref(),
            headers: None,
            extra_headers: &extra_headers,
            settings: &family.provider,
            host: &family.host,
            environment: &environment,
            timeout: deployment.timeout,
        };
        let prepared = match operation.kind() {
            RequestKind::Chat(chat) => chat::prepare(&common, &chat.request, false, deployment)?,
            RequestKind::Stream(chat) => chat::prepare(&common, &chat.request, true, deployment)?,
            RequestKind::Embedding(embedding) => embedding::prepare(&common, &embedding.request)?,
            RequestKind::Other => return Err(unavailable()),
        };
        Ok(PreparedRequest::EmbeddingRerank(prepared))
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        _deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        let PreparedRequest::EmbeddingRerank(inner) = prepared else {
            return Err(unavailable());
        };
        let call = &inner.0;
        let response = client
            .send_following(OutboundRequest::from(inner))
            .await
            .map_err(OperationError::from)?;
        // a successful stream keeps the body unbuffered for the frame reader; a failure still buffers its error body
        if call.stream && response.response.status().is_success() {
            return Ok(Upstream::Streaming(response));
        }
        let mut buffered = response
            .buffered(client.limits.body_bytes)
            .await
            .map_err(OperationError::from)?;
        // not one of the four transforms reports response headers, so a buffered answer forwards none of them
        buffered.headers = HeaderMap::new();
        Ok(Upstream::Buffered(buffered))
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        let PreparedRequest::EmbeddingRerank(inner) = prepared else {
            return Err(unavailable());
        };
        let call = &inner.0;
        match upstream {
            Upstream::Buffered(buffered) => {
                let response = success(buffered)?;
                let answer = decode::answer(&call.decode, &response)?;
                answer::project(answer, call.client_model.as_deref())
            }
            Upstream::Streaming(response) => {
                let Decode::CohereChat(chat) = &call.decode else {
                    return Err(OperationError::UnsupportedOperation {
                        provider: Self::NAME.to_owned(),
                        operation: String::from("stream"),
                    });
                };
                Ok(stream::answer(chat, response))
            }
            Upstream::Anthropic(_) => Err(OperationError::UnsupportedOperation {
                provider: Self::NAME.to_owned(),
                operation: String::from("stream"),
            }),
        }
    }
}
