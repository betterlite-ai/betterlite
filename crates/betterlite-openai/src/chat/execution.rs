use betterlite_config::vertex::VertexDispatchSettings;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, StreamResponse, UpstreamResponse};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_redact::secret::Redactor;
use http::header::{ACCEPT, AUTHORIZATION};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use indexmap::IndexMap;
use rand::rngs::StdRng;
use secrecy::ExposeSecret as _;
use serde_json::{Map, Value};
use thiserror::Error;
use url::Url;
use uuid::Uuid;

use crate::chat::deployment::request_params::merged_request;
use crate::chat::deployment::vertex::VertexChatDispatch;
use crate::chat::deployment::{ChatDeployment, Provider};
use crate::chat::response::ChatResponse;
use crate::chat::{ChatRequest, MockChatBuilder, MockEmbeddingBuilder, MockSettings, RequestError};
use crate::credentials::stream_options::apply_stream_options;
use crate::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, OpenAiConfig, OpenAiSettings,
};
use transport_failure::http_failure;

// LiteLLM's DEFAULT_CHAT_COMPLETION_PARAM_VALUES: these go through the OpenAI parameter policy, the rest are forwarded
const KNOWN_PARAMS: &str = "functions function_call temperature top_p n stream stream_options stop max_tokens max_completion_tokens modalities prediction audio presence_penalty frequency_penalty logit_bias user model custom_llm_provider response_format seed tools tool_choice max_retries logprobs top_logprobs extra_headers api_version parallel_tool_calls drop_params allowed_openai_params additional_drop_params messages reasoning_effort verbosity thinking web_search_options include_server_side_tool_invocations service_tier safety_identifier prompt_cache_key prompt_cache_retention store metadata context_management";

#[derive(Debug, Error)]
pub enum ChatError {
    #[error("no model_list entry is named {model}")]
    UnknownModel { model: String },
    #[error("betterlite does not serve {provider} chat completions")]
    UnknownProvider { provider: String },
    #[error(transparent)]
    Request {
        #[from]
        source: RequestError,
    },
    #[error("betterlite does not support streaming through the buffered chat completion path")]
    Streaming,
    #[error("betterlite does not serve {model} chat completions yet")]
    UnsupportedProvider { model: String },
    #[error("no API key is set for this deployment, in litellm_settings or in OPENAI_API_KEY")]
    MissingApiKey,
    #[error("the provider did not answer within the deployment timeout")]
    Timeout,
    #[error("the provider answered with status {}", .response.status)]
    Provider { response: Box<UpstreamResponse> },
    #[error("the request could not be written as JSON: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
    #[error("the provider answer is not a chat completion: {source}")]
    Decode {
        #[source]
        source: serde_json::Error,
    },
    #[error("the provider answer is larger than betterlite accepts")]
    TooLarge,
    #[error("the provider could not be reached: {source}")]
    Http {
        #[source]
        source: TransportError,
    },
}

pub struct ChatOutcome {
    pub response: ChatResponse,
    pub upstream: UpstreamResponse,
    pub upstream_time: Duration,
}

pub struct ChatExecutor {
    pub vertex_dispatch_settings: VertexDispatchSettings,
    // the whole vertex_ai chat composition, built at startup beside the credential and token state
    pub vertex_chat: Option<Arc<dyn VertexChatDispatch>>,
    pub client: ProxiedClient,
    pub deployments: Vec<ChatDeployment>,
    pub catalog: CatalogCapabilities,
    pub random: Mutex<StdRng>,
    pub clock: fn() -> u64,
    pub next_id: fn() -> Uuid,
    pub mock: MockSettings,
    pub mock_chat: MockChatBuilder,
    pub mock_embedding: MockEmbeddingBuilder,
    // built once at startup and shared by every request that renders a provider error
    pub redactor: Redactor,
    // the bundled model cost map, parsed once at startup; the server state reads it here instead of parsing it again
    pub bundled_catalog: Arc<ModelCatalog>,
}

impl ChatExecutor {
    pub async fn send(
        &self,
        deployment: &ChatDeployment,
        request: &ChatRequest,
    ) -> Result<ChatOutcome, ChatError> {
        if request.stream {
            return Err(ChatError::Streaming);
        }
        if let Some(outcome) = mock::answer(self, deployment, request).await? {
            return Ok(outcome);
        }
        let outbound = self.outbound(deployment, request)?;
        let started = Instant::now();
        let client = self.client_for(deployment);
        let upstream = client
            .send_following(outbound)
            .await
            .map_err(http_failure)?
            .buffered(client.limits.body_bytes)
            .await
            .map_err(http_failure)?;
        let upstream_time = started.elapsed();
        if upstream.status >= 400 {
            return Err(ChatError::Provider {
                response: Box::new(upstream),
            });
        }
        let decoded: ChatResponse = serde_json::from_slice(&upstream.body)
            .map_err(|source| ChatError::Decode { source })?;
        Ok(ChatOutcome {
            response: decoded.for_client(request.model.as_deref()),
            upstream,
            upstream_time,
        })
    }

