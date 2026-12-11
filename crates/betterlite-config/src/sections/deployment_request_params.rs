use betterlite_models::decisions::Json;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, parse_integer, resolve_number, resolve_string};
use crate::sections::Section;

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

// one YAML scalar of any kind, or another shape that convert refuses where the value enters
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawParam {
    Scalar(RawNumber),
    Other(IgnoredAny),
}

// OpenAI types modalities as a list of strings, and any other shape enters here only to be refused
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawModalities {
    Many(Vec<String>),
    Other(IgnoredAny),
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
    Ok(DeploymentRequestParams {
        reasoning_effort: text_param(raw.reasoning_effort, &path("reasoning_effort"), lookup)?,
        temperature: number_param(raw.temperature, &path("temperature"), lookup)?,
        top_p: number_param(raw.top_p, &path("top_p"), lookup)?,
        choice_count: integer_param(raw.choice_count, &path("n"), lookup)?,
        stop: raw.stop,
        max_tokens: integer_param(raw.max_tokens, &path("max_tokens"), lookup)?,
        max_completion_tokens: integer_param(
            raw.max_completion_tokens,
            &path("max_completion_tokens"),
            lookup,
        )?,
        presence_penalty: number_param(raw.presence_penalty, &path("presence_penalty"), lookup)?,
        frequency_penalty: number_param(raw.frequency_penalty, &path("frequency_penalty"), lookup)?,
        logit_bias: raw.logit_bias,
        user: text_param(raw.user, &path("user"), lookup)?,
        response_format: raw.response_format,
        seed: seed_param(raw.seed, &path("seed"), lookup)?,
        tools: raw.tools,
        tool_choice: raw.tool_choice,
        parallel_tool_calls: flag_param(
            raw.parallel_tool_calls,
            &path("parallel_tool_calls"),
            lookup,
        )?,
        logprobs: flag_param(raw.logprobs, &path("logprobs"), lookup)?,
        top_logprobs: integer_param(raw.top_logprobs, &path("top_logprobs"), lookup)?,
        modalities: modality_list(raw.modalities, &path("modalities"))?,
        prediction: raw.prediction,
        audio: raw.audio,
        functions: raw.functions,
        function_call: raw.function_call,
        thinking: raw.thinking,
        web_search_options: raw.web_search_options,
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
        metadata: raw.metadata,
    })
}

fn scalar(raw: Option<RawParam>, path: &str) -> Result<Option<RawNumber>, ConfigError> {
    match raw {
        None => Ok(None),
        Some(RawParam::Scalar(value)) => Ok(Some(value)),
        Some(RawParam::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn text_param<L>(
    raw: Option<RawParam>,
    path: &str,
    lookup: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    match raw {
        None => Ok(None),
        Some(RawParam::Scalar(RawNumber::Text(text))) => {
            Ok(Some(resolve_string(text, path, lookup)?))
        }
        Some(RawParam::Scalar(_)) | Some(RawParam::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn number_param<L>(
    raw: Option<RawParam>,
    path: &str,
    lookup: &L,
) -> Result<Option<Number>, ConfigError>
where
    L: EnvironmentLookup,
{
    resolve_number(scalar(raw, path)?, path, lookup, number)
}

fn integer_param<L>(
    raw: Option<RawParam>,
    path: &str,
    lookup: &L,
) -> Result<Option<u32>, ConfigError>
where
    L: EnvironmentLookup,
{
    resolve_number(scalar(raw, path)?, path, lookup, parse_integer)
}

fn seed_param<L>(raw: Option<RawParam>, path: &str, lookup: &L) -> Result<Option<i64>, ConfigError>
where
    L: EnvironmentLookup,
{
    resolve_number(scalar(raw, path)?, path, lookup, parse_seed)
}

// a text is a bool only through LiteLLM's os.environ/ marker, which reads into the declared type
fn flag_param<L>(raw: Option<RawParam>, path: &str, lookup: &L) -> Result<Option<bool>, ConfigError>
where
    L: EnvironmentLookup,
{
    match raw {
        None => Ok(None),
        Some(RawParam::Scalar(RawNumber::Boolean(value))) => Ok(Some(value)),
        Some(RawParam::Scalar(RawNumber::Text(text))) => {
            let Some(variable) = text.strip_prefix("os.environ/") else {
                return Err(ConfigError::InvalidScalar {
                    path: path.to_owned(),
                    value: false,
                });
            };
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(variable, &resolved)?)
        }
        Some(RawParam::Scalar(_)) | Some(RawParam::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn modality_list(
    raw: Option<RawModalities>,
    path: &str,
) -> Result<Option<Vec<String>>, ConfigError> {
    match raw {
        None => Ok(None),
        Some(RawModalities::Many(items)) => Ok(Some(items)),
        Some(RawModalities::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn parse_seed(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.parse().map_err(|source| ConfigError::InvalidInteger {
        path: path.to_owned(),
        source,
    })
}

// Keep the integer or decimal spelling the YAML gave, as LiteLLM's Python value does.
fn number(text: &str, path: &str) -> Result<Number, ConfigError> {
    let _validated = parse_float(text, path)?;
    text.parse().map_err(|_source| ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    })
}
