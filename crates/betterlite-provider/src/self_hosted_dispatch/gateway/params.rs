use betterlite_context::embedding_optional_params::embedding_optional_params;
use betterlite_context::embedding_optional_params::request::EmbeddingRequest as ParamsRequest;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::extra_body::{
    ProviderSpecificRequest, add_provider_specific_params,
};
use betterlite_context::non_default_params::filters::{
    apply_openai_param_overrides, filter_out_litellm_params,
};
use betterlite_context::non_default_params::mapper::{DropPolicy, OptionalParamsMapper};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::projections::reasoning_effort::ThinkingBudgetThresholds;
use betterlite_openai::compatible_wire::ChatParams;
use betterlite_openai::embedding::{EmbeddingRequest, EncodingFormat};
use betterlite_openai::hosted_vllm;
use betterlite_openai::local_servers::{docker_model_runner, lm_studio};
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers as OpenAiHeaders, Object as OpenAiObject,
    OpenAiConfig, OpenAiSettings,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::builtin::Field;
use indexmap::IndexMap;
use serde_json::Number;

use crate::operation::{ChatOperation, EmbeddingOperation, OperationError};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT as STREAM_ABSENT;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::logging;

use super::{TEXT_COMPLETION_ROUTE, dispatch_error, raised};

mod stream_usage;

use self::stream_usage::apply_stream_usage;

// main.py's default_params: never a provider argument, so a body field of this name stays out of the params
const EXCLUDED: &str = "user dimensions request_timeout api_base api_version api_key deployment_id \
    organization base_url default_headers timeout max_retries encoding_format aembedding \
    extra_headers";

// The chat route's stream values for get_optional_params: whether the call streams, and general_settings.always_include_stream_usage.
#[derive(Clone, Copy)]
pub(super) struct StreamUsage {
    pub(super) stream: bool,
    pub(super) always_include: Option<bool>,
}

