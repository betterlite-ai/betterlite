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
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

// every OpenAI chat request param a deployment may carry, split by how its value reads
#[derive(Debug, Default, Deserialize)]
struct RawParams {
    #[serde(flatten)]
    numbers: RawNumbers,
    #[serde(flatten)]
    texts: RawTexts,
    #[serde(flatten)]
    flags: RawFlags,
    #[serde(flatten)]
    structured: RawStructured,
}

#[derive(Debug, Default, Deserialize)]
struct RawNumbers {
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
}

#[derive(Debug, Default, Deserialize)]
struct RawTexts {
    reasoning_effort: Option<RawParam>,
    user: Option<RawParam>,
    service_tier: Option<RawParam>,
    prompt_cache_key: Option<RawParam>,
    prompt_cache_retention: Option<RawParam>,
    safety_identifier: Option<RawParam>,
    verbosity: Option<RawParam>,
}

#[derive(Debug, Default, Deserialize)]
struct RawFlags {
    parallel_tool_calls: Option<RawParam>,
    logprobs: Option<RawParam>,
    store: Option<RawParam>,
}

// the structured params stay the JSON LiteLLM forwards, so each needs only its shape checked
#[derive(Debug, Default, Deserialize)]
struct RawStructured {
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
            deployments.push(deployment_params(
                deployment.litellm_params,
                &prefix,
                lookup,
            )?);
        }
        Ok(Settings { deployments })
    }
}

fn deployment_params<L>(
    raw: RawParams,
    prefix: &str,
    lookup: &L,
) -> Result<DeploymentRequestParams, ConfigError>
where
    L: EnvironmentLookup,
{
    let mut params = DeploymentRequestParams::default();
    fill_numbers(&mut params, raw.numbers, prefix, lookup)?;
    fill_texts(&mut params, raw.texts, prefix, lookup)?;
    fill_flags(&mut params, raw.flags, prefix, lookup)?;
    fill_structured(&mut params, raw.structured, prefix)?;
    Ok(params)
}

fn fill_numbers<L>(
    params: &mut DeploymentRequestParams,
    raw: RawNumbers,
    prefix: &str,
    lookup: &L,
) -> Result<(), ConfigError>
where
    L: EnvironmentLookup,
{
    let path = |key: &str| format!("{prefix}.{key}");
    params.temperature = resolved_scalar(raw.temperature, &path("temperature"), lookup, number)?;
    params.top_p = resolved_scalar(raw.top_p, &path("top_p"), lookup, number)?;
    params.choice_count = resolved_scalar(raw.choice_count, &path("n"), lookup, parse_integer)?;
    params.max_tokens =
        resolved_scalar(raw.max_tokens, &path("max_tokens"), lookup, parse_integer)?;
    params.max_completion_tokens = resolved_scalar(
        raw.max_completion_tokens,
        &path("max_completion_tokens"),
        lookup,
        parse_integer,
    )?;
    params.presence_penalty = resolved_scalar(
        raw.presence_penalty,
        &path("presence_penalty"),
        lookup,
        number,
    )?;
    params.frequency_penalty = resolved_scalar(
        raw.frequency_penalty,
        &path("frequency_penalty"),
        lookup,
        number,
    )?;
    params.seed = resolved_scalar(raw.seed, &path("seed"), lookup, parse_seed)?;
    params.top_logprobs = resolved_scalar(
        raw.top_logprobs,
        &path("top_logprobs"),
        lookup,
        parse_integer,
    )?;
    Ok(())
}

fn fill_texts<L>(
    params: &mut DeploymentRequestParams,
    raw: RawTexts,
    prefix: &str,
    lookup: &L,
) -> Result<(), ConfigError>
where
    L: EnvironmentLookup,
{
    let path = |key: &str| format!("{prefix}.{key}");
    let read = |value, key: &str| text_param(value, &path(key), lookup);
    params.reasoning_effort = read(raw.reasoning_effort, "reasoning_effort")?;
    params.user = read(raw.user, "user")?;
    params.service_tier = read(raw.service_tier, "service_tier")?;
    params.prompt_cache_key = read(raw.prompt_cache_key, "prompt_cache_key")?;
    params.prompt_cache_retention = read(raw.prompt_cache_retention, "prompt_cache_retention")?;
    params.safety_identifier = read(raw.safety_identifier, "safety_identifier")?;
    params.verbosity = read(raw.verbosity, "verbosity")?;
    Ok(())
}

fn fill_flags<L>(
    params: &mut DeploymentRequestParams,
    raw: RawFlags,
    prefix: &str,
    lookup: &L,
) -> Result<(), ConfigError>
where
    L: EnvironmentLookup,
{
    let path = |key: &str| format!("{prefix}.{key}");
    params.parallel_tool_calls = flag_param(
        raw.parallel_tool_calls,
        &path("parallel_tool_calls"),
        lookup,
    )?;
    params.logprobs = flag_param(raw.logprobs, &path("logprobs"), lookup)?;
    params.store = flag_param(raw.store, &path("store"), lookup)?;
    Ok(())
}

fn fill_structured(
    params: &mut DeploymentRequestParams,
    raw: RawStructured,
    prefix: &str,
) -> Result<(), ConfigError> {
    let path = |key: &str| format!("{prefix}.{key}");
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
