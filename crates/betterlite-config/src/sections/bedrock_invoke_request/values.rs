use crate::loader::{ConfigError, EnvironmentLookup};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Number;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Role {
    pub pre_message: String,
    pub post_message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Template {
    pub roles: BTreeMap<String, Role>,
    #[serde(default)]
    pub initial_prompt_value: String,
    #[serde(default)]
    pub final_prompt_value: String,
}

// One deployment's resolved view: the template pair from litellm_params and the class fields under the global defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Values {
    pub custom_prompt_dict: BTreeMap<String, Template>,
    pub hf_model_name: Option<String>,
    #[serde(flatten)]
    pub cohere: CohereValues,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Input<T> {
    Text(String),
    Value(T),
}

macro_rules! fields {
    ($($name:ident: $kind:ty => $parser:expr),* $(,)?) => {
        #[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
        #[serde(default)]
        pub struct CohereValues { $(pub $name: Option<$kind>,)* }
        impl CohereValues {
            pub fn update(&mut self, values: &Self) {
                $(if values.$name.is_some() { self.$name = values.$name.as_ref().cloned(); })*
            }
        }
        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        pub(super) struct RawValues {
            custom_prompt_dict: Option<Input<BTreeMap<String, Template>>>,
            hf_model_name: Option<Input<String>>,
            $($name: Option<Input<$kind>>,)*
        }
        impl RawValues {
            pub(super) fn resolve<L>(self, prefix: &str, lookup: &L) -> Result<Values, ConfigError>
            where L: EnvironmentLookup {
                Ok(Values {
                    custom_prompt_dict: resolve(self.custom_prompt_dict, &format!("{prefix}.custom_prompt_dict"), lookup, parse)?.unwrap_or_default(),
                    hf_model_name: resolve(self.hf_model_name, &format!("{prefix}.hf_model_name"), lookup, |text, _path| Ok(text.to_owned()))?,
                    cohere: CohereValues { $($name: resolve(self.$name, &format!("{prefix}.{}", stringify!($name)), lookup, $parser)?,)* },
                })
            }
        }
    };
}

fields! {
    documents: Vec<BTreeMap<String, String>> => parse,
    search_queries_only: bool => parse,
    preamble: String => |text, _path| Ok(text.to_owned()),
    max_tokens: i64 => parse,
    temperature: Number => parse,
    p: Number => parse,
    k: Number => parse,
    prompt_truncation: String => |text, _path| Ok(text.to_owned()),
    frequency_penalty: Number => parse,
    presence_penalty: Number => parse,
    seed: i64 => parse,
    return_prompt: bool => parse,
    stop_sequences: Vec<String> => parse,
    raw_prompting: bool => parse,
}

fn resolve<T, L, Parse>(
    value: Option<Input<T>>,
    path: &str,
    lookup: &L,
    parse_value: Parse,
) -> Result<Option<T>, ConfigError>
where
    L: EnvironmentLookup,
    Parse: Fn(&str, &str) -> Result<T, ConfigError>,
{
    match value {
        None => Ok(None),
        Some(Input::Value(value)) => Ok(Some(value)),
        Some(Input::Text(text)) => {
            let Some(name) = text.strip_prefix("os.environ/") else {
                return parse_value(&text, path).map(Some);
            };
            let found = lookup
                .lookup(name)
                .ok_or_else(|| ConfigError::MissingEnvironment {
                    variable: name.to_owned(),
                    path: path.to_owned(),
                })?;
            if found.is_empty() {
                return Ok(None);
            }
            parse_value(&found, path).map(Some)
        }
    }
}

fn parse<T: DeserializeOwned>(text: &str, path: &str) -> Result<T, ConfigError> {
    serde_json::from_str(text).map_err(|_source| ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    })
}
