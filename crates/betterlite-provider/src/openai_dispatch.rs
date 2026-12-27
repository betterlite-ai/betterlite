use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::credentials::stream_options::apply_stream_options;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::Deserialize;

use crate::aiohttp_openai_dispatch::AiohttpChatResponse;
use crate::bedrock_dispatch::frames::projection::ReportedCost;
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult, RequestKind, success,
};
use crate::prepared::body::headers::openai_headers;
use crate::prepared::body::{authorization_value, chat_fields, encode, parse, request_fields};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedKind, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use crate::transform_retry::{TransformRetry, send_with_retry};

pub mod call;
pub mod compose;
pub mod dispatch;
pub mod error;
#[cfg(any(test, feature = "testing"))]
pub mod fixtures;
pub mod headers;
pub mod logging;
pub mod metadata;
mod system_first;
mod tests;
pub mod text;
pub mod transport;

// the executor's embedding path caps a provider answer at 32 MiB
const EMBEDDING_BODY_LIMIT: usize = 0x0200_0000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenAi;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenAiRequest;

// The text branch's results; a projected text reply is a chat completion and travels in that variant instead.
pub enum OpenAiResult {
    Text(Box<JsonValue>),
    TextStream(Box<CompletionStream>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenAiPrepared;

impl Adapter for OpenAi {
    const NAME: &'static str = "openai";

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        match request.kind() {
            RequestKind::Chat(chat) => chat_request(chat, deployment, catalog, false),
            RequestKind::Stream(chat) => chat_request(chat, deployment, catalog, true),
            RequestKind::Embedding(embedding) => embedding_request(embedding, deployment),
            RequestKind::Other => Err(unsupported()),
        }
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        send_with_retry(client, prepared, deployment, self).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        match (prepared.kind(), upstream) {
            (PreparedKind::Chat(chat), Upstream::Buffered(response)) => {
                if let Some(limit) = recovery::output_limit(chat, &response)? {
                    return Ok(limit);
                }
                let checked = success(response)?;
                completion(&checked.body, chat.client_model.as_deref())
                    .map(OperationResult::Chat)
                    .map_err(|source| OperationError::Decode {
                        operation: "chat",
                        source,
                    })
            }
            (PreparedKind::Stream(_), Upstream::Streaming(response)) => {
                Ok(OperationResult::Stream(Box::new(response)))
            }
            // a refused stream arrives as a finished body, which the caller renders as the provider's own error
            (PreparedKind::Stream(chat), Upstream::Buffered(response)) => {
                if let Some(limit) = recovery::output_limit(chat, &response)? {
                    return Ok(limit);
                }
                success(response)?;
                Err(unsupported())
            }
            (PreparedKind::Embedding(embedding), Upstream::Buffered(response)) => {
                let mut decoded: EmbeddingResponse = parse(response, "embedding")?;
                decoded.model = embedding.client_model.clone().unwrap_or(decoded.model);
                Ok(OperationResult::Embedding(Box::new(decoded)))
            }
            (PreparedKind::Chat(_) | PreparedKind::Embedding(_), Upstream::Streaming(_))
            | (
                PreparedKind::Other,
                Upstream::Buffered(_) | Upstream::Streaming(_) | Upstream::Anthropic(_),
            )
            | (
                PreparedKind::Chat(_) | PreparedKind::Stream(_) | PreparedKind::Embedding(_),
                Upstream::Anthropic(_),
            ) => Err(unsupported()),
        }
    }
}

#[derive(Deserialize)]
struct ReplyExtras {
    choices: Vec<ChoiceExtras>,
    usage: Option<UsageExtras>,
}

#[derive(Deserialize)]
struct UsageExtras {
    cost: Option<ReportedCost>,
}

#[derive(Deserialize)]
struct ChoiceExtras {
    message: MessageExtras,
}

#[derive(Deserialize)]
struct MessageExtras {
    provider_specific_fields: Option<IndexMap<String, JsonValue>>,
}

fn completion(body: &[u8], model: Option<&str>) -> serde_json::Result<ChatCompletion> {
    let mut reply = serde_json::from_slice::<ChatResponse>(body)?.for_client(model);
    let extras: ReplyExtras = serde_json::from_slice(body)?;
    if let Some(cost) = extras.usage.and_then(|usage| usage.cost) {
        let value = serde_json::to_value(cost)?;
        reply.usage.passthrough.insert(String::from("cost"), value);
    }
    if extras
        .choices
        .iter()
        .all(|row| row.message.provider_specific_fields.is_none())
    {
        return Ok(ChatCompletion::OpenAi(Box::new(reply)));
    }
    // Only the extended chat shape can carry provider fields alongside the normalized refusal.
    let mut extended: AiohttpChatResponse = serde_json::from_value(serde_json::to_value(&reply)?)?;
    extended.usage = reply.usage;
    extended.service_tier = reply.service_tier;
    for (choice, extra) in extended.choices.iter_mut().zip(extras.choices) {
        let fields = choice.message.extra.get_mut("provider_specific_fields");
        let original = extra.message.provider_specific_fields;
        if let (Some(JsonValue::Object(normalized)), Some(mut given)) = (fields, original) {
            given.extend(normalized.drain(..));
            *normalized = given;
        }
    }
    Ok(ChatCompletion::AiohttpOpenAi(Box::new(extended)))
}

fn unsupported() -> OperationError {
    OperationError::UnsupportedOperation {
        provider: String::from(OpenAi::NAME),
        operation: String::from("provider endpoint"),
    }
}

fn chat_request(
    chat: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let absent = !chat.request.stream
        && chat
            .request
            .passthrough
            .contains_key(TEXT_COMPLETION_STREAM_ABSENT);
    let mut fields = chat_fields(&chat.request, &chat.model, catalog, deployment)?;
    system_first::instructions_first(&mut fields, deployment)?;
    fields.shift_remove(TEXT_COMPLETION_STREAM_ABSENT);
    stream_fields(&mut fields, &chat.request, deployment, absent);
    let body = encode(fields)?;
    let http = PreparedHttp {
        method: Method::POST,
        url: deployment.endpoint.clone(),
        headers: openai_headers(deployment, Some(&chat.request))?,
        body,
        deadline: deployment.timeout,
        body_limit: None,
    };
    // LiteLLM's for _ in range(2) resend loop runs only when litellm.drop_params is on
    let retry = if deployment.global_drop_params {
        TransformRetry::bounded(2)?
    } else {
        TransformRetry::DISABLED
    };
    let prepared = PreparedChat {
        http,
        retry,
        client_model: chat.request.model.clone(),
    };
    Ok(if stream {
        PreparedRequest::Stream(Box::new(prepared))
    } else {
        PreparedRequest::Chat(Box::new(prepared))
    })
}

// LiteLLM's experimental OpenAI handler writes the stream flag it got and adds no stream_options; the SDK pops the flag for buffered calls
fn stream_fields(
    fields: &mut IndexMap<String, JsonValue>,
    request: &ChatRequest,
    deployment: &Deployment,
    absent: bool,
) {
    let experimental = deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.hosted.experimental_handler);
    if experimental && !absent {
        fields.insert(String::from("stream"), JsonValue::Bool(request.stream));
    }
    if !experimental && request.stream {
        apply_stream_options(fields, &deployment.api_base);
    }
}

