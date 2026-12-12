#![allow(clippy::min_ident_chars, reason = "p and k are Cohere field names")]
use crate::loader::{ConfigError, EnvironmentLookup};
use serde::de::{DeserializeOwned, IgnoredAny};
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
    // Conversion knows the deployment index and can report the full field path.
    Invalid(IgnoredAny),
}

macro_rules! fields {
    ($($name:ident: $kind:ty => $parser:expr),* $(,)?) => {
        #[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)] pub struct CohereValues { $(pub $name: Option<$kind>,)* }
        impl CohereValues {
            pub fn fill_from(&mut self, defaults: &Self) {
                $(if self.$name.is_none() { self.$name = defaults.$name.as_ref().cloned(); })*
            }
        }
        #[derive(Debug, Default, Deserialize)] pub(super) struct RawCohere { $($name: Option<Input<$kind>>,)* }
        impl RawCohere {
            pub(super) fn into_values<L>(self, prefix: &str, lookup: &L) -> Result<CohereValues, ConfigError>
            where L: EnvironmentLookup {
                Ok(CohereValues { $($name: resolve(self.$name, &format!("{prefix}.{}", stringify!($name)), lookup, $parser)?,)* })
            }
        }
        #[derive(Debug, Default, Deserialize)] pub(super) struct RawValues {
            custom_prompt_dict: Option<Input<BTreeMap<String, Template>>>,
            hf_model_name: Option<Input<String>>,
            $($name: Option<Input<$kind>>,)*
        }
        impl RawValues {
            pub(super) fn resolve<L>(self, prefix: &str, lookup: &L) -> Result<Values, ConfigError>
            where L: EnvironmentLookup {
                Ok(Values {
                    custom_prompt_dict: resolve(self.custom_prompt_dict, &format!("{prefix}.custom_prompt_dict"), lookup, |text, origin| json(text, origin).map(Some))?.unwrap_or_default(),
                    hf_model_name: resolve(self.hf_model_name, &format!("{prefix}.hf_model_name"), lookup, |text, _origin| Ok(Some(text.to_owned())))?,
                    cohere: RawCohere { $($name: self.$name,)* }.into_values(prefix, lookup)?,
                })
            }
        }
    };
}

fields! {
    documents: Vec<BTreeMap<String, String>> => |text, origin| json(text, origin).map(Some),
    search_queries_only: bool => |text, origin| betterlite_env::flag(origin, text).map_err(ConfigError::from),
    preamble: String => |text, _origin| Ok(Some(text.to_owned())),
    max_tokens: i64 => |text, origin| betterlite_env::number::<i64>(origin, text).map_err(ConfigError::from),
    temperature: Number => |text, origin| betterlite_env::number::<Number>(origin, text).map_err(ConfigError::from),
    p: Number => |text, origin| betterlite_env::number::<Number>(origin, text).map_err(ConfigError::from),
    k: Number => |text, origin| betterlite_env::number::<Number>(origin, text).map_err(ConfigError::from),
    prompt_truncation: String => |text, _origin| Ok(Some(text.to_owned())),
    frequency_penalty: Number => |text, origin| betterlite_env::number::<Number>(origin, text).map_err(ConfigError::from),
    presence_penalty: Number => |text, origin| betterlite_env::number::<Number>(origin, text).map_err(ConfigError::from),
    seed: i64 => |text, origin| betterlite_env::number::<i64>(origin, text).map_err(ConfigError::from),
    return_prompt: bool => |text, origin| betterlite_env::flag(origin, text).map_err(ConfigError::from),
    stop_sequences: Vec<String> => |text, origin| json(text, origin).map(Some),
    raw_prompting: bool => |text, origin| betterlite_env::flag(origin, text).map_err(ConfigError::from),
}

fn resolve<T, L, Parse>(
    input: Option<Input<T>>,
    path: &str,
    lookup: &L,
    parse_value: Parse,
) -> Result<Option<T>, ConfigError>
where
    L: EnvironmentLookup,
    Parse: Fn(&str, &str) -> Result<Option<T>, ConfigError>,
{
    match input {
        None => Ok(None),
        Some(Input::Value(inline)) => Ok(Some(inline)),
        Some(Input::Invalid(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
        Some(Input::Text(text)) => {
            let Some(name) = text.strip_prefix("os.environ/") else {
                return parse_value(&text, path);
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
            parse_value(&found, name)
        }
    }
}

fn json<T>(text: &str, origin: &str) -> Result<T, ConfigError>
where
    T: DeserializeOwned,
{
    serde_json::from_str(text).map_err(|_source| ConfigError::InvalidScalar {
        path: origin.to_owned(),
        value: false,
    })
}
