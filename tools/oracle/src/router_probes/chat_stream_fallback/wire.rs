use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::{Deserialize, Serialize};

// one item a scripted stream yields: a chunk with the delta fields it carries, or the failure that ends it
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Step {
    Chunk {
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        content: Option<String>,
        #[serde(default)]
        tool_arguments: Option<String>,
        #[serde(default)]
        usage: Option<UsageField>,
    },
    Failure {
        error: FailureKind,
        message: String,
        #[serde(default)]
        generated_content: String,
        #[serde(default)]
        is_pre_first_chunk: bool,
    },
}

// the provider error a failure step raises
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FailureKind {
    RateLimit,
    InternalServer,
}

// one provider stream the probe scripts: the first attempt's, or the fallback walk's answer
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stream {
    #[serde(default)]
    pub(super) hidden: JsonObject,
    #[serde(default)]
    pub(super) headers: Option<AdditionalHeaders>,
    #[serde(default)]
    pub(super) steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Payload {
    pub(super) model: String,
    pub(super) primary: Stream,
    pub(super) fallback: Stream,
    // the items the probe pulls before it closes the stream, modeling a client disconnect
    #[serde(default)]
    pub(super) takes: Option<usize>,
}

// the usage counts a chunk reports; serde keeps LiteLLM's keys under field names the denied struct_field_names lint accepts
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct UsageField {
    #[serde(rename = "prompt_tokens")]
    pub(super) prompt: u64,
    #[serde(rename = "completion_tokens")]
    pub(super) completion: u64,
    #[serde(rename = "total_tokens")]
    pub(super) total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fields {
    pub(super) events: Vec<ChunkEvent>,
    pub(super) error: Option<ErrorField>,
    pub(super) closes: Vec<String>,
    pub(super) launches: Vec<LaunchField>,
    pub(super) wrapper: WrapperField,
}

// one chunk the wrapper yielded, with the hidden params it carried
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ChunkEvent {
    pub(super) role: Option<String>,
    pub(super) content: Option<String>,
    pub(super) tool_arguments: Option<String>,
    pub(super) usage: Option<UsageField>,
    pub(super) hidden: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ErrorField {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) code: Option<String>,
}

// the MidStreamFallbackError the wrapper handed the fallback walk
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FailureField {
    pub(super) status_code: u16,
    pub(super) generated_content: String,
    pub(super) is_pre_first_chunk: bool,
    pub(super) model: String,
    pub(super) provider: String,
}

// one request the wrapper made to the fallback walk, with its failure as the walk saw it
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LaunchField {
    pub(super) model_group: String,
    pub(super) fallbacks: Json,
    pub(super) context_window_fallbacks: Json,
    pub(super) content_policy_fallbacks: Json,
    pub(super) include_fallback_errors: bool,
    pub(super) disable_fallbacks: bool,
    pub(super) body: JsonObject,
    pub(super) failure: FailureField,
}

// the wrapper's identity after the stream ended
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WrapperField {
    pub(super) provider: Option<String>,
    pub(super) hidden_params: JsonObject,
    pub(super) response_headers: Option<AdditionalHeaders>,
    pub(super) adopted: bool,
}
