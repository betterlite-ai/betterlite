use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_prompts::arguments::json::Json;
use betterlite_prompts::builtin::Field;
use chrono::Utc;
use http::HeaderMap;
use indexmap::IndexMap;
use url::form_urlencoded;

use crate::ollama_chat::config::{OllamaChatConfig, complete_url as ollama_chat_url};
use crate::ollama_chat::ids::RandomIds;
use crate::ollama_chat::reply::{
    ReplyInput as OllamaChatReplyInput, transform_response as ollama_chat_reply,
};
use crate::ollama_chat::request::{
    RequestInput as OllamaChatRequestInput, transform_request as ollama_chat_request,
};
use crate::ollama_generate::config::complete_url as ollama_generate_url;
use crate::ollama_generate::reply::{
    ReplyInput as GenerateReplyInput, transform_response as ollama_generate_reply,
};
use crate::ollama_generate::request::{
    RequestInput as GenerateRequestInput, RequestParams, async_transform_request,
};
use crate::operation::{OperationError, success};
use crate::petals::config::{PetalsConfig, max_new_tokens_default as petals_max_tokens};
use crate::petals::error::PetalsError;
use crate::petals::reply::{ReplyInput as PetalsReplyInput, transform_response as petals_reply};
use crate::petals::request::{RequestBody as PetalsRequestBody, RequestContext};
use crate::prepared::Upstream;
use crate::prepared::body;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::triton::config::{complete_url as triton_url, validate_environment as triton_headers};
use crate::triton::generate::{TritonGenerateConfig, max_tokens_default as triton_max_tokens};
use crate::triton::request::TransformInput;
use crate::triton::router::{
    TritonReply, TritonRequest, transform_request as triton_request,
    transform_response as triton_reply,
};

use super::super::counter::RuntimeCount;
use super::super::{ChatCall, buffered, header_map, post_form, post_json, post_raw, raised};
use super::replies;

pub(super) async fn ollama(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
    client: &ProxiedClient,
) -> Result<Upstream, OperationError> {
    let params = RequestParams {
        custom_prompt_dict: None,
        text_completion: call.text_completion,
    };
    let custom_prompts = BTreeMap::new();
    let input = GenerateRequestInput {
        model: &call.model,
        messages: &call.messages,
        optional_params: &call.optional_params,
        params: &params,
        custom_prompts: &custom_prompts,
    };
    let generated = async_transform_request(&input, &runtime.fetcher)
        .await
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let url = ollama_generate_url(call.api_base.as_deref());
    let headers = header_map(call.headers.as_ref())?;
    if call.stream {
        return stream_request(client, &url, headers, &generated, call.timeout).await;
    }
    let encoded = encode(&generated)?;
    let response = post_raw(client, &url, headers, encoded, call.timeout).await?;
    let checked = success(response)?;
    let counter = RuntimeCount::new(runtime.counter.as_ref(), &call.model);
    let ids = RandomIds;
    let request_data: IndexMap<String, Json> = body::convert(&generated)?;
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
    let chat = replies::ollama_response(reply, call.client_model.as_deref());
    buffered_reply(&chat, checked)
}

pub(super) async fn ollama_chat(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
    client: &ProxiedClient,
) -> Result<Upstream, OperationError> {
    let config = OllamaChatConfig::default();
    let request = ollama_chat_request(
        &OllamaChatRequestInput {
            model: &call.model,
            messages: &call.messages,
            optional_params: &call.optional_params,
        },
        &config,
    )
    .map_err(|error| raised(error.status(), error.to_string()))?;
    let mut litellm_params: IndexMap<String, Json> = IndexMap::new();
    if let Some(name) = request.function_name.clone() {
        litellm_params.insert(String::from("function_name"), name);
    }
    let url = ollama_chat_url(call.api_base.as_deref());
    let headers = header_map(call.headers.as_ref())?;
    if call.stream {
        return stream_request(client, &url, headers, &request, call.timeout).await;
    }
    let encoded = encode(&request)?;
    let response = post_raw(client, &url, headers, encoded, call.timeout).await?;
    let checked = success(response)?;
    let request_data: IndexMap<String, Json> = body::convert(&request)?;
    let counter = RuntimeCount::new(runtime.counter.as_ref(), &call.model);
    let ids = RandomIds;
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
    let chat = replies::ollama_response(reply, call.client_model.as_deref());
    buffered_reply(&chat, checked)
}

