use super::error::CallFailure;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http::proxy::outbound::text_headers;
use betterlite_models::decisions::Json;
use betterlite_openai::moderation_request::ModerationInput;
use betterlite_openai::text_completion_execution::http::headers::{ExtraHeaders, ScopedHeaders};
use betterlite_openai::text_completion_execution::request::{accepts, prepared::PreparedOptions};
use betterlite_openai::text_completion_request::{CompletionPrompt, CompletionRequest};
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

use super::session::Entry;

mod tests;

// main.py reads these off the call and never hands them to completion as provider parameters
const CONTROL_PARAMETERS: [&str; 11] = [
    "allowed_fails",
    "caching",
    "content_policy_fallbacks",
    "context_window_fallbacks",
    "deployment_id",
    "fallbacks",
    "litellm_call_id",
    "max_fallbacks",
    "metadata",
    "mock_response",
    "mock_tool_calls",
];
// omni-moderation-latest is the openai client's own default when create() is given no model
pub(crate) const DEFAULT_MODERATION_MODEL: &str = "omni-moderation-latest";
pub(crate) const OPENAI_PROVIDER: &str = "openai";

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TextCallWire {
    pub(crate) arguments: TextArguments,
    pub(crate) settings: SettingsWire,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct TextArguments {
    pub(crate) acompletion: bool,
    pub(crate) model: Option<String>,
    pub(crate) prompt: Option<Json>,
    pub(crate) stream: Option<bool>,
    pub(crate) timeout: Option<f64>,
    pub(crate) api_base: Option<String>,
    pub(crate) api_version: Option<String>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) custom_llm_provider: Option<String>,
    #[serde(rename = "_litellm_drop_params")]
    pub(crate) global_drop_params: Option<Json>,
    #[serde(skip)]
    pub(crate) provider_options: PreparedOptions,
    #[serde(flatten)]
    pub(crate) scoped_headers: ScopedHeaders,
    pub(crate) extra_headers: Option<ExtraHeaders>,
    #[serde(flatten)]
    pub(crate) extra: IndexMap<String, Json>,
}

impl fmt::Debug for TextArguments {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextArguments").finish_non_exhaustive()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SettingsWire {
    pub(crate) api_base: Option<String>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) openai_key: Option<SecretString>,
    pub(crate) drop_params: Option<Json>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ModerationCallWire {
    pub(crate) arguments: ModerationArguments,
    #[serde(default)]
    pub(crate) settings: SettingsWire,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ModerationArguments {
    pub(crate) input: ModerationInput,
    pub(crate) model: Option<String>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) api_base: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SessionWire {
    // absent means the process environment, the snapshot LiteLLM reads its globals from at import
    pub(crate) environment: Option<BTreeMap<String, String>>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConvertError {
    #[error("the native request text is not JSON of the expected shape: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    #[error("the answer could not be written as JSON: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
    #[error("the completion request could not be built: {source}")]
    Body {
        #[source]
        source: serde_json::Error,
    },
    #[error("betterlite does not support the {name} text completion parameter")]
    Unsupported { name: String },
    #[error(
        "Unmapped prompt format. Your prompt is neither a list of strings nor a string. File an issue - https://github.com/BerriAI/litellm/issues"
    )]
    Prompt,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(crate) struct NativeTextErrorPayload {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) message: String,
    pub(crate) status_code: Option<u16>,
    pub(crate) provider_status: Option<u16>,
    pub(crate) llm_provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sdk_body: Option<IndexMap<String, Json>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) body: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) response_content: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) response_headers: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provider_headers: Option<Vec<(String, String)>>,
}

impl From<CallFailure> for Box<NativeTextErrorPayload> {
    fn from(error: CallFailure) -> Self {
        Self::new(NativeTextErrorPayload::from_class(&error.0))
    }
}

impl NativeTextErrorPayload {
    pub(super) fn set_headers(&mut self, headers: &HeaderMap) {
        if !headers.is_empty() {
            self.response_headers = Some(ResponseHeaders::from(headers).0);
            self.provider_headers = Some(text_headers(headers));
        }
    }

