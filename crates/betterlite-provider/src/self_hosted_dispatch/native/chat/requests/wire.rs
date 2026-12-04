use std::collections::BTreeMap;

use betterlite_prompts::arguments::json::Json;
use http::HeaderMap;
use indexmap::IndexMap;
use url::form_urlencoded;

use crate::ollama_chat::config::{OllamaChatConfig, complete_url as ollama_chat_url};
use crate::ollama_chat::request::{
    RequestInput as OllamaChatRequestInput, transform_request as ollama_chat_request,
};
use crate::ollama_generate::config::complete_url as ollama_generate_url;
use crate::ollama_generate::request::{
    RequestInput as GenerateRequestInput, RequestParams, async_transform_request,
};
use crate::operation::OperationError;
use crate::petals::request::RequestBody as PetalsRequestBody;
use crate::prepared::body;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::triton::config::{complete_url as triton_url, validate_environment as triton_headers};
use crate::triton::router::TritonRequest;

use super::super::super::{ChatCall, header_map, raised};
use super::{Prepared, Reply, Style};

mod render;

// Each native member builds its own wire request; shared reply sending happens in the parent module.
pub(super) async fn prepare(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
) -> Result<Prepared, OperationError> {
    match call.member {
        SelfHosted::Ollama => generate(call, runtime).await,
        SelfHosted::OllamaChat => chat(call),
        SelfHosted::Triton => triton(call, runtime).await,
        SelfHosted::Petals => petals(call, runtime).await,
        SelfHosted::HostedVllm
        | SelfHosted::Vllm
        | SelfHosted::Oobabooga
        | SelfHosted::Lemonade
        | SelfHosted::DockerModelRunner
        | SelfHosted::Llamafile
        | SelfHosted::LmStudio
        | SelfHosted::Xinference => Err(raised(
            None,
            String::from("the native request selected an unexpected member"),
        )),
    }
}

async fn generate(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
) -> Result<Prepared, OperationError> {
    let headers = header_map(call.headers.as_ref())?;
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
    let request_data = body::convert(&generated)?;
    Ok(Prepared {
        url: ollama_generate_url(call.api_base.as_deref()),
        headers,
        encoded: serde_json::to_vec(&generated)
            .map_err(|source| OperationError::Encode { source })?,
        style: if call.stream {
            Style::Stream
        } else {
            Style::Raw
        },
        reply: Reply::Generate(request_data),
    })
}

fn chat(call: &ChatCall) -> Result<Prepared, OperationError> {
    let headers = header_map(call.headers.as_ref())?;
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
    let request_data = body::convert(&request)?;
    Ok(Prepared {
        url: ollama_chat_url(call.api_base.as_deref()),
        headers,
        encoded: serde_json::to_vec(&request)
            .map_err(|source| OperationError::Encode { source })?,
        style: if call.stream {
            Style::Stream
        } else {
            Style::Raw
        },
        reply: Reply::Chat(request_data, litellm_params),
    })
}

async fn triton(call: &ChatCall, runtime: &SelfHostedRuntime) -> Result<Prepared, OperationError> {
    let base = call.api_base.as_deref().ok_or_else(|| {
        raised(
            None,
            String::from("api_base is required for a Triton request"),
        )
    })?;
    let request = render::triton_body(call, runtime, base).await?;
    let streaming = streaming_flag(request, call.stream);
    Ok(Prepared {
        url: triton_url(Some(base), call.stream)
            .map_err(|error| raised(error.status(), error.to_string()))?,
        headers: triton_headers(),
        encoded: serde_json::to_vec(&streaming)
            .map_err(|source| OperationError::Encode { source })?,
        style: if call.stream {
            Style::Stream
        } else {
            Style::Json
        },
        reply: Reply::Triton {
            base: base.to_owned(),
        },
    })
}

async fn petals(call: &ChatCall, runtime: &SelfHostedRuntime) -> Result<Prepared, OperationError> {
    let request = render::petals_body(call, runtime).await?;
    let url = call.api_base.as_deref().ok_or_else(|| {
        raised(
            None,
            String::from("api_base is required for a petals request"),
        )
    })?;
    Ok(Prepared {
        url: url.to_owned(),
        headers: HeaderMap::new(),
        encoded: form_body(&request).into_bytes(),
        style: Style::Form,
        reply: Reply::Petals(request),
    })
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

// The petals handler posts a dict the way httpx encodes a form: every value as its Python text, a list repeated once per item.
fn form_body(body: &PetalsRequestBody) -> String {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("model", &body.model);
    form.append_pair("inputs", body.inputs.as_deref().unwrap_or(""));
    for (name, value) in &body.parameters {
        if let Json::List(items) = value {
            for item in items {
                form.append_pair(name, &primitive(item));
            }
        } else {
            form.append_pair(name, &primitive(value));
        }
    }
    form.finish()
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
