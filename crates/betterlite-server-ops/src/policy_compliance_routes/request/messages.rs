use betterlite_guardrails::generic_guardrail_contracts::GuardrailMessage;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

// Validate the AllMessageValues union without replacing B5471's open records.
// Guardrails and the agent need the original messages, including provider fields.
pub(super) fn validate(rows: &[GuardrailMessage]) -> Result<(), serde_json::Error> {
    serde_json::to_value(rows)
        .and_then(serde_json::from_value::<Vec<Message>>)
        .map(drop)
}

#[derive(Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum Message {
    User {
        #[serde(rename = "content")]
        _content: Content<UserPart>,
    },
    Assistant {
        #[serde(rename = "content")]
        _content: Option<Content<AssistantPart>>,
        #[serde(rename = "name")]
        _name: Option<String>,
        #[serde(rename = "tool_calls")]
        _calls: Option<Vec<Call>>,
        #[serde(rename = "function_call")]
        _function: Option<Function>,
        #[serde(rename = "reasoning_content")]
        _reasoning: Option<String>,
    },
    Tool {
        #[serde(rename = "content")]
        _content: Content<ToolPart>,
        #[serde(rename = "tool_call_id")]
        _tool_call_id: String,
    },
    Function {
        #[serde(rename = "name")]
        _name: String,
        // Both keys are required, but the values may be null.
        #[serde(rename = "content", deserialize_with = "Option::deserialize")]
        _content: Option<Content<TextPart>>,
        #[serde(rename = "tool_call_id", deserialize_with = "Option::deserialize")]
        _tool_call_id: Option<String>,
    },
    #[serde(alias = "developer")]
    System {
        #[serde(rename = "content")]
        _content: Content<IgnoredAny>,
        #[serde(default, rename = "name")]
        _name: String,
    },
}

#[derive(Deserialize)]
struct Call {
    #[serde(rename = "id", deserialize_with = "Option::deserialize")]
    _id: Option<String>,
    #[serde(rename = "type")]
    _kind: CallKind,
    #[serde(rename = "function")]
    _function: Function,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum CallKind {
    Function,
}

#[derive(Deserialize)]
struct Function {
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(default, rename = "arguments")]
    _arguments: String,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Content<Part> {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TextPart {
    Text { text: String },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolPart {
    Text { text: String },
    ImageUrl { image_url: MediaUrl },
    ToolReference { tool_name: String },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AssistantPart {
    Text {
        text: String,
    },
    ImageUrl {
        image_url: MediaUrl,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        signature: Option<String>,
    },
    RedactedThinking {
        #[serde(default)]
        data: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UserPart {
    Text {
        text: String,
    },
    ImageUrl {
        image_url: MediaUrl,
    },
    VideoUrl {
        video_url: MediaUrl,
    },
    InputAudio {
        input_audio: Audio,
    },
    File {
        file: FilePart,
    },
    Document {
        source: Source,
        title: String,
        context: String,
        #[serde(deserialize_with = "Option::deserialize")]
        citations: Option<Citations>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum MediaUrl {
    Url(String),
    Object {
        url: String,
        #[serde(default)]
        detail: String,
    },
}

#[derive(Deserialize, Serialize)]
struct Audio {
    data: String,
    format: AudioFormat,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum AudioFormat {
    Wav,
    Mp3,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct FilePart {
    file_data: String,
    file_id: String,
    filename: String,
    format: String,
    detail: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Source {
    Text { media_type: String, data: String },
}

#[derive(Deserialize, Serialize)]
struct Citations {
    enabled: bool,
}
