use crate::chat::deployment::{ChatDeployment, DeploymentError, Provider};
use crate::chat::execution::ChatExecutor;
use crate::chat::{client_mock, mock_model};
use crate::openai_base_config::Object;
use betterlite_config::sections::mock_response::{failure::MockError, selection::resolve_mock};
use betterlite_http::{error::HttpError, proxy::JsonPost, proxy::UpstreamResponse};
use http::HeaderMap;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Number, Value};
use serde_with::{As, TryFromInto, TryFromIntoRef};
use std::num::TryFromIntError;
use std::time::{Duration, Instant};
use thiserror::Error;

pub mod reply_error;
mod tests;
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum EmbeddingInput {
    Text(String),
    Texts(Vec<String>),
    Tokens(Vec<u32>),
    TokenLists(Vec<Vec<u32>>),
}
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct EmbeddingRequest {
    pub model: Option<String>,
    pub input: EmbeddingInput,
    pub encoding_format: Option<EncodingFormat>,
    pub dimensions: Option<u32>,
    pub user: Option<String>,
    #[serde(flatten)]
    pub passthrough: IndexMap<String, Value>,
}
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EncodingFormat {
    Float,
    Base64,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct EmbeddingResponse {
    pub object: String,
    #[serde(
        deserialize_with = "As::<Vec<TryFromInto<ResponseRow<u64>>>>::deserialize",
        serialize_with = "As::<Vec<TryFromIntoRef<Box<RawValue>>>>::serialize"
    )]
    pub data: Vec<EmbeddingRecord>,
    pub model: String,
    pub usage: EmbeddingUsage,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ResponseRow<Index, Object = String, Vector = EmbeddingVector> {
    pub object: Object,
    pub embedding: Vector,
    pub index: Index,
}
pub type EmbeddingRecord = ResponseRow<u32>;
impl TryFrom<ResponseRow<u64>> for EmbeddingRecord {
    type Error = TryFromIntError;
    fn try_from(mut row: ResponseRow<u64>) -> Result<Self, Self::Error> {
        if let EmbeddingVector::Score(score) = &mut row.embedding {
            score.index_high = u32::try_from(row.index >> u32::BITS)?;
            row.index &= u64::from(u32::MAX);
        }
        Ok(Self {
            object: row.object,
            embedding: row.embedding,
            index: u32::try_from(row.index)?,
        })
    }
}
impl EmbeddingRecord {
    #[must_use]
    pub fn wire(&self) -> ResponseRow<u64, &str, &EmbeddingVector> {
        let high = match &self.embedding {
            EmbeddingVector::Score(score) => score.index_high,
            EmbeddingVector::Base64(_) | EmbeddingVector::Floats(_) => 0,
        };
        ResponseRow {
            object: &self.object,
            embedding: &self.embedding,
            index: (u64::from(high) << u32::BITS).saturating_add(u64::from(self.index)),
        }
    }
}
impl TryFrom<&EmbeddingRecord> for Box<RawValue> {
    type Error = serde_json::Error;
    fn try_from(record: &EmbeddingRecord) -> Result<Self, Self::Error> {
        to_raw_value(&record.wire())
    }
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum EmbeddingVector {
    Base64(String),
    Floats(Vec<Number>),
    Score(SimilarityScore),
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct SimilarityScore {
    pub value: Number,
    // The adapter record holds the low bits of a score index.
    #[serde(skip)]
    pub index_high: u32,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct EmbeddingUsage {
    pub prompt_tokens: u32,
    #[serde(default)]
    pub completion_tokens: u32,
    pub completion_tokens_details: Option<CompletionTokensDetails>,
    pub prompt_tokens_details: Option<PromptTokensDetails>,
    pub total_tokens: u32,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CompletionTokensDetails {
    pub reasoning_tokens: Option<u32>,
    pub audio_tokens: Option<u32>,
    pub accepted_prediction_tokens: Option<u32>,
    pub rejected_prediction_tokens: Option<u32>,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct BilledTokens {
    pub cached_tokens: Option<u32>,
    pub audio_tokens: Option<u32>,
    pub text_tokens: Option<u32>,
    pub image_tokens: Option<u32>,
    pub video_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_count: Option<u64>,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged, from = "BilledTokens")]
pub enum PromptTokensDetails {
    Billed(Box<BilledTokens>),
    Standard {
        cached_tokens: Option<u32>,
        audio_tokens: Option<u32>,
    },
}
impl From<BilledTokens> for PromptTokensDetails {
    fn from(details: BilledTokens) -> Self {
        if details.image_count.is_some() || details.query_count.is_some() {
            return Self::Billed(Box::new(details));
        }
        Self::Standard {
            cached_tokens: details.cached_tokens,
            audio_tokens: details.audio_tokens,
        }
    }
}
#[derive(Debug, Error)]
pub enum EmbeddingError {
    #[error("the request body is not a valid embeddings request: {source}")]
    Body { source: serde_json::Error },
    #[error("betterlite does not support the {name} request parameter yet")]
    Unsupported { name: String },
    #[error("the request could not be written as JSON: {source}")]
    Encode { source: serde_json::Error },
    #[error("the provider answer is not an embeddings response: {source}")]
    Decode { source: serde_json::Error },
    #[error("the embeddings endpoint could not be built: {source}")]
    Endpoint { source: DeploymentError },
    #[error("the provider could not be reached: {source}")]
    Http { source: HttpError },
    #[error("the provider answered with status {}", .response.status)]
    Provider { response: Box<UpstreamResponse> },
    #[error("no model_list entry is named {model}")]
    UnknownModel { model: String },
    #[error("betterlite does not serve {model} embeddings yet")]
    UnsupportedProvider { model: String },
    // LiteLLM's LiteLLMUnknownProvider: no built-in arm and no custom_provider_map entry serves the provider
    #[error("the {provider} provider does not serve embeddings")]
    UnknownProvider { provider: String },
    #[error("no API key is set for this deployment, in litellm_settings or in OPENAI_API_KEY")]
    MissingApiKey,
    #[error("the mock embedding answer failed: {source}")]
    Mock {
        #[from]
        source: MockError,
    },
}
pub struct EmbeddingOutcome {
    pub response: EmbeddingResponse,
    pub upstream: UpstreamResponse,
    pub upstream_time: Duration,
}

impl EmbeddingRequest {
    pub fn parse(bytes: &[u8]) -> Result<Self, EmbeddingError> {
        let request: Self =
            serde_json::from_slice(bytes).map_err(|source| EmbeddingError::Body { source })?;
        // LiteLLM rejects these mock controls before routing.
        for name in request.passthrough.keys() {
            if matches!(name.as_str(), "mock_delay" | "mock_timeout") {
                return Err(EmbeddingError::Unsupported { name: name.clone() });
            }
        }
        Ok(request)
    }
}
pub async fn send(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
) -> Result<EmbeddingOutcome, EmbeddingError> {
    let mut outcome =
        if let Some(mock) = mocked_embedding(executor, deployment, &request.passthrough)? {
            mock
        } else {
            let payload = post(deployment, request)?;
            let started = Instant::now();
            let upstream = executor
                .client
                .post_json(payload)
                .await
                .map_err(|source| EmbeddingError::Http { source })?;
            if upstream.status >= 400 {
                return Err(EmbeddingError::Provider {
                    response: Box::new(upstream),
                });
            }
            EmbeddingOutcome {
                upstream_time: started.elapsed(),
                response: serde_json::from_slice(&upstream.body)
                    .map_err(|source| EmbeddingError::Decode { source })?,
                upstream,
            }
        };
    if let Some(model) = &request.model {
        model.as_str().clone_into(&mut outcome.response.model);
    }
    Ok(outcome)
}
fn mocked_embedding(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    passthrough: &IndexMap<String, Value>,
) -> Result<Option<EmbeddingOutcome>, EmbeddingError> {
    let (client_response, client_tool_calls) = client_mock(passthrough, executor.mock.permission)
        .map_err(|source| EmbeddingError::Body { source })?;
    let plan = resolve_mock(
        executor.mock.responses.get(&deployment.model_id),
        client_response.as_ref(),
        client_tool_calls.as_deref(),
        None,
    );
    // LiteLLM mocks an embedding only when mock_response itself is set, unlike the chat path
    let Some(mock) = plan.and_then(|resolved| resolved.response) else {
        return Ok(None);
    };
    Ok(Some(EmbeddingOutcome {
        response: (executor.mock_embedding)(Some(mock), mock_model(&deployment.litellm_model))?,
        upstream: UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: Vec::new(),
        },
        upstream_time: Duration::ZERO,
    }))
}
fn post(
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
) -> Result<JsonPost, EmbeddingError> {
    let model = match &deployment.provider {
        Provider::OpenAi { model } => model,
        Provider::Unsupported { model } => {
            return Err(EmbeddingError::UnsupportedProvider {
                model: model.clone(),
            });
        }
    };
    let authorization = deployment
        .credential()
        .ok_or(EmbeddingError::MissingApiKey)?;
    let mut object = serde_json::to_value(request)
        .and_then(serde_json::from_value::<Object>)
        .map_err(|source| EmbeddingError::Body { source })?;
    object.insert(String::from("model"), Value::String(model.to_owned()));
    // the mock control fields are read before the call and never reach the provider
    object.remove("mock_response");
    object.remove("mock_tool_calls");
    let url = deployment
        .endpoint_for("embeddings")
        .map_err(|source| EmbeddingError::Endpoint { source })?;
    Ok(JsonPost {
        url,
        authorization,
        headers: Vec::new(),
        body: serde_json::to_vec(&object).map_err(|source| EmbeddingError::Encode { source })?,
        timeout: deployment.timeout,
        body_limit: 0x0200_0000,
    })
}
