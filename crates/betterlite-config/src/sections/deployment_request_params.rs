use betterlite_models::decisions::Json;
use serde::Deserialize;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::parse_integer;
use crate::sections::Section;
use convert::{
    RawModalities, RawParam, Shape, check_shape, flag_param, modalities, number, parse_seed,
    resolved_scalar, text_param,
};

mod convert;
mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawDeployment {
    litellm_params: RawParams,
    model_info: RawInfo,
}

#[derive(Debug, Default, Deserialize)]
struct RawInfo {
    mode: Option<RawParam>,
}

// every OpenAI chat request param a deployment may carry; a flattened group would hide an unknown key from serde_ignored
#[derive(Debug, Default, Deserialize)]
struct RawParams {
    model: Option<RawParam>,
    custom_llm_provider: Option<RawParam>,
    temperature: Option<RawParam>,
    top_p: Option<RawParam>,
    #[serde(rename = "n")]
    choice_count: Option<RawParam>,
    max_tokens: Option<RawParam>,
    max_completion_tokens: Option<RawParam>,
    presence_penalty: Option<RawParam>,
    frequency_penalty: Option<RawParam>,
    seed: Option<RawParam>,
    top_logprobs: Option<RawParam>,
    reasoning_effort: Option<RawParam>,
    user: Option<RawParam>,
    service_tier: Option<RawParam>,
    prompt_cache_key: Option<RawParam>,
    prompt_cache_retention: Option<RawParam>,
    safety_identifier: Option<RawParam>,
    verbosity: Option<RawParam>,
    parallel_tool_calls: Option<RawParam>,
    logprobs: Option<RawParam>,
    store: Option<RawParam>,
    stop: Option<Json>,
    logit_bias: Option<Json>,
    response_format: Option<Json>,
    tools: Option<Json>,
    tool_choice: Option<Json>,
    modalities: Option<RawModalities>,
    prediction: Option<Json>,
    audio: Option<Json>,
    functions: Option<Json>,
    function_call: Option<Json>,
    thinking: Option<Json>,
    web_search_options: Option<Json>,
    metadata: Option<Json>,
    reasoning: Option<Json>,
    output_config: Option<Json>,
    extra_body: Option<Json>,
}

// the request params a deployment carries into every call, under the caller's own
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeploymentRequestParams {
    pub reasoning_effort: Option<String>,
    pub temperature: Option<Number>,
    pub top_p: Option<Number>,
    pub choice_count: Option<u32>,
    pub stop: Option<Json>,
    pub max_tokens: Option<u32>,
    pub max_completion_tokens: Option<u32>,
    pub presence_penalty: Option<Number>,
    pub frequency_penalty: Option<Number>,
    pub logit_bias: Option<Json>,
    pub user: Option<String>,
    pub response_format: Option<Json>,
    pub seed: Option<i64>,
    pub tools: Option<Json>,
    pub tool_choice: Option<Json>,
    pub parallel_tool_calls: Option<bool>,
    pub logprobs: Option<bool>,
    pub top_logprobs: Option<u32>,
    pub modalities: Option<Vec<String>>,
    pub prediction: Option<Json>,
    pub audio: Option<Json>,
    pub functions: Option<Json>,
    pub function_call: Option<Json>,
    pub thinking: Option<Json>,
    pub web_search_options: Option<Json>,
    pub service_tier: Option<String>,
    pub prompt_cache_key: Option<String>,
    pub prompt_cache_retention: Option<String>,
    pub safety_identifier: Option<String>,
    pub verbosity: Option<String>,
    pub store: Option<bool>,
    pub metadata: Option<Json>,
    pub reasoning: Option<Json>,
    pub output_config: Option<Json>,
    pub extra_body: Option<Json>,
}

// one entry per model_list item, in file order, so a deployment's params pair with its catalog row
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub deployments: Vec<DeploymentRequestParams>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let prefix = format!("model_list.{index}.litellm_params");
            let mut raw = deployment.litellm_params;
            let field = |key, value| text_param(value, &format!("{prefix}.{key}"), lookup);
            let model = field("model", raw.model.take())?.unwrap_or_default();
            if matches!(raw.response_format, Some(Json::Text(_))) {
                let given = field("custom_llm_provider", raw.custom_llm_provider.take())?;
                let (id, name) = model.split_once('/').unwrap_or(("", &model));
                let provider = given.as_deref().filter(|key| !key.is_empty()).unwrap_or(id);
                let path = format!("model_list.{index}.model_info.mode");
                let explicit = deployment.model_info.mode.filter(|_| provider == "minimax");
                let mode = text_param(explicit, &path, lookup)?;
                let audio = mode.map_or(name.starts_with("speech-"), |kind| kind == "audio_speech");
                if provider == "runwayml" || provider == "minimax" && audio {
                    raw.response_format = None;
                }
            }
            let mut params = DeploymentRequestParams::default();
            fill_numbers(&mut params, &mut raw, &prefix, lookup)?;
            fill_texts(&mut params, &mut raw, &prefix, lookup)?;
            fill_flags_and_shapes(&mut params, raw, &prefix, lookup)?;
            deployments.push(params);
        }
        Ok(Settings { deployments })
    }
}