    pub async fn stream(
        &self,
        deployment: &ChatDeployment,
        request: &ChatRequest,
    ) -> Result<StreamResponse, ChatError> {
        let outbound = self.outbound(deployment, request)?;
        let client = self.client_for(deployment);
        let response = client
            .send_following(outbound)
            .await
            .map_err(http_failure)?;
        if !response.response.status().is_success() {
            let upstream = response
                .buffered(client.limits.body_bytes)
                .await
                .map_err(http_failure)?;
            return Err(ChatError::Provider {
                response: Box::new(upstream),
            });
        }
        Ok(response)
    }

    fn client_for(&self, deployment: &ChatDeployment) -> &ProxiedClient {
        self.client
            .deployments
            .get(&deployment.model_id)
            .unwrap_or(&self.client)
    }

    fn outbound(
        &self,
        deployment: &ChatDeployment,
        request: &ChatRequest,
    ) -> Result<OutboundRequest, ChatError> {
        let model = servable(deployment)?;
        let body = serde_json::to_vec(&self.body(deployment, request, model)?)
            .map_err(|source| ChatError::Encode { source })?;
        let mut headers = HeaderMap::new();
        let authorization = deployment.credential().ok_or(ChatError::MissingApiKey)?;
        headers.insert(
            AUTHORIZATION,
            header_value(authorization.expose_secret(), "authorization")?,
        );
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        if let Some(organization) = &deployment.organization {
            headers.insert(
                HeaderName::from_static("openai-organization"),
                header_value(organization, "openai-organization")?,
            );
        }
        Ok(OutboundRequest {
            method: Method::POST,
            url: deployment.endpoint.clone(),
            query: Vec::new(),
            headers,
            body: RequestBody::Json(body),
            deadline: deployment.timeout,
        })
    }

    fn body(
        &self,
        deployment: &ChatDeployment,
        request: &ChatRequest,
        model: &str,
    ) -> Result<Map<String, Value>, ChatError> {
        let merged = merged_request(deployment, request);
        let Value::Object(mut requested) =
            serde_json::to_value(merged).map_err(|source| ChatError::Encode { source })?
        else {
            return Ok(Map::new());
        };
        let messages = requested
            .remove("messages")
            .unwrap_or(Value::Array(Vec::new()));
        requested.remove("model");
        requested.remove("stream");
        // the mock control fields are read here and never reach the provider
        requested.remove("mock_response");
        requested.remove("mock_tool_calls");
        let (known, forwarded): (Map<String, Value>, Map<String, Value>) = requested
            .into_iter()
            .partition(|(name, _)| KNOWN_PARAMS.split(' ').any(|known| known == name));
        let policy = OpenAiConfig {
            family: ConfigFamily::OpenAi,
            api_key: None,
            headers: Headers::new(),
            settings: OpenAiSettings::default(),
        };
        let mut optional = Map::new();
        policy.map_params(model, &known, &mut optional, &self.catalog);
        if request.stream {
            optional.insert(String::from("stream"), Value::Bool(true));
            optional = sdk_stream_options(optional, &deployment.endpoint)?;
        }
        optional.extend(forwarded);
        Ok(policy.request_body(model, messages, &optional))
    }
}

fn servable(deployment: &ChatDeployment) -> Result<&str, ChatError> {
    match &deployment.provider {
        Provider::OpenAi { model } => Ok(model),
        Provider::Unsupported { model } => Err(ChatError::UnsupportedProvider {
            model: model.clone(),
        }),
    }
}

// the OpenAI handler's streaming() adds get_stream_options over the base it posts to
fn sdk_stream_options(
    optional: Map<String, Value>,
    endpoint: &Url,
) -> Result<Map<String, Value>, ChatError> {
    let mut options: IndexMap<String, JsonValue> = serde_json::from_value(Value::Object(optional))
        .map_err(|source| ChatError::Encode { source })?;
    apply_stream_options(&mut options, endpoint.as_str());
    let encoded = serde_json::to_value(options).map_err(|source| ChatError::Encode { source })?;
    serde_json::from_value(encoded).map_err(|source| ChatError::Encode { source })
}

fn header_value(text: &str, name: &str) -> Result<HeaderValue, ChatError> {
    HeaderValue::try_from(text).map_err(|source| ChatError::Http {
        source: TransportError::InvalidHeader {
            name: name.to_owned(),
            source,
        },
    })
}

mod mock;
mod tests;
mod transport_failure;
