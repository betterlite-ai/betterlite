pub mod failure;
pub mod selection;

mod tests;

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

const PROMPT_TOKEN_COUNT_ENV: &str = "DEFAULT_MOCK_RESPONSE_PROMPT_TOKEN_COUNT";
const COMPLETION_TOKEN_COUNT_ENV: &str = "DEFAULT_MOCK_RESPONSE_COMPLETION_TOKEN_COUNT";
const DEFAULT_PROMPT_TOKEN_COUNT: u64 = 10;
const DEFAULT_COMPLETION_TOKEN_COUNT: u64 = 20;

// LiteLLM's MockResponse accepts a string, an embedding vector, or a mapping it feeds to ModelResponse
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum MockResponse {
    Text(String),
    Numbers(Vec<serde_json::Number>),
    Object(MockChatObject),
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct MockChatObject {
    pub id: Option<String>,
    pub created: Option<u64>,
    pub model: Option<String>,
    // LiteLLM rewrites object on every ModelResponse, so a given value is accepted and ignored
    pub object: Option<String>,
    pub system_fingerprint: Option<String>,
    pub service_tier: Option<String>,
    pub choices: Option<Vec<MockChatChoice>>,
    pub usage: Option<MockUsage>,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct MockChatChoice {
    pub index: u32,
    pub message: MockChatMessage,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct MockChatMessage {
    pub role: String,
    pub content: Option<String>,
    pub tool_calls: Option<Vec<MockToolCall>>,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MockToolCall {
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub function: MockFunctionCall,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MockFunctionCall {
    pub name: String,
    pub arguments: Option<String>,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct MockUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}
impl Default for MockChatMessage {
    fn default() -> Self {
        Self {
            role: String::from("assistant"),
            content: None,
            tool_calls: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageDefaults {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

impl Default for UsageDefaults {
    fn default() -> Self {
        Self {
            prompt_tokens: DEFAULT_PROMPT_TOKEN_COUNT,
            completion_tokens: DEFAULT_COMPLETION_TOKEN_COUNT,
        }
    }
}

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

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    mock_response: Option<MockResponse>,
    #[serde(default)]
    mock_timeout: Option<RawTimeout>,
}

// a boolean is the flag; any other shape is a load error that names the field
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawTimeout {
    Boolean(bool),
    Other(IgnoredAny),
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    // one entry per model_list entry, in file order, so chat_setup can pair it with its deployment
    pub deployments: Vec<Option<MockResponse>>,
    // one flag per model_list entry in file order, the deployment's litellm_params.mock_timeout
    pub mock_timeouts: Vec<bool>,
    pub usage: UsageDefaults,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        let mut mock_timeouts = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let RawParams {
                mock_response,
                mock_timeout: flag,
            } = deployment.litellm_params;
            mock_timeouts.push(mock_timeout(flag.as_ref(), index)?);
            deployments.push(
                mock_response
                    .map(|response| resolve(response, index, lookup))
                    .transpose()?,
            );
        }
        Ok(Settings {
            deployments,
            mock_timeouts,
            usage: UsageDefaults {
                prompt_tokens: token_count(lookup, PROMPT_TOKEN_COUNT_ENV)?
                    .unwrap_or(DEFAULT_PROMPT_TOKEN_COUNT),
                completion_tokens: token_count(lookup, COMPLETION_TOKEN_COUNT_ENV)?
                    .unwrap_or(DEFAULT_COMPLETION_TOKEN_COUNT),
            },
        })
    }
}

fn resolve<L>(response: MockResponse, index: usize, lookup: &L) -> Result<MockResponse, ConfigError>
where
    L: EnvironmentLookup,
{
    let MockResponse::Text(text) = response else {
        return Ok(response);
    };
    resolve_string(
        text,
        &format!("model_list.{index}.litellm_params.mock_response"),
        lookup,
    )
    .map(MockResponse::Text)
}

// LiteLLM compares mock_timeout with `is True`, so only a YAML boolean turns the mock on
fn mock_timeout(flag: Option<&RawTimeout>, index: usize) -> Result<bool, ConfigError> {
    match flag {
        None => Ok(false),
        Some(RawTimeout::Boolean(on)) => Ok(*on),
        Some(RawTimeout::Other(_ignored)) => Err(ConfigError::InvalidScalar {
            path: format!("model_list.{index}.litellm_params.mock_timeout"),
            value: false,
        }),
    }
}

fn token_count<L>(lookup: &L, name: &str) -> Result<Option<u64>, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(text) = lookup.lookup(name) else {
        return Ok(None);
    };
    betterlite_env::number::<u64>(name, &text).map_err(ConfigError::from)
}
