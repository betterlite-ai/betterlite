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
use std::mem::take;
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialStep {
    Field(String),
    Item(usize),
}
#[derive(Clone, Debug)]
pub struct SealedCredential {
    pub path: Vec<CredentialStep>,
    pub value: SecretString,
}
type FoundCredentials = Vec<(Vec<CredentialStep>, JsonValue)>;
#[derive(Clone, Default)]
pub struct PreparedOptionalParams {
    pub params: Params,
    // provider credentials taken out of params with their paths, as JSON text that only body_params exposes
    pub credentials: Vec<SealedCredential>,
    pub dropped_fields: Vec<String>,
}
impl PreparedOptionalParams {
    // the standard chat names carry schemas and messages, so only provider kwargs and extra_body are searched
    pub fn seal_credentials(&mut self) -> serde_json::Result<()> {
        let (standard, searched): (Params, Params) =
            take(&mut self.params).into_iter().partition(|(name, _)| {
                DEFAULT_CHAT_COMPLETION_PARAMS
                    .split_whitespace()
                    .any(|known| known == name.as_str())
            });
        let mut node = JsonValue::Object(searched.into_iter().collect());
        let mut found = Vec::new();
        seal_nested(
            &SensitiveDataMasker::default(),
            &mut node,
            &mut Vec::new(),
            &mut found,
        );
        self.params = standard;
        if let JsonValue::Object(fields) = node {
            self.params.extend(fields);
        }
        for (path, value) in found {
            let sealed = SecretString::from(serde_json::to_string(&value)?);
            self.credentials.push(SealedCredential {
                path,
                value: sealed,
            });
        }
        Ok(())
    }
    pub fn body_params(&self) -> serde_json::Result<Params> {
        let mut params = self.params.clone();
        for credential in &self.credentials {
            let value = serde_json::from_str(credential.value.expose_secret())?;
            restore(&mut params, &credential.path, value)
                .ok_or_else(|| serde_json::Error::custom("a sealed credential lost its place"))?;
        }
        Ok(params)
    }
}
fn seal_nested(
    masker: &SensitiveDataMasker,
    node: &mut JsonValue,
    path: &mut Vec<CredentialStep>,
    found: &mut FoundCredentials,
) {
    match node {
        JsonValue::Object(fields) => {
            let names: Vec<String> = fields.keys().cloned().collect();
            for name in names {
                path.push(CredentialStep::Field(name.clone()));
                if masker.is_sensitive_key(&name, &[]) {
                    found.extend(
                        fields
                            .shift_remove(&name)
                            .map(|value| (path.clone(), value)),
                    );
                } else if let Some(child) = fields.get_mut(&name) {
                    seal_nested(masker, child, path, found);
                }
                path.pop();
            }
        }
        JsonValue::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                path.push(CredentialStep::Item(index));
                seal_nested(masker, item, path, found);
                path.pop();
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) => {}
    }
}
fn restore(params: &mut Params, path: &[CredentialStep], value: JsonValue) -> Option<()> {
    let Some((CredentialStep::Field(last), parents)) = path.split_last() else {
        return None;
    };
    let Some((first, rest)) = parents.split_first() else {
        params.insert(last.clone(), value);
        return Some(());
    };
    let CredentialStep::Field(top) = first else {
        return None;
    };
    let mut node = params.get_mut(top)?;
    for step in rest {
        node = match (step, node) {
            (CredentialStep::Field(name), JsonValue::Object(fields)) => fields.get_mut(name)?,
            (CredentialStep::Item(index), JsonValue::Array(items)) => items.get_mut(*index)?,
            (
                CredentialStep::Field(_) | CredentialStep::Item(_),
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::Text(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_),
            ) => return None,
        };
    }
    let JsonValue::Object(fields) = node else {
        return None;
    };
    fields.insert(last.clone(), value);
    Some(())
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
// params holds the caller's own provider kwargs, so Debug prints only their names
impl fmt::Debug for PreparedOptionalParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedOptionalParams")
            .field("params", &self.params.keys().collect::<Vec<_>>())
            .field("credentials", &self.credentials)
            .field("dropped_fields", &self.dropped_fields)
            .finish()
    }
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
