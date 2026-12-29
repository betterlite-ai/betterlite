use betterlite_env::flag as env_flag;
use betterlite_models::decisions::Json;
use serde::{Deserialize, Serialize};
use serde_json::Number;
use std::fmt;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::parse_integer;
use crate::sections::{Section, embedding_provider_settings::Headers as HeaderDefaults};

use convert::{
    RawModalities, RawParam, Shape, check_shape, flag_param, modalities, number, parse_seed,
    resolved_scalar, text_param,
};

mod convert;
mod tests;

#[derive(Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

// Keep each option visible to serde_ignored without flattening discovery of unknown keys.
macro_rules! options {
    (struct RawParams { $($chat:tt)* }
     groups { $($parse:ident : $ty:ty => [$($field:ident),+];)+ }
     $($direct:ident : $shape:ty),+ $(,)?) => {
        #[derive(Default, Deserialize)]
        struct RawParams {
            $($chat)*
            $($($field: Option<RawParam>,)+)+
            $($direct: Option<$shape>,)+
        }
        #[serde_with::skip_serializing_none]
        #[derive(Clone, Default, PartialEq, Eq, Serialize)]
        pub struct EmbeddingDefaults {
            $($($field: Option<$ty>,)+)+
            $($direct: Option<$shape>,)+
        }
        fn embedding<L>(raw: &mut RawParams, root: &str, env: &L) -> Result<EmbeddingDefaults, ConfigError>
        where
            L: EnvironmentLookup,
        {
            let path = |key| format!("{root}.{key}");
            Ok(EmbeddingDefaults {
                $($($field: options!(@parse $parse, raw.$field.take(), &path(stringify!($field)), env)?,)+)+
                $($direct: raw.$direct.take(),)+
            })
        }
    };
    (@parse flag, $value:expr, $path:expr, $env:expr) => {
        match $value {
            // The catalog stores resolved environment flags as text.
            Some(RawParam::Scalar(RawNumber::Text(text))) if !text.starts_with("os.environ/") =>
                env_flag($path, &text).map_err(ConfigError::from),
            other => flag_param(other, $path, $env),
        }
    };
    (@parse text, $value:expr, $path:expr, $env:expr) => { text_param($value, $path, $env) };
    (@parse $parse:ident, $value:expr, $path:expr, $env:expr) => {
        resolved_scalar($value, $path, $env, $parse)
    };
}
options! {
struct RawParams {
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
    guardrails: Option<Json>,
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
groups {
text: String => [input_type, encoding_format, truncate, model_id];
flag: bool => [use_cache, wait_for_model, normalize];
parse_seed: i64 => [dimensions];
parse_integer: u32 => [top_k, min_length, max_length, output_dimension];
number: Number => [max_time, repetition_penalty];
}
headers: HeaderDefaults, extra_headers: HeaderDefaults, embedding_types: Vec<String>,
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
    pub guardrails: Option<Json>,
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
    pub embeddings: Vec<EmbeddingDefaults>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        let mut embeddings = Vec::with_capacity(self.model_list.len());
        for (index, mut deployment) in self.model_list.into_iter().enumerate() {
            let prefix = format!("model_list.{index}.litellm_params");
            embeddings.push(embedding(&mut deployment.litellm_params, &prefix, lookup)?);
            deployments.push(deployment_params(
                deployment.litellm_params,
                &prefix,
                lookup,
            )?);
        }
        Ok(Settings {
            deployments,
            embeddings,
        })
    }
}

fn deployment_params<L>(
    mut raw: RawParams,
    prefix: &str,
    lookup: &L,
) -> Result<DeploymentRequestParams, ConfigError>
where
    L: EnvironmentLookup,
{
    let mut params = DeploymentRequestParams::default();
    let path = |key: &str| format!("{prefix}.{key}");
    params.temperature =
        resolved_scalar(raw.temperature.take(), &path("temperature"), lookup, number)?;
    params.top_p = resolved_scalar(raw.top_p.take(), &path("top_p"), lookup, number)?;
    params.choice_count =
        resolved_scalar(raw.choice_count.take(), &path("n"), lookup, parse_integer)?;
    let integer = |value, key| resolved_scalar(value, &path(key), lookup, parse_integer);
    params.max_tokens = integer(raw.max_tokens.take(), "max_tokens")?;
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
    params.top_logprobs = integer(raw.top_logprobs.take(), "top_logprobs")?;
    let text = |value, key| text_param(value, &path(key), lookup);
    params.reasoning_effort = text(raw.reasoning_effort.take(), "reasoning_effort")?;
    params.user = text(raw.user.take(), "user")?;
    params.service_tier = text(raw.service_tier.take(), "service_tier")?;
    params.prompt_cache_key = text(raw.prompt_cache_key.take(), "prompt_cache_key")?;
    params.prompt_cache_retention =
        text(raw.prompt_cache_retention.take(), "prompt_cache_retention")?;
    params.safety_identifier = text(raw.safety_identifier.take(), "safety_identifier")?;
    params.verbosity = text(raw.verbosity.take(), "verbosity")?;
    fill_flags_and_shapes(&mut params, raw, prefix, lookup)?;
    Ok(params)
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
    // Text formats belong to the speech view. Chat formats still require an object.
    let response = raw
        .response_format
        .filter(|value| !matches!(value, Json::Text(_)));
    params.response_format = check_shape(response, &path("response_format"), Shape::Object)?;
    params.guardrails = check_shape(raw.guardrails, &path("guardrails"), Shape::List)?;
    params.tools = check_shape(raw.tools, &path("tools"), Shape::List)?;
    let choice = |value, key| check_shape(value, &path(key), Shape::TextOrObject);
    params.tool_choice = choice(raw.tool_choice, "tool_choice")?;
    params.modalities = modalities(raw.modalities, &path("modalities"))?;
    params.prediction = check_shape(raw.prediction, &path("prediction"), Shape::Object)?;
    params.audio = check_shape(raw.audio, &path("audio"), Shape::Object)?;
    params.functions = check_shape(raw.functions, &path("functions"), Shape::List)?;
    params.function_call = choice(raw.function_call, "function_call")?;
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
impl fmt::Debug for EmbeddingDefaults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EmbeddingDefaults")
    }
}
