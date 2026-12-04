use std::collections::BTreeMap;

use betterlite_prompts::arguments::json::Json;
use betterlite_prompts::builtin::Field;
use chrono::Utc;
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
use crate::petals::config::{PetalsConfig, max_new_tokens_default as petals_max_tokens};
use crate::petals::request::{RequestBody as PetalsRequestBody, RequestContext};
use crate::prepared::body;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::triton::config::{complete_url as triton_url, validate_environment as triton_headers};
use crate::triton::generate::{TritonGenerateConfig, max_tokens_default as triton_max_tokens};
use crate::triton::request::TransformInput;
use crate::triton::router::{TritonRequest, transform_request as triton_request};

use super::super::super::{ChatCall, header_map, raised};
use super::super::replies;
use super::{Prepared, Reply, Style};

// Each native member builds its own wire request; shared reply sending happens in the parent module.
pub(super) async fn prepare(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
) -> Result<Prepared, OperationError> {
    match call.member {
        SelfHosted::Ollama => {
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
        SelfHosted::OllamaChat => {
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
        SelfHosted::Triton => {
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
            Ok(Prepared {
                url: triton_url(Some(base), call.stream)
                    .map_err(|error| raised(error.status(), error.to_string()))?,
                headers: triton_headers(),
                encoded: serde_json::to_vec(&request)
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
        SelfHosted::Petals => {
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
            Ok(Prepared {
                url: url.to_owned(),
                headers: HeaderMap::new(),
                encoded: form_body(&request).into_bytes(),
                style: Style::Form,
                reply: Reply::Petals(request),
            })
        }
        _ => Err(raised(
            None,
            String::from("the native request selected an unexpected member"),
        )),
    }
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
