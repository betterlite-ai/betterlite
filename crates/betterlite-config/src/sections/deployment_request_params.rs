use betterlite_models::decisions::Json;
use serde::Deserialize;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::parse_integer;
use crate::sections::Section;

use convert::{
    RawModalities, RawParam, Shape, check_shape, flag_param, number, parse_seed, resolved_scalar,
    text_param,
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

// every OpenAI chat request param a deployment may carry; the structured ones keep the JSON LiteLLM forwards
#[derive(Debug, Default, Deserialize)]
struct RawParams {
    reasoning_effort: Option<RawParam>,
    temperature: Option<RawParam>,
    top_p: Option<RawParam>,
    #[serde(rename = "n")]
    choice_count: Option<RawParam>,
    stop: Option<Json>,
    max_tokens: Option<RawParam>,
    max_completion_tokens: Option<RawParam>,
    presence_penalty: Option<RawParam>,
    frequency_penalty: Option<RawParam>,
    logit_bias: Option<Json>,
    user: Option<RawParam>,
    response_format: Option<Json>,
    seed: Option<RawParam>,
    tools: Option<Json>,
    tool_choice: Option<Json>,
    parallel_tool_calls: Option<RawParam>,
    logprobs: Option<RawParam>,
    top_logprobs: Option<RawParam>,
    modalities: Option<RawModalities>,
    prediction: Option<Json>,
    audio: Option<Json>,
    functions: Option<Json>,
    function_call: Option<Json>,
    thinking: Option<Json>,
    web_search_options: Option<Json>,
    service_tier: Option<RawParam>,
    prompt_cache_key: Option<RawParam>,
    prompt_cache_retention: Option<RawParam>,
    safety_identifier: Option<RawParam>,
    verbosity: Option<RawParam>,
    store: Option<RawParam>,
    metadata: Option<Json>,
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
    let path = |key: &str| format!("{prefix}.{key}");
    let modalities = match raw.modalities {
        None => None,
        Some(RawModalities::Many(items)) => Some(items),
        Some(RawModalities::Other(_)) => {
            return Err(ConfigError::InvalidScalar {
                path: path("modalities"),
                value: false,
            });
        }
    };
    Ok(DeploymentRequestParams {
        reasoning_effort: text_param(raw.reasoning_effort, &path("reasoning_effort"), lookup)?,
        temperature: resolved_scalar(raw.temperature, &path("temperature"), lookup, number)?,
        top_p: resolved_scalar(raw.top_p, &path("top_p"), lookup, number)?,
        choice_count: resolved_scalar(raw.choice_count, &path("n"), lookup, parse_integer)?,
        stop: check_shape(raw.stop, &path("stop"), Shape::Stop)?,
        max_tokens: resolved_scalar(raw.max_tokens, &path("max_tokens"), lookup, parse_integer)?,
        max_completion_tokens: resolved_scalar(
            raw.max_completion_tokens,
            &path("max_completion_tokens"),
            lookup,
            parse_integer,
        )?,
        presence_penalty: resolved_scalar(
            raw.presence_penalty,
            &path("presence_penalty"),
            lookup,
            number,
        )?,
        frequency_penalty: resolved_scalar(
            raw.frequency_penalty,
            &path("frequency_penalty"),
            lookup,
            number,
        )?,
        logit_bias: check_shape(raw.logit_bias, &path("logit_bias"), Shape::Object)?,
        user: text_param(raw.user, &path("user"), lookup)?,
        response_format: check_shape(raw.response_format, &path("response_format"), Shape::Object)?,
        seed: resolved_scalar(raw.seed, &path("seed"), lookup, parse_seed)?,
        tools: check_shape(raw.tools, &path("tools"), Shape::List)?,
        tool_choice: check_shape(raw.tool_choice, &path("tool_choice"), Shape::TextOrObject)?,
        parallel_tool_calls: flag_param(
            raw.parallel_tool_calls,
            &path("parallel_tool_calls"),
            lookup,
        )?,
        logprobs: flag_param(raw.logprobs, &path("logprobs"), lookup)?,
        top_logprobs: resolved_scalar(
            raw.top_logprobs,
            &path("top_logprobs"),
            lookup,
            parse_integer,
        )?,
        modalities,
        prediction: check_shape(raw.prediction, &path("prediction"), Shape::Object)?,
        audio: check_shape(raw.audio, &path("audio"), Shape::Object)?,
        functions: check_shape(raw.functions, &path("functions"), Shape::List)?,
        function_call: check_shape(
            raw.function_call,
            &path("function_call"),
            Shape::TextOrObject,
        )?,
        thinking: check_shape(raw.thinking, &path("thinking"), Shape::Object)?,
        web_search_options: check_shape(
            raw.web_search_options,
            &path("web_search_options"),
            Shape::Object,
        )?,
        service_tier: text_param(raw.service_tier, &path("service_tier"), lookup)?,
        prompt_cache_key: text_param(raw.prompt_cache_key, &path("prompt_cache_key"), lookup)?,
        prompt_cache_retention: text_param(
            raw.prompt_cache_retention,
            &path("prompt_cache_retention"),
            lookup,
        )?,
        safety_identifier: text_param(raw.safety_identifier, &path("safety_identifier"), lookup)?,
        verbosity: text_param(raw.verbosity, &path("verbosity"), lookup)?,
        store: flag_param(raw.store, &path("store"), lookup)?,
        metadata: check_shape(raw.metadata, &path("metadata"), Shape::Object)?,
    })
}
