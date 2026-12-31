use super::convert::{builtin_messages, convert, messages_from_builtin, typed_from};
use super::messages::{optional, text_of};
use super::params::drop_params_flag;
use crate::completion_request::Preparation;
use crate::completion_request::args::JsonObject;
use crate::completion_request::error::{CompletionRequestError, RequestResult};
use crate::completion_request::ports::ParameterMappingRequest;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::extra_body::{
    ProviderSpecificRequest, add_provider_specific_params,
};
use betterlite_context::non_default_params::filters::apply_openai_param_overrides;
use betterlite_context::non_default_params::function_fallback::pre_process_optional_params;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_context::non_default_params::names::DEFAULT_CHAT_COMPLETION_PARAMS;
use betterlite_context::non_default_params::pre_process::{
    PreProcessOptions, PreProcessRequest, base_pre_process_params, pre_process_non_default_params,
};
use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_models::decisions::Json;
use betterlite_models::params::{ChatParameters, ParameterPolicy};
use betterlite_prompts::builtin::Field;
use betterlite_prompts::factory::custom::function_call_prompt;
use serde::Serialize;
use std::mem::take;
fn override_field<T>(params: &mut JsonObject, name: &str, value: Option<&T>) -> RequestResult<()>
where
    T: Serialize + ?Sized,
{
    params.shift_remove(name);
    if let Some(given) = value {
        params.insert(
            name.to_owned(),
            serde_json::from_value(serde_json::to_value(given)?)?,
        );
    }
    Ok(())
}
// LiteLLM's optional_param_args: the only names that reach get_optional_params; every other kwarg stays in non_default_params.
const NAMED_ARGUMENT_KEYS: &[&str] = &[
    "functions",
    "function_call",
    "temperature",
    "top_p",
    "n",
    "stream",
    "stream_options",
    "stop",
    "max_tokens",
    "max_completion_tokens",
    "modalities",
    "prediction",
    "audio",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "user",
    "model",
    "custom_llm_provider",
    "response_format",
    "seed",
    "tools",
    "tool_choice",
    "max_retries",
    "logprobs",
    "top_logprobs",
    "api_version",
    "parallel_tool_calls",
    "messages",
    "reasoning_effort",
    "verbosity",
    "thinking",
    "web_search_options",
    "include_server_side_tool_invocations",
    "safety_identifier",
    "service_tier",
    "store",
    "prompt_cache_key",
    "allowed_openai_params",
    "base_model",
];
fn named_arguments(state: &Preparation<'_>) -> RequestResult<JsonObject> {
    let encoded = serde_json::to_value(state.args)?;
    let mut params: JsonObject = serde_json::from_value(encoded)?;
    params.retain(|name, value| {
        NAMED_ARGUMENT_KEYS.contains(&name.as_str()) && !matches!(value, Json::Null)
    });
    params.insert(String::from("model"), Json::Text(state.call.model.clone()));
    params.insert(
        String::from("messages"),
        convert::<Json, _>(&state.call.messages)?,
    );
    override_field(
        &mut params,
        "custom_llm_provider",
        state.call.custom_llm_provider.as_deref(),
    )?;
    override_field(&mut params, "tools", state.call.tools.as_ref())?;
    override_field(&mut params, "stop", state.stop.as_ref())?;
    override_field(&mut params, "tool_choice", state.tool_choice.as_ref())?;
    override_field(&mut params, "thinking", state.thinking.as_ref())?;
    override_field(&mut params, "max_retries", state.call.max_retries.as_ref())?;
    override_field(&mut params, "base_model", state.call.base_model.as_ref())?;
    override_field(
        &mut params,
        "allowed_openai_params",
        Some(&allowed_params(state)?),
    )?;
    Ok(params)
}
struct MappingInputs {
    named: Params,
    extra: Params,
    additional_drop: Vec<String>,
    allowed: Vec<String>,
    provider: String,
}
fn allowed_params(state: &Preparation<'_>) -> RequestResult<Vec<String>> {
    let mut allowed =
        optional::<Vec<String>>(&state.kwargs, "allowed_openai_params")?.unwrap_or_default();
    let bridged = state.call.model_info.get("mode").and_then(text_of) == Some("responses");
    if bridged && !state.skip_bridge {
        allowed.push(String::from("reasoning_effort"));
    }
    Ok(allowed)
}
fn parameter_policy(state: &Preparation<'_>, inputs: &MappingInputs) -> ParameterPolicy {
    let dropped = state.settings.drop_params == Some(true)
        || drop_params_flag(&state.kwargs).unwrap_or(false);
    ParameterPolicy {
        drop_params: dropped,
        // the mapper refuses nested paths, and provider_params deletes them once the mapping is done
        additional_drop_params: inputs
            .additional_drop
            .iter()
            .filter(|name| !name.contains(['.', '[']))
            .cloned()
            .collect(),
        allowed_openai_params: inputs.allowed.clone(),
    }
}
fn chat_parameters(params: &Params) -> RequestResult<ChatParameters> {
    let object = convert::<JsonObject, _>(params)?;
    let encoded = serde_json::to_value(&object)?;
    serde_json::from_value(encoded).map_err(|source| CompletionRequestError::Field {
        field: "parameters",
        source,
    })
}
fn apply_function_fallback(
    state: &mut Preparation<'_>,
    params: &mut Params,
    pre_adds: bool,
) -> RequestResult<()> {
    if !(state.settings.flags.add_function_to_prompt || pre_adds) {
        return Ok(());
    }
    let Some(given) = params.remove("functions_unsupported_model") else {
        return Ok(());
    };
    let functions: Vec<Field> =
        typed_from(&convert::<Json, _>(&given)?, "functions_unsupported_model")?;
    let messages = builtin_messages(&state.call.messages)?;
    state.call.messages = messages_from_builtin(&function_call_prompt(&messages, &functions)?)?;
    Ok(())
}
fn map_options(
    state: &mut Preparation<'_>,
    inputs: &MappingInputs,
    mapper: Option<&dyn OptionalParamsMapper>,
) -> RequestResult<Params> {
    let policy = parameter_policy(state, inputs);
    let mut special = pre_process_non_default_params(
        &PreProcessRequest {
            passed_params: &inputs.named,
            special_params: &inputs.extra,
            custom_llm_provider: &inputs.provider,
            additional_drop_params: &inputs.additional_drop,
            provider_config: mapper,
        },
        PreProcessOptions {
            remove_sensitive_keys: false,
            add_provider_specific_params: false,
        },
    )?;
    let optional = pre_process_optional_params(&inputs.named, &mut special, &inputs.provider);
    let mapping = state
        .ports
        .model_metadata
        .parameter_mapping(&ParameterMappingRequest {
            model: &state.call.model,
            custom_llm_provider: &inputs.provider,
            base_model: state.call.base_model.as_deref(),
            parameters: &chat_parameters(&special)?,
            policy: &policy,
        })?;
    let standard = serde_json::to_value(&mapping.standard)?;
    let mut params: Params = serde_json::from_value(standard)?;
    let fields = serde_json::to_value(&mapping.provider_fields)?;
    params.extend(serde_json::from_value::<Params>(fields)?);
    state.call.options.dropped_fields = mapping.dropped_fields;
    let mut optional_params = optional.optional_params;
    apply_function_fallback(state, &mut optional_params, optional.add_function_to_prompt)?;
    params.extend(optional_params);
    state.call.options.params = params;
    Ok(special)
}
fn provider_params(
    state: &mut Preparation<'_>,
    inputs: &MappingInputs,
    mapper: Option<&dyn OptionalParamsMapper>,
    special: &mut Params,
) -> RequestResult<()> {
    let request = PreProcessRequest {
        passed_params: &inputs.named,
        special_params: &inputs.extra,
        custom_llm_provider: &inputs.provider,
        additional_drop_params: &inputs.additional_drop,
        provider_config: mapper,
    };
    let mut passed = base_pre_process_params(&request, DEFAULT_CHAT_COMPLETION_PARAMS, &[]);
    // get_optional_params pops base_model as a routing hint, so an Azure row's base model never reaches extra_body
    passed.passed_params.remove("base_model");
    let openai_params: Vec<&str> = DEFAULT_CHAT_COMPLETION_PARAMS.split_whitespace().collect();
    let provider_request = ProviderSpecificRequest {
        passed_params: &passed.passed_params,
        custom_llm_provider: &inputs.provider,
        openai_params: &openai_params,
        additional_drop_params: &inputs.additional_drop,
    };
    let options = take(&mut state.call.options.params);
    let merged = add_provider_specific_params(options, &provider_request)?;
    let overridden = apply_openai_param_overrides(merged, special, &inputs.allowed);
    state.call.options.params = apply_nested_drop_params(overridden, &inputs.additional_drop)?;
    state.call.options.seal_credentials()?;
    Ok(())
}
fn processed_non_default(
    inputs: &MappingInputs,
    mapper: Option<&dyn OptionalParamsMapper>,
) -> RequestResult<JsonObject> {
    let processed = pre_process_non_default_params(
        &PreProcessRequest {
            passed_params: &inputs.named,
            special_params: &inputs.extra,
            custom_llm_provider: &inputs.provider,
            additional_drop_params: &inputs.additional_drop,
            provider_config: mapper,
        },
        PreProcessOptions {
            remove_sensitive_keys: true,
            add_provider_specific_params: true,
        },
    )?;
    convert::<JsonObject, _>(&processed)
}
pub(crate) fn assemble(state: &mut Preparation<'_>, provider: &str) -> RequestResult<()> {
    let additional_drop =
        optional::<Vec<String>>(&state.kwargs, "additional_drop_params")?.unwrap_or_default();
    let allowed = allowed_params(state)?;
    let inputs = MappingInputs {
        named: convert::<Params, _>(&named_arguments(state)?)?,
        extra: convert::<Params, _>(&state.non_default)?,
        additional_drop,
        allowed,
        provider: provider.to_owned(),
    };
    let chat_policy = state.ports.model_metadata.chat_policy(
        &state.call.model,
        &inputs.provider,
        state.call.base_model.as_deref(),
    );
    let mut special = map_options(state, &inputs, chat_policy.mapper)?;
    provider_params(state, &inputs, chat_policy.mapper, &mut special)?;
    state.call.non_default_params = processed_non_default(&inputs, chat_policy.mapper)?;
    Ok(())
}