// get_optional_params for the member: the stream usage policy, the supported list, the member's map, the provider names, the allowed overrides, then the nested drops.
pub(super) fn chat_options(
    member: SelfHosted,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    usage: StreamUsage,
) -> Result<Object, OperationError> {
    let mut fields = body::chat_request_fields(&operation.request)?;
    // the text route's streaming path names this key, so the policy never mistakes /v1/completions for the chat route
    let text_route = fields.params.shift_remove(TEXT_COMPLETION_ROUTE).is_some();
    // the bridge names this when the text arm's client sent no stream, and LiteLLM's text arm then sends none
    let absent = fields.params.shift_remove(STREAM_ABSENT).is_some();
    let supported = supported_names(member, &deployment.model, catalog);
    apply_stream_usage(&mut fields.params, usage, text_route, &supported);
    let (policy, _call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let mapping =
        body::listed_parameters(&fields.params, &supported, &deployment.model, deployment)?;
    let mut standard: OpenAiObject = body::convert(mapping.standard)?;
    // the chat route names its stream flag like any other kwarg, and the text arm names it only when its client did
    if !absent {
        standard.insert(
            String::from("stream"),
            body::convert(JsonValue::Bool(usage.stream))?,
        );
    }
    let mut optional_params: Params =
        body::convert(mapped(member, &standard, &deployment.model, catalog)?)?;
    let mut non_default: Params = body::convert(standard)?;
    let provider_params: Params = body::convert(mapping.provider_fields)?;
    let provider_request = ProviderSpecificRequest {
        passed_params: &provider_params,
        custom_llm_provider: member.slug(),
        // listed_parameters already separated the provider names from the OpenAI ones
        openai_params: &[],
        additional_drop_params: &policy.additional_drop_params,
    };
    optional_params = add_provider_specific_params(optional_params, &provider_request)
        .map_err(|error| raised(Some(error.status_code()), error.to_string()))?;
    optional_params = apply_openai_param_overrides(
        optional_params,
        &mut non_default,
        &policy.allowed_openai_params,
    );
    let mut ordered: IndexMap<String, JsonValue> = body::convert(optional_params)?;
    body::drop_nested_paths(&mut ordered, &policy.additional_drop_params)?;
    logging::convert(&ordered).map_err(dispatch_error)
}

// get_optional_params_embeddings for the member, over the body fields the route sent.
pub(super) fn embedding_options(
    member: SelfHosted,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<Object, OperationError> {
    let fields: IndexMap<String, JsonValue> = body::convert(operation.request.passthrough.clone())?;
    // the call's drop controls resolve against the deployment's, as get_optional_params takes them
    let (policy, call_drop) = body::parameter_policy(&fields, deployment)?;
    let kwargs: Params = body::convert(fields)?;
    let excluded: Vec<&str> = EXCLUDED.split_whitespace().collect();
    // the three controls are named arguments of get_optional_params_embeddings, never provider kwargs
    let mut filtered = filter_out_litellm_params(&kwargs, &excluded);
    filtered.retain(|key, _value| {
        !matches!(
            key.as_str(),
            "drop_params" | "additional_drop_params" | "allowed_openai_params"
        )
    });
    let passed = passed_params(&operation.request, &deployment.model, &filtered);
    let config = EmbeddingConfig { member };
    let (provider_config, mapper): (
        Option<&dyn OptionalParamsMapper>,
        Option<&dyn OptionalParamsMapper>,
    ) = if matches!(member, SelfHosted::HostedVllm) {
        (Some(&config), None)
    } else if matches!(member, SelfHosted::LmStudio) {
        (None, Some(&config))
    } else {
        (None, None)
    };
    let params = embedding_optional_params(&ParamsRequest {
        model: &deployment.model,
        custom_llm_provider: member.slug(),
        passed_params: &passed,
        special_params: &filtered,
        additional_drop_params: &policy.additional_drop_params,
        allowed_openai_params: &policy.allowed_openai_params,
        drop_policy: DropPolicy {
            drop_params: Some(call_drop),
            litellm_drop_params: deployment.global_drop_params,
        },
        provider_config,
        mapper,
        supported: None,
    })
    .map_err(|error| raised(Some(error.status_code()), error.to_string()))?;
    logging::convert(&params).map_err(dispatch_error)
}

// get_optional_params_embeddings' locals(): the named arguments plus the kwargs it was handed.
fn passed_params(request: &EmbeddingRequest, model: &str, filtered: &Params) -> Params {
    let mut passed = filtered.clone();
    passed.insert(String::from("model"), JsonValue::Text(model.to_owned()));
    if let Some(user) = &request.user {
        passed.insert(String::from("user"), JsonValue::Text(user.clone()));
    }
    if let Some(dimensions) = request.dimensions {
        passed.insert(
            String::from("dimensions"),
            JsonValue::Number(Number::from(dimensions)),
        );
    }
    if let Some(format) = request.encoding_format {
        passed.insert(
            String::from("encoding_format"),
            JsonValue::Text(encoding_text(format)),
        );
    }
    passed
}

fn encoding_text(format: EncodingFormat) -> String {
    match format {
        EncodingFormat::Float => String::from("float"),
        EncodingFormat::Base64 => String::from("base64"),
    }
}

fn supported_names(
    member: SelfHosted,
    model: &str,
    catalog: &CatalogCapabilities,
) -> Vec<&'static str> {
    if matches!(member, SelfHosted::HostedVllm) {
        return hosted_vllm::chat::supported_params(model, catalog);
    }
    // the native members each declare their own list, as their provider configs do
    if matches!(member, SelfHosted::Ollama) {
        return crate::ollama_generate::config::SUPPORTED_OPENAI_PARAMS.to_vec();
    }
    if matches!(member, SelfHosted::OllamaChat) {
        return crate::ollama_chat::config::SUPPORTED_OPENAI_PARAMS.to_vec();
    }
    if matches!(member, SelfHosted::Triton) {
        return crate::triton::config::SUPPORTED_OPENAI_PARAMS.to_vec();
    }
    if matches!(member, SelfHosted::Petals) {
        return crate::petals::config::SUPPORTED_OPENAI_PARAMS.to_vec();
    }
    let base = OpenAiConfig {
        // every other member extends LiteLLM's plain OpenAIGPTConfig, without OpenAIConfig's unknown-model reasoning_effort
        family: ConfigFamily::Other,
        api_key: None,
        headers: OpenAiHeaders::new(),
        settings: OpenAiSettings::default(),
    };
    base.supported_params(model, catalog)
}

// the member's own map_openai_params over the listed names
fn mapped(
    member: SelfHosted,
    standard: &OpenAiObject,
    model: &str,
    catalog: &CatalogCapabilities,
) -> Result<IndexMap<String, JsonValue>, OperationError> {
    let base = OpenAiConfig {
        // every self-hosted member extends LiteLLM's plain OpenAIGPTConfig, without OpenAIConfig's unknown-model reasoning_effort
        family: ConfigFamily::Other,
        api_key: None,
        headers: OpenAiHeaders::new(),
        settings: OpenAiSettings::default(),
    };
    let mut optional = OpenAiObject::new();
    if matches!(member, SelfHosted::HostedVllm) {
        hosted_vllm::chat::ChatConfig {
            base,
            thresholds: ThinkingBudgetThresholds::default(),
        }
        .map_openai_params(model, standard, &mut optional, catalog)
        .map_err(|error| raised(None, error.to_string()))?;
    } else if matches!(member, SelfHosted::DockerModelRunner) {
        let requested = body::convert(standard.clone())?;
        docker_model_runner::ChatConfig { base }.map_openai_params(
            model,
            &requested,
            &mut optional,
            catalog,
        );
    } else if matches!(member, SelfHosted::Lemonade) {
        ChatParams {
            config: &base,
            catalog,
            replace_max_completion_tokens: true,
        }
        .map(model, standard, &mut optional);
    } else if matches!(member, SelfHosted::Ollama) {
        let requested: Object = body::convert(standard.clone())?;
        let mut mapped = Object::new();
        crate::ollama_generate::config::map_openai_params(&requested, &mut mapped, model)
            .map_err(|error| raised(error.status(), error.to_string()))?;
        return body::convert(mapped);
    } else if matches!(member, SelfHosted::OllamaChat) {
        let requested: Object = body::convert(standard.clone())?;
        let mut mapped = Object::new();
        crate::ollama_chat::config::map_openai_params(&requested, &mut mapped, model)
            .map_err(|error| raised(error.status(), error.to_string()))?;
        return body::convert(mapped);
    } else if matches!(member, SelfHosted::Triton) {
        let requested: IndexMap<String, Field> = body::convert(standard.clone())?;
        let mut mapped: IndexMap<String, Field> = IndexMap::new();
        crate::triton::config::map_openai_params(&requested, &mut mapped);
        return body::convert(mapped);
    } else if matches!(member, SelfHosted::Petals) {
        let requested: Object = body::convert(standard.clone())?;
        let mut mapped = Object::new();
        crate::petals::config::map_openai_params(&requested, &mut mapped);
        return body::convert(mapped);
    } else if matches!(member, SelfHosted::LmStudio) {
        lm_studio::ChatConfig { base }.map_openai_params(model, standard, &mut optional, catalog);
    } else {
        base.map_params(model, standard, &mut optional, catalog);
    }
    body::convert(optional)
}

// The embedding configs get_optional_params_embeddings asks a member for: hosted_vllm maps its names, lm_studio lists none.
struct EmbeddingConfig {
    member: SelfHosted,
}

impl OptionalParamsMapper for EmbeddingConfig {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        if matches!(self.member, SelfHosted::HostedVllm) {
            return hosted_vllm::embedding::SUPPORTED_OPENAI_PARAMS
                .iter()
                .map(|name| (*name).to_owned())
                .collect();
        }
        if matches!(self.member, SelfHosted::LmStudio) {
            return lm_studio::EMBEDDING_SUPPORTED_PARAMS
                .iter()
                .map(|name| (*name).to_owned())
                .collect();
        }
        Vec::new()
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, MapperError> {
        if !matches!(self.member, SelfHosted::HostedVllm) {
            return Ok(optional_params);
        }
        let requested: OpenAiObject =
            body::convert(non_default_params.clone()).map_err(|error| mapper_error(&error))?;
        let mut existing: OpenAiObject =
            body::convert(optional_params).map_err(|error| mapper_error(&error))?;
        hosted_vllm::embedding::map_openai_params(&requested, &mut existing);
        body::convert(existing).map_err(|error| mapper_error(&error))
    }
}

fn mapper_error(error: &OperationError) -> MapperError {
    MapperError {
        status_code: 500,
        message: error.to_string(),
    }
}
