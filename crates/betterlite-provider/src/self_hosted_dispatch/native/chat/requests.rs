use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_prompts::arguments::json::Json;
use http::HeaderMap;
use http::HeaderValue;
use indexmap::IndexMap;

use crate::operation::{OperationError, success};
use crate::petals::request::RequestBody as PetalsRequestBody;
use crate::prepared::Upstream;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::triton::router::{TritonReply, transform_response as triton_reply};

use super::super::counter::RuntimeCount;
use super::super::{Body, ChatCall, failure, post, raised, stream_request};
use super::replies;

mod response;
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

// The four members transform the request themselves, then share one send and reply path.
pub(in crate::self_hosted_dispatch::native) async fn execute(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
    client: &ProxiedClient,
) -> Result<Upstream, OperationError> {
    let prepared = wire::prepare(call, runtime).await?;
    if matches!(&prepared.style, Style::Stream) {
        return stream_request(
            client,
            &prepared.url,
            prepared.headers,
            &prepared.encoded,
            call.timeout,
        )
        .await;
    }
    let (response, stage) = send(client, prepared, call.timeout).await?;
    let checked = if matches!(&stage, Reply::Petals(_)) {
        response
    } else {
        success(response)?
    };
    reply(call, runtime, stage, checked).await
}

async fn send(
    client: &ProxiedClient,
    prepared: Prepared,
    timeout: Duration,
) -> Result<(UpstreamResponse, Reply), OperationError> {
    let Prepared {
        url,
        headers,
        encoded,
        style,
        reply: stage,
    } = prepared;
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
    let response = post(client, &url, headers, body, timeout).await?;
    Ok((response, stage))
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
    let chat = match stage {
        Reply::Generate(request_data) => {
            response::generate_reply(call, &counter, &request_data, &checked.body).await?
        }
        Reply::Chat(request_data, litellm_params) => {
            response::chat_reply(
                call,
                &counter,
                &request_data,
                &litellm_params,
                &checked.body,
            )
            .await?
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
        Reply::Petals(request) => response::petal_reply(call, &counter, &request, &checked).await?,
    };
    buffered_reply(&chat, checked)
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