fn fill_numbers<L>(
    params: &mut DeploymentRequestParams,
    raw: &mut RawParams,
    prefix: &str,
    lookup: &L,
) -> Result<(), ConfigError>
where
    L: EnvironmentLookup,
{
    let path = |key: &str| format!("{prefix}.{key}");
    params.temperature =
        resolved_scalar(raw.temperature.take(), &path("temperature"), lookup, number)?;
    params.top_p = resolved_scalar(raw.top_p.take(), &path("top_p"), lookup, number)?;
    params.choice_count =
        resolved_scalar(raw.choice_count.take(), &path("n"), lookup, parse_integer)?;
    params.max_tokens = resolved_scalar(
        raw.max_tokens.take(),
        &path("max_tokens"),
        lookup,
        parse_integer,
    )?;
    params.max_completion_tokens = resolved_scalar(
        raw.max_completion_tokens.take(),
        &path("max_completion_tokens"),
        lookup,
        parse_integer,
    )?;
    params.presence_penalty = resolved_scalar(
        raw.presence_penalty.take(),
        &path("presence_penalty"),
        lookup,
        number,
    )?;
    params.frequency_penalty = resolved_scalar(
        raw.frequency_penalty.take(),
        &path("frequency_penalty"),
        lookup,
        number,
    )?;
    params.seed = resolved_scalar(raw.seed.take(), &path("seed"), lookup, parse_seed)?;
    params.top_logprobs = resolved_scalar(
        raw.top_logprobs.take(),
        &path("top_logprobs"),
        lookup,
        parse_integer,
    )?;
    Ok(())
}

// the text params read the same way across their fields, so one table names each field once
fn fill_texts<L>(
    params: &mut DeploymentRequestParams,
    raw: &mut RawParams,
    prefix: &str,
    lookup: &L,
) -> Result<(), ConfigError>
where
    L: EnvironmentLookup,
{
    let path = |key: &str| format!("{prefix}.{key}");
    for (value, key, slot) in [
        (
            raw.reasoning_effort.take(),
            "reasoning_effort",
            &mut params.reasoning_effort,
        ),
        (raw.user.take(), "user", &mut params.user),
        (
            raw.service_tier.take(),
            "service_tier",
            &mut params.service_tier,
        ),
        (
            raw.prompt_cache_key.take(),
            "prompt_cache_key",
            &mut params.prompt_cache_key,
        ),
        (
            raw.prompt_cache_retention.take(),
            "prompt_cache_retention",
            &mut params.prompt_cache_retention,
        ),
        (
            raw.safety_identifier.take(),
            "safety_identifier",
            &mut params.safety_identifier,
        ),
        (raw.verbosity.take(), "verbosity", &mut params.verbosity),
    ] {
        *slot = text_param(value, &path(key), lookup)?;
    }
    Ok(())
}

// the flag params read the same way across their fields, so one table names each field once
fn fill_flags_and_shapes<L>(
    params: &mut DeploymentRequestParams,
    mut raw: RawParams,
    prefix: &str,
    lookup: &L,
) -> Result<(), ConfigError>
where
    L: EnvironmentLookup,
{
    let path = |key: &str| format!("{prefix}.{key}");
    for (value, key, slot) in [
        (
            raw.parallel_tool_calls.take(),
            "parallel_tool_calls",
            &mut params.parallel_tool_calls,
        ),
        (raw.logprobs.take(), "logprobs", &mut params.logprobs),
        (raw.store.take(), "store", &mut params.store),
    ] {
        *slot = flag_param(value, &path(key), lookup)?;
    }
    params.stop = check_shape(raw.stop, &path("stop"), Shape::Stop)?;
    params.logit_bias = check_shape(raw.logit_bias, &path("logit_bias"), Shape::Object)?;
    params.response_format =
        check_shape(raw.response_format, &path("response_format"), Shape::Object)?;
    params.tools = check_shape(raw.tools, &path("tools"), Shape::List)?;
    params.tool_choice = check_shape(raw.tool_choice, &path("tool_choice"), Shape::TextOrObject)?;
    params.modalities = modalities(raw.modalities, &path("modalities"))?;
    params.prediction = check_shape(raw.prediction, &path("prediction"), Shape::Object)?;
    params.audio = check_shape(raw.audio, &path("audio"), Shape::Object)?;
    params.functions = check_shape(raw.functions, &path("functions"), Shape::List)?;
    params.function_call = check_shape(
        raw.function_call,
        &path("function_call"),
        Shape::TextOrObject,
    )?;
    params.thinking = check_shape(raw.thinking, &path("thinking"), Shape::Object)?;
    params.web_search_options = check_shape(
        raw.web_search_options,
        &path("web_search_options"),
        Shape::Object,
    )?;
    params.metadata = check_shape(raw.metadata, &path("metadata"), Shape::Object)?;
    params.reasoning = check_shape(raw.reasoning, &path("reasoning"), Shape::Object)?;
    params.output_config = check_shape(raw.output_config, &path("output_config"), Shape::Object)?;
    params.extra_body = check_shape(raw.extra_body, &path("extra_body"), Shape::Object)?;
    Ok(())
}
