use betterlite_env::flag as env_flag;
use betterlite_models::decisions::Json;
use serde::de::{IntoDeserializer, value};
use serde::{Deserialize, Serialize};
use serde_json::Number;
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::fmt;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::parse_integer;
use crate::sections::{Section, embedding_provider_settings::Headers as HeaderDefaults};

use convert::{
    RawModalities, RawParam, Shape, check_shape, flag_param, modalities, number, parse_seed,
    resolved_scalar, text_param,
};
use text_params::TextDefaults;

pub mod collection_limits;
mod convert;
mod tests;
pub mod text_params;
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
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
enum Truncate {
    Tokens(i64),
    Mode(String),
}
// Keep each option visible to serde_ignored without flattening discovery of unknown keys.
macro_rules! options {
    (native { $dim:ident => [$($choice:ident = $value:literal),+];
               $($kind:ident: $wire:literal => [$($variant:ident),+];)+ }
     chat { $($input:ty => $output:ty, [$($chat:ident $(= $key:literal)?),+];)+ }
     groups { $($parse:ident : $ty:ty => [$($field:ident $(= $name:literal)?),+];)+ }
     $($direct:ident : $shape:ty),+ $(,)?) => {
        $(
            #[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
            #[serde(rename_all = $wire)]
            enum $kind { $($variant),+ }
        )+
        #[derive(Clone, PartialEq, Eq, Deserialize_repr, Serialize_repr)]
        #[repr(i64)]
        enum $dim { $($choice = $value),+ }
        #[derive(Default, Deserialize)]
        struct RawParams {
            $($($(#[serde(rename = $key)])? $chat: Option<$input>,)+)+
            $($($(#[serde(rename = $name)])? $field: Option<RawParam>,)+)+
            #[serde(rename = "embeddingTypes")] titan_types: Option<RawModalities>,
            best_of: Option<RawParam>, echo: Option<RawParam>, allowed_openai_params: Option<RawModalities>,
            api_version: Option<String>,
            $($direct: Option<$shape>,)+
        }
        #[serde_with::skip_serializing_none]
        #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
        pub struct DeploymentRequestParams {
            $($($(#[serde(rename = $key)])? pub $chat: Option<$output>,)+)+
            #[serde(skip)]
            pub text: TextDefaults,
        }
        #[serde_with::skip_serializing_none]
        #[derive(Clone, Default, PartialEq, Eq, Serialize)]
        pub struct EmbeddingDefaults {
            $($($(#[serde(rename = $name)])? $field: Option<$ty>,)+)+
            #[serde(rename = "embeddingTypes")] titan_types: Option<Vec<TitanType>>,
            $($direct: Option<$shape>,)+
        }
        fn embedding<L>(raw: &mut RawParams, root: &str, env: &L) -> Result<EmbeddingDefaults, ConfigError>
        where
            L: EnvironmentLookup,
        {
            let path = |key| format!("{root}.{key}");
            Ok(EmbeddingDefaults {
                $($($field: options!(@parse $parse, raw.$field.take(), &path(options!(@key $field $(= $name)?)), env)?,)+)+
                titan_types: options!(@native modalities(raw.titan_types.take(), &path("embeddingTypes"))?, &path("embeddingTypes"))?,
                $($direct: raw.$direct.take(),)+
            })
        }
    };
    (@native $value:expr, $path:expr) => {
        $value.map(|item| Deserialize::deserialize(IntoDeserializer::<value::Error>::into_deserializer(item)))
            .transpose().map_err(|_error| ConfigError::InvalidScalar { path: String::from($path), value: false })
    };
    (@key $field:ident = $name:literal) => { $name };
    (@key $field:ident) => { stringify!($field) };
    (@parse purpose, $value:expr, $path:expr, $env:expr) => {{
        let purpose = $value;
        let variable = matches!(&purpose, Some(RawParam::Scalar(RawNumber::Text(key))) if key.starts_with("os.environ/"));
        options!(@native text_param(purpose, $path, $env)?.filter(|name| !variable || !name.is_empty()), $path)
    }};
    (@parse dimension, $value:expr, $path:expr, $env:expr) => {
        match $value {
            Some(RawParam::Scalar(RawNumber::Float(_))) => Err(ConfigError::InvalidScalar { path: String::from($path), value: false }),
            other => options!(@native resolved_scalar(other, $path, $env, parse_seed)?, $path),
        }
    };
    (@parse truncate, $value:expr, $path:expr, $env:expr) => {
        match $value {
            Some(RawParam::Scalar(RawNumber::Integer(tokens))) => Ok(Some(Truncate::Tokens(tokens))),
            other => text_param(other, $path, $env).map(|mode| mode.map(Truncate::Mode)),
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
native {
NovaDimension => [D256 = 256, D384 = 384, D1024 = 1024, D3072 = 3072];
TitanType: "lowercase" => [Float, Binary];
NovaPurpose: "SCREAMING_SNAKE_CASE" => [GenericIndex, GenericRetrieval, TextRetrieval, ImageRetrieval,
    VideoRetrieval, DocumentRetrieval, AudioRetrieval, Classification, Clustering];
}
chat {
RawParam => Number, [temperature, top_p, presence_penalty, frequency_penalty];
RawParam => u32, [choice_count = "n", max_tokens, max_completion_tokens, top_logprobs];
RawParam => i64, [seed];
RawParam => String, [reasoning_effort, user, service_tier, prompt_cache_key, prompt_cache_retention, safety_identifier, verbosity];
RawParam => String, [size, quality, style];
Json => Json, [image_config = "imageConfig"];
RawParam => bool, [parallel_tool_calls, logprobs, store];
RawModalities => Vec<String>, [modalities];
Json => Json, [stop, logit_bias, response_format, guardrails, tools, tool_choice, prediction, audio, functions, function_call,
               thinking, web_search_options, metadata, reasoning, output_config, extra_body];
}
groups {
text: String => [input_type, encoding_format, model_id];
truncate: Truncate => [truncate];
purpose: NovaPurpose => [nova_purpose = "embeddingPurpose"];
dimension: NovaDimension => [embedding_dimension, nova_dimension = "embeddingDimension"];
flag: bool => [use_cache, wait_for_model, normalize];
parse_seed: i64 => [dimensions];
parse_integer: u32 => [top_k, min_length, max_length, output_dimension];
number: Number => [max_time, repetition_penalty];
}
default_headers: HeaderDefaults,
headers: HeaderDefaults, extra_headers: HeaderDefaults, embedding_types: Vec<String>,
}
impl EmbeddingDefaults {
    // Resolve the native keys across both sources before the Bedrock mapper consumes the aliases.
    pub fn bedrock_overrides(&mut self, model: &str, has: &dyn Fn(&str) -> bool) -> (bool, bool) {
        let backend = model.strip_prefix("async_invoke/").unwrap_or(model);
        let cohere = backend.contains("cohere");
        let titan = backend == "amazon.titan-embed-text-v2:0";
        let nova = backend.to_lowercase().contains("nova");
        let format = (titan && (self.titan_types.is_some() || has("embeddingTypes")))
            || (cohere && (self.embedding_types.is_some() || has("embedding_types")));
        let size = (nova && (self.embedding_dimension.is_some() || has("embedding_dimension")))
            || (cohere && (self.output_dimension.is_some() || has("output_dimension")));
        self.encoding_format = self.encoding_format.take().filter(|_| !format);
        self.dimensions = self.dimensions.filter(|_| !size);
        (format && has("encoding_format"), size && has("dimensions"))
    }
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
    let decimal = |value, key| resolved_scalar(value, &path(key), lookup, number);
    params.temperature = decimal(raw.temperature.take(), "temperature")?;
    params.top_p = decimal(raw.top_p.take(), "top_p")?;
    let integer = |value, key| resolved_scalar(value, &path(key), lookup, parse_integer);
    params.choice_count = integer(raw.choice_count.take(), "n")?;
    params.max_tokens = integer(raw.max_tokens.take(), "max_tokens")?;
    params.max_completion_tokens =
        integer(raw.max_completion_tokens.take(), "max_completion_tokens")?;
    params.presence_penalty = decimal(raw.presence_penalty.take(), "presence_penalty")?;
    params.frequency_penalty = decimal(raw.frequency_penalty.take(), "frequency_penalty")?;
    params.seed = resolved_scalar(raw.seed.take(), &path("seed"), lookup, parse_seed)?;
    params.top_logprobs = integer(raw.top_logprobs.take(), "top_logprobs")?;
    let text = |value, key| text_param(value, &path(key), lookup);
    params.reasoning_effort = text(raw.reasoning_effort.take(), "reasoning_effort")?;
    params.user = text(raw.user.take(), "user")?;
    params.size = text(raw.size.take(), "size")?;
    params.quality = text(raw.quality.take(), "quality")?;
    params.style = text(raw.style.take(), "style")?;
    params.service_tier = text(raw.service_tier.take(), "service_tier")?;
    params.prompt_cache_key = text(raw.prompt_cache_key.take(), "prompt_cache_key")?;
    params.prompt_cache_retention =
        text(raw.prompt_cache_retention.take(), "prompt_cache_retention")?;
    params.safety_identifier = text(raw.safety_identifier.take(), "safety_identifier")?;
    params.verbosity = text(raw.verbosity.take(), "verbosity")?;
    let flag = |value, key| flag_param(value, &path(key), lookup);
    params.parallel_tool_calls = flag(raw.parallel_tool_calls.take(), "parallel_tool_calls")?;
    params.logprobs = flag(raw.logprobs.take(), "logprobs")?;
    params.store = flag(raw.store.take(), "store")?;
    params.text = TextDefaults::resolve(&mut raw, prefix, lookup)?;
    fill_shapes(&mut params, raw, prefix)?;
    Ok(params)
}

fn fill_shapes(
    params: &mut DeploymentRequestParams,
    raw: RawParams,
    prefix: &str,
) -> Result<(), ConfigError> {
    let path = |key: &str| format!("{prefix}.{key}");
    params.image_config = check_shape(raw.image_config, &path("imageConfig"), Shape::Object)?;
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
