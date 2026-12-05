use std::collections::BTreeMap;

use betterlite_prompts::builtin::{Field, Message as BuiltinMessage};
use chrono::Utc;
use indexmap::IndexMap;
use serde::Serialize;

use crate::ollama_chat::config::OllamaChatConfig;
use crate::ollama_chat::request::{
    OllamaChatRequest, RequestInput as ChatInput, transform_request as chat_request,
};
use crate::ollama_generate::request::{
    OllamaGenerateRequest, RequestInput as GenerateInput, RequestParams, async_transform_request,
};
use crate::operation::OperationError;
use crate::petals::config::{PetalsConfig, max_new_tokens_default as petals_max_tokens};
use crate::petals::request::{RequestBody as PetalsRequestBody, RequestContext};
use crate::prepared::body;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::native::{ChatCall, raised};
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::triton::generate::{TritonGenerateConfig, max_tokens_default as triton_max_tokens};
use crate::triton::request::TransformInput;
use crate::triton::router::{TritonRequest, transform_request as triton_request};

use super::super::super::replies;

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum RenderedRequest {
    Generate(Box<OllamaGenerateRequest>),
    Chat(Box<OllamaChatRequest>),
    Triton(Box<TritonRequest>),
    Petals(Box<PetalsRequestBody>),
}

pub(super) async fn request(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
) -> Result<RenderedRequest, OperationError> {
    match call.member {
        SelfHosted::Ollama => Ok(RenderedRequest::Generate(Box::new(
            generate(call, runtime).await?,
        ))),
        SelfHosted::OllamaChat => {
            let config = OllamaChatConfig::default();
            let input = ChatInput {
                model: &call.model,
                messages: &call.messages,
                optional_params: &call.optional_params,
            };
            let chat = chat_request(&input, &config)
                .map_err(|error| raised(error.status(), error.to_string()))?;
            Ok(RenderedRequest::Chat(Box::new(chat)))
        }
        SelfHosted::Triton | SelfHosted::Petals => prompted(call, runtime).await,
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
) -> Result<OllamaGenerateRequest, OperationError> {
    let params = RequestParams {
        custom_prompt_dict: None,
        text_completion: call.text_completion,
    };
    let custom_prompts = BTreeMap::new();
    let input = GenerateInput {
        model: &call.model,
        messages: &call.messages,
        optional_params: &call.optional_params,
        params: &params,
        custom_prompts: &custom_prompts,
    };
    async_transform_request(&input, &runtime.fetcher)
        .await
        .map_err(|error| raised(error.status(), error.to_string()))
}

async fn prompted(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
) -> Result<RenderedRequest, OperationError> {
    let messages = replies::builtin_messages(&call.messages)?;
    let now = Utc::now();
    if call.member == SelfHosted::Triton {
        let max_tokens_default = triton_max_tokens(&runtime.environment)
            .map_err(|error| raised(error.status(), error.to_string()))?;
        let config = TritonGenerateConfig {
            prompts: &runtime.prompt_factory,
            now,
            max_tokens_default,
        };
        let request = infer_or_generate(&config, call, &messages).await?;
        return Ok(RenderedRequest::Triton(Box::new(request)));
    }
    let config = petals_config(&runtime.environment)?;
    let custom_prompts = BTreeMap::new();
    let context = RequestContext {
        config: &config,
        prompts: &runtime.prompt_factory,
        custom_prompts: &custom_prompts,
        now,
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
    Ok(RenderedRequest::Petals(Box::new(request)))
}

fn petals_config(environment: &BTreeMap<String, String>) -> Result<PetalsConfig, OperationError> {
    let max_new_tokens = petals_max_tokens(environment)
        .map_err(|error| raised(error.status(), error.to_string()))?;
    Ok(PetalsConfig {
        max_length: None,
        max_new_tokens,
        do_sample: None,
        temperature: None,
        top_k: None,
        top_p: None,
        repetition_penalty: None,
    })
}

async fn infer_or_generate(
    config: &TritonGenerateConfig<'_>,
    call: &ChatCall,
    messages: &[BuiltinMessage],
) -> Result<TritonRequest, OperationError> {
    let base = call.api_base.as_deref().ok_or_else(|| {
        raised(
            None,
            String::from("api_base is required for a Triton request"),
        )
    })?;
    let optional: IndexMap<String, Field> = body::convert(call.optional_params.clone())?;
    let input = TransformInput {
        model: &call.model,
        messages,
        optional_params: &optional,
    };
    let mut request = triton_request(config, base, &input)
        .await
        .map_err(|error| raised(error.status(), error.to_string()))?;
    if call.stream
        && let TritonRequest::Generate(generate) = &mut request
    {
        generate.stream = true;
    }
    Ok(request)
}
