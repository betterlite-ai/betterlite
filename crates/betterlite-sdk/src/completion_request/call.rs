use super::args::{CompletionArgs, JsonObject};
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::names::DEFAULT_CHAT_COMPLETION_PARAMS;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_redact::structured::SensitiveDataMasker;
use secrecy::{ExposeSecret as _, SecretString};
use serde::ser::Error as _;
use std::fmt;
use std::mem::{replace, take};
#[derive(Clone, Debug, PartialEq)]
pub enum PreparedTimeout {
    Seconds(f64),
    Phases(PreparedTimeoutPhases),
}
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedTimeoutPhases {
    pub connect: Option<f64>,
    pub read: Option<f64>,
    pub write: Option<f64>,
    pub pool: Option<f64>,
}
#[derive(Clone, Debug, Default)]
pub struct PreparedOptionalParams {
    pub params: Params,
    pub credentials: Vec<(Vec<String>, SecretString)>,
    pub dropped_fields: Vec<String>,
}
struct CredentialSearch {
    masker: SensitiveDataMasker,
    path: Vec<String>,
    found: Vec<(Vec<String>, SecretString)>,
    left: usize,
}
impl PreparedOptionalParams {
    // standard names carry schemas and messages, so only provider kwargs, extra_body and MCP tools are searched
    pub fn seal_credentials(&mut self) -> serde_json::Result<()> {
        let mut search = CredentialSearch {
            masker: SensitiveDataMasker::with_patterns(["apikey"], ["cost"]),
            path: Vec::new(),
            found: Vec::new(),
            left: 100_000,
        };
        let (standard, searched): (Params, Params) =
            take(&mut self.params).into_iter().partition(|(name, _)| {
                DEFAULT_CHAT_COMPLETION_PARAMS
                    .split_whitespace()
                    .any(|known| known == name.as_str())
            });
        let mut root = JsonValue::Object(searched.into_iter().collect());
        search.walk(&mut root)?;
        self.params = standard;
        if let JsonValue::Object(fields) = root {
            self.params.extend(fields);
        }
        if let Some(JsonValue::Array(tools)) = self.params.get_mut("tools") {
            for (index, tool) in tools.iter_mut().enumerate() {
                if let JsonValue::Object(fields) = tool
                    && matches!(fields.get("type"), Some(JsonValue::Text(kind)) if kind == "mcp")
                {
                    search.path = vec![String::from("tools"), index.to_string()];
                    search.walk(tool)?;
                }
            }
        }
        self.credentials.extend(search.found);
        Ok(())
    }
    pub fn body_params(&self) -> serde_json::Result<Params> {
        let mut params = self.params.clone();
        for (path, value) in &self.credentials {
            let slot = credential_slot(&mut params, path)
                .filter(|slot| matches!(slot, JsonValue::Null))
                .ok_or_else(|| serde_json::Error::custom("a sealed credential lost its place"))?;
            *slot = serde_json::from_str(value.expose_secret())?;
        }
        Ok(params)
    }
}
impl CredentialSearch {
    fn walk(&mut self, node: &mut JsonValue) -> serde_json::Result<()> {
        self.left = self.left.checked_sub(1).ok_or_else(|| {
            serde_json::Error::custom("provider parameters hold too many values to search")
        })?;
        match node {
            JsonValue::Object(fields) => {
                for (name, child) in fields.iter_mut() {
                    self.path.push(name.clone());
                    if self.masker.is_sensitive_key(name, &[]) {
                        let sealed = serde_json::to_string(&replace(child, JsonValue::Null))?;
                        self.found
                            .push((self.path.clone(), SecretString::from(sealed)));
                    } else {
                        self.walk(child)?;
                    }
                    self.path.pop();
                }
            }
            JsonValue::Array(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    self.path.push(index.to_string());
                    self.walk(item)?;
                    self.path.pop();
                }
            }
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) => {}
        }
        Ok(())
    }
}
fn credential_slot<'a>(params: &'a mut Params, path: &[String]) -> Option<&'a mut JsonValue> {
    let (first, rest) = path.split_first()?;
    let mut node = params.get_mut(first)?;
    for step in rest {
        node = match node {
            JsonValue::Object(fields) => fields.get_mut(step)?,
            JsonValue::Array(items) => items.get_mut(step.parse::<usize>().ok()?)?,
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) => {
                return None;
            }
        };
    }
    Some(node)
}
#[derive(Clone, Default)]
pub struct PreparedCall {
    pub model: String,
    pub custom_llm_provider: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Option<Vec<Json>>,
    pub kwargs: JsonObject,
    pub options: PreparedOptionalParams,
    pub non_default_params: JsonObject,
    pub litellm_params: CallParams,
    pub headers: AdditionalHeaders,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub timeout: Option<PreparedTimeout>,
    pub max_retries: Option<i64>,
    pub stream: bool,
    pub choice_count: Option<u64>,
    pub model_info: JsonObject,
    pub hidden_params: JsonObject,
    pub custom_prompt_dict: JsonObject,
    pub base_model: Option<String>,
}
// kwargs holds the caller's raw keys and credentials, so Debug names them and leaves the values out
impl fmt::Debug for PreparedCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedCall")
            .field("model", &self.model)
            .field("custom_llm_provider", &self.custom_llm_provider)
            .field("kwargs", &self.kwargs.keys().collect::<Vec<_>>())
            .field("options", &self.options)
            .field("stream", &self.stream)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Debug)]
pub struct FallbackCall {
    pub fallbacks: Vec<Json>,
    pub args: CompletionArgs,
}
#[derive(Clone, Debug)]
pub struct ModelListCall {
    pub deployments: Vec<JsonObject>,
    pub args: CompletionArgs,
}
#[derive(Clone, Debug)]
pub struct MockCall {
    pub call: PreparedCall,
    pub acompletion: bool,
    pub mock_delay: Option<Json>,
    pub prompt_tokens: Option<i64>,
}
#[derive(Clone, Debug)]
pub enum PreparedCompletion {
    Dispatch(PreparedCall),
    Fallbacks(FallbackCall),
    ModelList(ModelListCall),
    Mock(MockCall),
    ResponsesBridge(PreparedCall),
    McpLoop(PreparedCall),
}