    pub(super) fn set_body(&mut self, class: &ErrorClass, (content, mut body): (Vec<u8>, Json)) {
        use ErrorClass::{
            Authentication, BadRequest, ContentPolicyViolation, ContextWindowExceeded,
            InternalServer, NotFound, RateLimit,
        };
        let sdk = matches!(class, BadRequest(_) | ContentPolicyViolation(_));
        if sdk || matches!(class, RateLimit(_) | InternalServer(_)) {
            if let Json::Object(fields) = &mut body
                && let Some(inner) = fields.shift_remove("error")
            {
                body = inner;
            }
            if sdk && let Json::Object(fields) = body {
                self.sdk_body = Some(fields);
            } else {
                self.body = Some(body);
            }
        }
        let client = matches!(class, Authentication(_) | NotFound(_) | RateLimit(_));
        self.response_content =
            (sdk || client || matches!(class, ContextWindowExceeded(_))).then_some(content);
    }

    #[must_use]
    pub(crate) fn from_class(class: &ErrorClass) -> Self {
        let mut headers = BTreeMap::new();
        if let ErrorClass::RateLimit(details) = class {
            headers.clone_from(&details.headers);
        }
        let metadata = class.metadata();
        Self {
            kind: class_name(class).to_owned(),
            message: class_message(class),
            status_code: class_status(class),
            provider_status: class_status(class),
            llm_provider: metadata.provider,
            model: metadata.model,
            headers,
            sdk_body: None,
            body: None,
            response_content: None,
            response_headers: None,
            provider_headers: None,
        }
    }
}

pub(crate) fn body(arguments: &TextArguments) -> Result<IndexMap<String, Json>, ConvertError> {
    let mut body = IndexMap::new();
    let prompt_value = arguments.prompt.clone().unwrap_or(Json::Null);
    body.insert(String::from("prompt"), prompt_value);
    if let Some(stream) = arguments.stream {
        body.insert(String::from("stream"), Json::Bool(stream));
    }
    let affinity = arguments.extra.contains_key("provider_affinity_header");
    for (name, value) in &arguments.extra {
        let field = name.as_str();
        if CONTROL_PARAMETERS.contains(&field) && !(affinity && field == "metadata") {
            continue;
        }
        // completion lets num_retries stand in for max_retries, and it wins when both are given
        if field == "num_retries" {
            body.insert(String::from("max_retries"), value.clone());
            continue;
        }
        if field == "max_retries" && arguments.extra.contains_key("num_retries") {
            continue;
        }
        // the policy's provider parameters, then the three settings fields the transport takes itself
        if accepts(field) {
            body.insert(field.to_owned(), value.clone());
            continue;
        }
        return Err(ConvertError::Unsupported {
            name: field.to_owned(),
        });
    }
    Ok(body)
}

pub(crate) fn completion_request(
    arguments: &TextArguments,
) -> Result<CompletionRequest, ConvertError> {
    let plain =
        serde_json::to_value(body(arguments)?).map_err(|source| ConvertError::Encode { source })?;
    serde_json::from_value(plain).map_err(|source| ConvertError::Body { source })
}

pub(crate) fn chat_messages(
    arguments: &TextArguments,
    mock: bool,
    provider: &str,
) -> Result<Vec<Json>, ConvertError> {
    let prompt =
        CompletionPrompt::from(serde_json::to_value(&arguments.prompt).unwrap_or_default());
    let takes_tokens = ["openai", "azure", "azure_text"].contains(&provider)
        || ["text-completion-openai", "text-completion-codestral"].contains(&provider);
    // main.py's token-prompt branch names these five providers, and a mock answer does not widen it
    let tokens = matches!(
        &prompt,
        CompletionPrompt::Tokens(_) | CompletionPrompt::TokenLists(_)
    );
    if tokens && !(mock && takes_tokens) {
        return Err(ConvertError::Prompt);
    }
    let messages = prompt.messages().ok_or(ConvertError::Prompt)?;
    messages
        .into_iter()
        .map(|mut message| {
            // the chat entry reads a content only as text or parts, and a mock answers without it
            if let Some(content) = message.get_mut("content")
                && content.is_array()
            {
                *content = serde_json::json!(content.to_string());
            }
            serde_json::from_value(message).map_err(|source| ConvertError::Body { source })
        })
        .collect()
}

// amoderation runs get_llm_provider before the call and sends its model, while moderation sends the value as given
#[must_use]
pub(crate) fn moderation_model(arguments: &ModerationArguments, entry: Entry) -> String {
    arguments.model.as_ref().map_or_else(
        || String::from(DEFAULT_MODERATION_MODEL),
        |model| match entry {
            Entry::Async => model.strip_prefix("openai/").unwrap_or(model).to_owned(),
            Entry::Sync => model.clone(),
        },
    )
}
