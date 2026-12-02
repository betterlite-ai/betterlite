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
use indexmap::IndexMap;
use serde_json::Number;

use crate::operation::{ChatOperation, EmbeddingOperation, OperationError};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::logging;

use super::{TEXT_COMPLETION_ROUTE, dispatch_error, raised};

// main.py's default_params: never a provider argument, so a body field of this name stays out of the params
const EXCLUDED: &str = "user dimensions request_timeout api_base api_version api_key deployment_id \
    organization base_url default_headers timeout max_retries encoding_format aembedding \
    extra_headers";

// get_optional_params for the member: the stream usage policy, the supported list, the member's map, the provider names, the allowed overrides, then the nested drops.
pub(super) fn chat_options(
    member: SelfHosted,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    always_include_stream_usage: Option<bool>,
    stream: bool,
) -> Result<Object, OperationError> {
    let mut fields = body::chat_request_fields(&operation.request)?;
    // the text route's bridge names this key, so the policy never mistakes /v1/completions for the chat route
    let route = if fields.params.shift_remove(TEXT_COMPLETION_ROUTE).is_some() {
        Route::TextCompletion
    } else {
        Route::Chat
    };
    let supported = supported_names(member, &deployment.model, catalog);
    apply_stream_usage(
        &mut fields.params,
        stream,
        route,
        always_include_stream_usage,
        supported.contains(&"stream_options"),
    );
    let (policy, _call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let mapping =
        body::listed_parameters(&fields.params, &supported, &deployment.model, deployment)?;
    let mut standard: OpenAiObject = body::convert(mapping.standard)?;
    // the router's stream flag is a request kwarg, so the member's map sees it like any other name
    if stream {
        standard.insert(
            String::from("stream"),
            body::convert(JsonValue::Bool(true))?,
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

// The route a call arrived on: the proxy adds stream usage only for acompletion unless always_include_stream_usage is on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Chat,
    TextCompletion,
}

// _stream_usage_tracking_updates: the proxy's policy over the request's own options, before get_optional_params drops or checks them.
fn apply_stream_usage(
    params: &mut IndexMap<String, JsonValue>,
    stream: bool,
    route: Route,
    always_include: Option<bool>,
    supports_stream_options: bool,
) {
    if !stream {
        return;
    }
    if always_include == Some(true) {
        if missing_include_usage(params) {
            merge_include_usage(params);
        }
        return;
    }
    if always_include == Some(false) || route == Route::TextCompletion || !supports_stream_options {
        return;
    }
    // a caller's include_usage true asks for the usage chunk itself, so the merge would only rewrite its own value
    if matches!(
        params.get("stream_options"),
        Some(JsonValue::Object(options)) if matches!(options.get("include_usage"), Some(JsonValue::Bool(true)))
    ) {
        return;
    }
    merge_include_usage(params);
}

// with always_include_stream_usage on, the proxy only completes options that carry no include_usage, and leaves any other value alone
fn missing_include_usage(params: &IndexMap<String, JsonValue>) -> bool {
    match params.get("stream_options") {
        None => true,
        Some(JsonValue::Object(options)) => !options.contains_key("include_usage"),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Text(_)
            | JsonValue::Array(_),
        ) => false,
    }
}

// the caller's own options stay, and a value that is not an object is replaced, as the proxy's merge does
fn merge_include_usage(params: &mut IndexMap<String, JsonValue>) {
    if let Some(JsonValue::Object(options)) = params.get_mut("stream_options") {
        options.insert(String::from("include_usage"), JsonValue::Bool(true));
        return;
    }
    params.insert(
        String::from("stream_options"),
        JsonValue::Object(IndexMap::from([(
            String::from("include_usage"),
            JsonValue::Bool(true),
        )])),
    );
}

fn supported_names(
    member: SelfHosted,
    model: &str,
    catalog: &CatalogCapabilities,
) -> Vec<&'static str> {
    if matches!(member, SelfHosted::HostedVllm) {
        return hosted_vllm::chat::supported_params(model, catalog);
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