fn embedding_request(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let mut object = request_fields(&embedding.request, "embeddings")?;
    object.insert(
        String::from("model"),
        JsonValue::Text(embedding.model.clone()),
    );
    object.shift_remove("mock_response");
    object.shift_remove("mock_tool_calls");
    let bytes = encode(object)?;
    let authorization = deployment
        .credential()
        .ok_or(OperationError::MissingApiKey)?;
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        authorization_value(authorization.expose_secret())?,
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let http = PreparedHttp {
        method: Method::POST,
        url: deployment.endpoint_for("embeddings"),
        headers,
        body: bytes,
        deadline: deployment.timeout,
        body_limit: Some(EMBEDDING_BODY_LIMIT),
    };
    Ok(PreparedRequest::Embedding(Box::new(PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: embedding.request.model.clone(),
    })))
}

mod recovery;

#[cfg(test)]
mod reply_tests {
    use super::completion;
    use rstest::rstest;

    #[rstest]
    #[case::amount("0.00250000000000000001")]
    #[case::text(r#""0.003""#)]
    #[case::breakdown(r#"{"total_cost":0.125}"#)]
    fn search_and_reported_cost(#[case] cost: &str) {
        let body = r#"{"id":"one","object":"chat.completion","created":1,"model":"up","service_tier":"default","choices":[{"index":0,"message":{"role":"assistant","content":"fig","refusal":null,"provider_specific_fields":{"search_results":[{"file_id":"fig"}]}},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3,"cost":PRICE}}"#.replace("PRICE", cost);
        let answer = completion(body.as_bytes(), Some("client")).unwrap();
        let text = serde_json::to_string(&answer).unwrap();
        assert!(text.contains(r#""model":"client""#));
        assert!(text.contains(r#""service_tier":"default""#));
        assert!(text.contains(r#""search_results":[{"file_id":"fig"}]"#));
        assert!(text.contains(r#""refusal":null"#));
        assert!(text.contains(r#""total_tokens":3"#));
        assert!(text.contains(&format!(r#""cost":{cost}"#)));
    }
}
