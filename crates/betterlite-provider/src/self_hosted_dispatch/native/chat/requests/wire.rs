use betterlite_prompts::arguments::json::Json;
use http::HeaderMap;
use indexmap::IndexMap;
use url::form_urlencoded;

use crate::ollama_chat::config::complete_url as ollama_chat_url;
use crate::ollama_generate::config::complete_url as ollama_generate_url;
use crate::operation::OperationError;
use crate::petals::request::RequestBody as PetalsRequestBody;
use crate::prepared::body;
use crate::prepared::body::headers::wire::sources_map;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::triton::config::{complete_url as triton_url, validate_environment as triton_headers};

use self::render::RenderedRequest;
use super::super::super::{ChatCall, raised};
use super::{Prepared, Reply, Style};

mod render;

pub(super) async fn prepare(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
) -> Result<Prepared, OperationError> {
    let request = render::request(call, runtime).await?;
    let encoded = match &request {
        RenderedRequest::Petals(petals) => form_body(petals).into_bytes(),
        RenderedRequest::Generate(_) | RenderedRequest::Chat(_) | RenderedRequest::Triton(_) => {
            serde_json::to_vec(&request).map_err(|source| OperationError::Encode { source })?
        }
    };
    let (url, headers, buffered) = connection(call)?;
    let style = if call.stream && call.member != SelfHosted::Petals {
        Style::Stream
    } else {
        buffered
    };
    let reply = reply_state(request, call)?;
    Ok(Prepared {
        url,
        headers,
        encoded,
        style,
        reply,
    })
}

fn connection(call: &ChatCall) -> Result<(String, HeaderMap, Style), OperationError> {
    let base = call.api_base.as_deref();
    match call.member {
        SelfHosted::Ollama | SelfHosted::OllamaChat => {
            let url = if call.member == SelfHosted::Ollama {
                ollama_generate_url(base)
            } else {
                ollama_chat_url(base)
            };
            Ok((url, sources_map(call.headers.clone())?, Style::Raw))
        }
        SelfHosted::Triton => {
            let url = triton_url(base, call.stream)
                .map_err(|error| raised(error.status(), error.to_string()))?;
            Ok((url, triton_headers(), Style::Json))
        }
        SelfHosted::Petals => {
            let url = base.ok_or_else(|| {
                raised(
                    None,
                    String::from("api_base is required for a petals request"),
                )
            })?;
            Ok((url.to_owned(), HeaderMap::new(), Style::Form))
        }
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

fn reply_state(request: RenderedRequest, call: &ChatCall) -> Result<Reply, OperationError> {
    Ok(match request {
        RenderedRequest::Generate(generated) => Reply::Generate(body::convert(&generated)?),
        RenderedRequest::Chat(chat) => {
            let mut litellm_params: IndexMap<String, Json> = IndexMap::new();
            if let Some(name) = chat.function_name.clone() {
                litellm_params.insert(String::from("function_name"), name);
            }
            Reply::Chat(body::convert(&chat)?, litellm_params)
        }
        RenderedRequest::Triton(_) => Reply::Triton {
            base: call.api_base.clone().unwrap_or_default(),
        },
        RenderedRequest::Petals(petals) => Reply::Petals(*petals),
    })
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
