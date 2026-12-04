use std::collections::BTreeMap;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_prompts::arguments::json::Json;
use http::HeaderMap;
use http::HeaderValue;
use indexmap::IndexMap;

use crate::ollama_chat::ids::RandomIds;
use crate::ollama_chat::reply::{
    ReplyInput as OllamaChatReplyInput, transform_response as ollama_chat_reply,
};
use crate::ollama_generate::reply::{
    ReplyInput as GenerateReplyInput, transform_response as ollama_generate_reply,
};
use crate::operation::{OperationError, success};
use crate::petals::error::PetalsError;
use crate::petals::reply::{ReplyInput as PetalsReplyInput, transform_response as petals_reply};
use crate::petals::request::RequestBody as PetalsRequestBody;
use crate::prepared::Upstream;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::triton::router::{TritonReply, transform_response as triton_reply};

use super::super::counter::RuntimeCount;
use super::super::{Body, ChatCall, header_map, post, raised, stream_request};
use super::replies;

mod wire;

// How the member's body travels: its stream, or the buffered post shape LiteLLM's httpx call gives it.
enum Style {
    Stream,
    Raw,
    Json,
    Form,
}

// The member-specific values the reply transform reads after the response arrives.
enum Reply {
    Generate(IndexMap<String, Json>),
    Chat(IndexMap<String, Json>, IndexMap<String, Json>),
    Triton { base: String },
    Petals(PetalsRequestBody),
}

struct Prepared {
    url: String,
    headers: HeaderMap,
    encoded: Vec<u8>,
    style: Style,
    reply: Reply,
}

pub(super) fn prepared(
    url: String,
    headers: HeaderMap,
    encoded: Vec<u8>,
    style: Style,
    reply: Reply,
) -> Prepared {
    Prepared {
        url,
        headers,
        encoded,
        style,
        reply,
    }
}

// The four members transform the request themselves, then share one send and reply path.
pub(in crate::self_hosted_dispatch::native) async fn execute(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
    client: &ProxiedClient,
) -> Result<Upstream, OperationError> {
    let prepared = wire::prepare(call, runtime).await?;
    let Prepared {
        url,
        headers,
        encoded,
        style,
        reply: stage,
    } = prepared;
    if matches!(&style, Style::Stream) {
        return stream_request(client, &url, headers, &encoded, call.timeout).await;
    }
    let response = send(client, &url, headers, encoded, style, call.timeout).await?;
    let checked = if matches!(&stage, Reply::Petals(_)) {
        response
    } else {
        success(response)?
    };
    reply(call, runtime, stage, checked).await
}

async fn send(
    client: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
    encoded: Vec<u8>,
    style: Style,
    timeout: std::time::Duration,
) -> Result<UpstreamResponse, OperationError> {
    let body = match style {
        Style::Stream => {
            return Err(failure(String::from(
                "stream was sent as a buffered request",
            )));
        }
        Style::Raw => Body::Raw(encoded),
        Style::Json => Body::Followed(RequestBody::Json(encoded)),
        Style::Form => Body::Followed(RequestBody::Bytes {
            content_type: HeaderValue::from_static("application/x-www-form-urlencoded"),
            data: encoded,
        }),
    };
    post(client, url, headers, body, timeout).await
}

async fn reply(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
    stage: Reply,
    checked: UpstreamResponse,
) -> Result<Upstream, OperationError> {
    let counter = RuntimeCount {
        counter: runtime.counter.as_ref(),
        model: &call.model,
    };
    let ids = RandomIds;
    let chat = match stage {
        Reply::Generate(request_data) => {
            let reply = ollama_generate_reply(
                &GenerateReplyInput {
                    model: &call.model,
                    body: &checked.body,
                    request_data: &request_data,
                    created: system_clock(),
                },
                &counter,
                &ids,
            )
            .await
            .map_err(|error| raised(error.status(), error.to_string()))?;
            replies::chat_response(
                replies::ChatReply::Ollama(reply),
                call.client_model.as_deref(),
            )
        }
        Reply::Chat(request_data, litellm_params) => {
            let reply = ollama_chat_reply(
                &OllamaChatReplyInput {
                    model: &call.model,
                    body: &checked.body,
                    request_data: &request_data,
                    litellm_params: &litellm_params,
                    messages: &call.messages,
                    created: system_clock(),
                },
                &counter,
                &ids,
            )
            .await
            .map_err(|error| raised(error.status(), error.to_string()))?;
            replies::chat_response(
                replies::ChatReply::Ollama(reply),
                call.client_model.as_deref(),
            )
        }
        Reply::Triton { base } => {
            let reply = triton_reply(&base, checked.status, &checked.body)
                .map_err(|error| raised(error.status(), error.to_string()))?;
            let text = match reply {
                TritonReply::Generate(generate) => generate.text,
                TritonReply::Infer(infer) => infer.text,
            };
            replies::triton_response(&call.model, text, call.client_model.as_deref())
        }
        Reply::Petals(request) => {
            let headers = response_headers(&checked.headers);
            let reply = petals_reply(
                &PetalsReplyInput {
                    body: &checked.body,
                    status: checked.status,
                    headers: &headers,
                    prompt: request.inputs.as_deref(),
                    model: &call.model,
                    created: system_clock(),
                },
                &counter,
            )
            .await
            .map_err(petals_failure)?;
            replies::chat_response(
                replies::ChatReply::Petals(reply),
                call.client_model.as_deref(),
            )
        }
    };
    buffered_reply(&chat, checked)
}

fn petals_failure(error: PetalsError) -> OperationError {
    let headers = header_map(Some(&error.headers)).unwrap_or_default();
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status: error.status_code,
            headers,
            body: error.message.into_bytes(),
        }),
    }
}

fn response_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (name, value) in headers {
        if let Ok(text) = value.to_str() {
            map.insert(name.as_str().to_owned(), text.to_owned());
        }
    }
    map
}

fn buffered_reply(
    chat: &ChatResponse,
    response: UpstreamResponse,
) -> Result<Upstream, OperationError> {
    let body = serde_json::to_vec(chat).map_err(|source| OperationError::Encode { source })?;
    Ok(Upstream::Buffered(UpstreamResponse {
        status: response.status,
        headers: response.headers,
        body,
    }))
}
