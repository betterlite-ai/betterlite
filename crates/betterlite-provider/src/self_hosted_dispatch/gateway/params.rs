use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::extra_body::{
    ProviderSpecificRequest, add_provider_specific_params,
};
use betterlite_context::non_default_params::filters::apply_openai_param_overrides;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::projections::reasoning_effort::ThinkingBudgetThresholds;
use betterlite_openai::compatible_wire::ChatParams;
use betterlite_openai::hosted_vllm;
use betterlite_openai::local_servers::{docker_model_runner, lm_studio};
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers as OpenAiHeaders, Object as OpenAiObject,
    OpenAiConfig, OpenAiSettings,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::builtin::Field;
use indexmap::IndexMap;

use crate::ollama_chat::config as chat_config;
use crate::ollama_generate::config as generate_config;
use crate::operation::{ChatOperation, OperationError};
use crate::petals::config as petals_config;
use crate::prepared::body;
use crate::prepared::body::stream_options::sdk_stream_options;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT as STREAM_ABSENT;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::logging;
use crate::triton::config as triton_config;

use super::{TEXT_COMPLETION_ROUTE, dispatch_error, raised};

pub(crate) mod embedding;

// get_optional_params for the member: the supported list, the member's map, the provider names, the allowed overrides, then the nested drops.
pub(super) fn chat_options(
    member: SelfHosted,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: bool,
) -> Result<Object, OperationError> {
    let mut fields = body::chat_request_fields(&operation.request)?;
    // the text route's streaming path names this key for native Lemonade, and no body carries it
    fields.params.shift_remove(TEXT_COMPLETION_ROUTE);
    // the bridge names this when the text arm's client sent no stream, and LiteLLM's text arm then sends none
    let absent = fields.params.shift_remove(STREAM_ABSENT).is_some();
    let supported = supported_names(member, &deployment.model, catalog);
    let (policy, _call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let mapping =
        body::listed_parameters(&fields.params, &supported, &deployment.model, deployment)?;
    let mut standard: OpenAiObject = body::convert(mapping.standard)?;
    // the chat route names its stream flag like any other kwarg, and the text arm names it only when its client did
    if !absent {
        standard.insert(
            String::from("stream"),
            body::convert(JsonValue::Bool(stream))?,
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

// _complete_custom_openai's members stream through openai_chat_completions; hosted_vllm, vllm, lemonade and oobabooga post through other handlers
pub(super) fn custom_openai_stream_options(
    member: SelfHosted,
    deployment: &Deployment,
    url: &str,
    optional: &mut Object,
) -> Result<(), OperationError> {
    if matches!(
        member,
        SelfHosted::LmStudio
            | SelfHosted::Xinference
            | SelfHosted::Llamafile
            | SelfHosted::DockerModelRunner
    ) {
        return sdk_stream_options(deployment, url, optional);
    }
    Ok(())
}

// the member config's get_supported_openai_params, which ChatParams answers for the same tags
pub(crate) fn supported_names(
    member: SelfHosted,
    model: &str,
    catalog: &CatalogCapabilities,
) -> Vec<&'static str> {
    // VLLMConfig extends HostedVLLMChatConfig and overrides nothing, so vllm checks and maps its params as hosted_vllm does
    if matches!(member, SelfHosted::HostedVllm | SelfHosted::Vllm) {
        return hosted_vllm::chat::supported_params(model, catalog);
    }
    // the native members each declare their own list, as their provider configs do
    if matches!(member, SelfHosted::Ollama) {
        return generate_config::SUPPORTED_OPENAI_PARAMS.to_vec();
    }
    if matches!(member, SelfHosted::OllamaChat) {
        return chat_config::SUPPORTED_OPENAI_PARAMS.to_vec();
    }
    if matches!(member, SelfHosted::Triton) {
        return triton_config::SUPPORTED_OPENAI_PARAMS.to_vec();
    }
    if matches!(member, SelfHosted::Petals) {
        return petals_config::SUPPORTED_OPENAI_PARAMS.to_vec();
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
    if member.is_native() {
        let requested: Object = body::convert(standard.clone())?;
        let mut mapped = Object::new();
        native_params(member, &requested, model, &mut mapped)?;
        return body::convert(mapped);
    }
    let base = OpenAiConfig {
        // every self-hosted member extends LiteLLM's plain OpenAIGPTConfig, without OpenAIConfig's unknown-model reasoning_effort
        family: ConfigFamily::Other,
        api_key: None,
        headers: OpenAiHeaders::new(),
        settings: OpenAiSettings::default(),
    };
    let mut optional = OpenAiObject::new();
    if matches!(member, SelfHosted::HostedVllm | SelfHosted::Vllm) {
        hosted_vllm::chat::ChatConfig {
            base,
            thresholds: ThinkingBudgetThresholds::default(),
        }
        .map_openai_params(model, standard, &mut optional, catalog)
        .map_err(|error| raised(None, error.to_string()))?;
    } else if matches!(member, SelfHosted::DockerModelRunner) {
        let docker = docker_model_runner::ChatConfig { base };
        let requested = body::convert(standard.clone())?;
        docker.map_openai_params(model, &requested, &mut optional, catalog);
    } else if matches!(member, SelfHosted::Lemonade) {
        ChatParams {
            config: &base,
            catalog,
            replace_max_completion_tokens: true,
        }
        .map(model, standard, &mut optional);
    } else if matches!(member, SelfHosted::LmStudio) {
        lm_studio::ChatConfig { base }.map_openai_params(model, standard, &mut optional, catalog);
    } else {
        base.map_params(model, standard, &mut optional, catalog);
    }
    body::convert(optional)
}

fn native_params(
    member: SelfHosted,
    requested: &Object,
    model: &str,
    mapped: &mut Object,
) -> Result<(), OperationError> {
    match member {
        SelfHosted::Triton => {
            let fields: IndexMap<String, Field> = body::convert(requested.clone())?;
            let mut output: IndexMap<String, Field> = IndexMap::new();
            triton_config::map_openai_params(&fields, &mut output);
            *mapped = body::convert(output)?;
        }
        SelfHosted::Ollama => generate_config::map_openai_params(requested, mapped, model)
            .map_err(|error| raised(error.status(), error.to_string()))?,
        SelfHosted::OllamaChat => chat_config::map_openai_params(requested, mapped, model)
            .map_err(|error| raised(error.status(), error.to_string()))?,
        SelfHosted::Petals => petals_config::map_openai_params(requested, mapped),
        SelfHosted::HostedVllm
        | SelfHosted::Vllm
        | SelfHosted::Oobabooga
        | SelfHosted::Lemonade
        | SelfHosted::DockerModelRunner
        | SelfHosted::Llamafile
        | SelfHosted::LmStudio
        | SelfHosted::Xinference => {
            return Err(raised(
                None,
                String::from("unexpected native parameter provider"),
            ));
        }
    }
    Ok(())
}