pub(super) async fn triton(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
    client: &ProxiedClient,
) -> Result<Upstream, OperationError> {
    let base = call.api_base.as_deref().ok_or_else(|| {
        raised(
            None,
            String::from("api_base is required for a Triton request"),
        )
    })?;
    let max_tokens = triton_max_tokens(&runtime.environment)
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let config = TritonGenerateConfig {
        prompts: &runtime.prompt_factory,
        now: Utc::now(),
        max_tokens_default: max_tokens,
    };
    let optional: IndexMap<String, Field> = body::convert(call.optional_params.clone())?;
    let messages = replies::builtin_messages(&call.messages)?;
    let input = TransformInput {
        model: &call.model,
        messages: &messages,
        optional_params: &optional,
    };
    let request = triton_request(&config, base, &input)
        .await
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let request = streaming_flag(request, call.stream);
    let url = triton_url(Some(base), call.stream)
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let headers = triton_headers();
    if call.stream {
        return stream_request(client, &url, headers, &request, call.timeout).await;
    }
    let encoded = encode(&request)?;
    let response = post_json(client, &url, headers, &encoded, call.timeout).await?;
    let checked = success(buffered(response, client).await?)?;
    let reply = triton_reply(base, checked.status, &checked.body)
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let text = match reply {
        TritonReply::Generate(generate) => generate.text,
        TritonReply::Infer(infer) => infer.text,
    };
    let chat = replies::triton_response(&call.model, text, call.client_model.as_deref());
    buffered_reply(&chat, checked)
}

// LiteLLM's _add_stream_param_to_request_body writes stream=true after the transform; the Triton generate request keeps it as a field.
fn streaming_flag(request: TritonRequest, stream: bool) -> TritonRequest {
    match request {
        TritonRequest::Generate(mut generate) => {
            if stream {
                generate.stream = true;
            }
            TritonRequest::Generate(generate)
        }
        TritonRequest::Infer(infer) => TritonRequest::Infer(infer),
    }
}

pub(super) async fn petals(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
    client: &ProxiedClient,
) -> Result<Upstream, OperationError> {
    let max_tokens = petals_max_tokens(&runtime.environment)
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let config = PetalsConfig {
        max_length: None,
        max_new_tokens: max_tokens,
        do_sample: None,
        temperature: None,
        top_k: None,
        top_p: None,
        repetition_penalty: None,
    };
    let messages = replies::builtin_messages(&call.messages)?;
    let custom_prompts = BTreeMap::new();
    let context = RequestContext {
        config: &config,
        prompts: &runtime.prompt_factory,
        custom_prompts: &custom_prompts,
        now: Utc::now(),
    };
    let request = context
        .transform_request(
            &call.model,
            &messages,
            call.api_base.as_deref(),
            &call.optional_params,
        )
        .await
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let url = call.api_base.as_deref().ok_or_else(|| {
        raised(
            None,
            String::from("api_base is required for a petals request"),
        )
    })?;
    let form = form_body(&request);
    let response = post_form(client, url, HeaderMap::new(), form, call.timeout).await?;
    let checked = buffered(response, client).await?;
    let headers = response_headers(&checked.headers);
    let counter = RuntimeCount::new(runtime.counter.as_ref(), &call.model);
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
    let chat = replies::petals_response(reply, call.client_model.as_deref());
    buffered_reply(&chat, checked)
}

// The petals handler posts a dict the way httpx encodes a form: every value as its Python text, a list repeated once per item.
fn form_body(body: &PetalsRequestBody) -> String {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("model", &body.model);
    form.append_pair("inputs", body.inputs.as_deref().unwrap_or(""));
    for (name, value) in &body.parameters {
        push_parameter(&mut form, name, value);
    }
    form.finish()
}

fn push_parameter(form: &mut form_urlencoded::Serializer<String>, name: &str, value: &Json) {
    if let Json::List(items) = value {
        for item in items {
            form.append_pair(name, &primitive(item));
        }
        return;
    }
    form.append_pair(name, &primitive(value));
}

fn primitive(value: &Json) -> String {
    match value {
        Json::Null => String::new(),
        Json::Bool(true) => String::from("true"),
        Json::Bool(false) => String::from("false"),
        Json::Number(number) => number.to_string(),
        Json::Text(text) => text.clone(),
        Json::List(_) | Json::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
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

// A stream only hands its frames on when the provider accepted it; a failed stream buffers its body so decode reports the provider's own error.
async fn stream_request<T>(
    client: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
    body: &T,
    timeout: Duration,
) -> Result<Upstream, OperationError>
where
    T: serde::Serialize + ?Sized,
{
    let encoded = encode(body)?;
    let response = post_json(client, url, headers, &encoded, timeout).await?;
    if response.response.status().is_success() {
        return Ok(Upstream::Streaming(response));
    }
    Ok(Upstream::Buffered(buffered(response, client).await?))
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

fn encode<T>(body: &T) -> Result<Vec<u8>, OperationError>
where
    T: serde::Serialize + ?Sized,
{
    serde_json::to_vec(body).map_err(|source| OperationError::Encode { source })
}
