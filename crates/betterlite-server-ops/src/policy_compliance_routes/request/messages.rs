use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

// JsonObject validates provider dictionaries without collecting their keys or values.
use betterlite_anthropic::cache_plan::wire::{Content, JsonObject, Ttl};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailMessage;

// Guardrails and the agent need the original messages, including provider fields.
pub(super) fn validate(rows: &[GuardrailMessage]) -> Result<(), serde_json::Error> {
    serde_json::to_value(rows)
        .and_then(serde_json::from_value::<Vec<Message>>)
        .map(drop)
}

// LiteLLM's AllMessageValues union makes required fields depend on the role.
#[derive(Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum Message {
    User {
        #[serde(rename = "content")]
        _content: Content<Part<SharedPart, UserPart>>,
        #[serde(default, rename = "cache_control")]
        _cache: CacheControl,
    },
    Assistant {
        #[serde(rename = "content")]
        _content: Option<Content<Part<SharedPart, ThinkingBlock>>>,
        #[serde(rename = "name")]
        _name: Option<String>,
        #[serde(rename = "tool_calls")]
        _calls: Option<Vec<Call>>,
        #[serde(rename = "function_call")]
        _function: Option<Function>,
        #[serde(rename = "reasoning_content")]
        _reasoning: Option<String>,
        #[serde(default, rename = "cache_control")]
        _cache: CacheControl,
        #[serde(rename = "thinking_blocks")]
        _thinking_blocks: Option<Vec<ThinkingBlock>>,
        #[serde(rename = "reasoning_items")]
        _reasoning_items: Option<Vec<ReasoningItem>>,
    },
    Tool {
        #[serde(rename = "content")]
        _content: Content<Part<SharedPart, ToolPart>>,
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
        #[serde(default, rename = "cache_control")]
        _cache: CacheControl,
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
    #[serde(rename = "provider_specific_fields")]
    _provider_fields: Option<JsonObject>,
}

// A missing cache directive is allowed, but a present one must be an ephemeral object.
#[derive(Default, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CacheControl {
    #[default]
    #[serde(skip)]
    Missing,
    Ephemeral {
        #[serde(default, rename = "ttl")]
        _ttl: Ttl,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ReasoningItem {
    Reasoning {
        #[serde(default, rename = "id")]
        _id: String,
        #[serde(rename = "encrypted_content")]
        _encrypted: Option<String>,
        #[serde(default, rename = "summary")]
        _summary: Vec<SummaryBlock>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SummaryBlock {
    SummaryText {
        #[serde(default, rename = "text")]
        _text: String,
    },
}

// Thinking blocks also accept arbitrary provider cache dictionaries and null.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ThinkingBlock {
    Thinking {
        #[serde(default, rename = "thinking")]
        _thinking: String,
        #[serde(rename = "signature")]
        _signature: Option<String>,
        #[serde(rename = "cache_control")]
        _cache: Option<JsonObject>,
    },
    RedactedThinking {
        #[serde(default, rename = "data")]
        _data: String,
        #[serde(rename = "cache_control")]
        _cache: Option<JsonObject>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Part<Shared, Specific> {
    Common(Shared),
    RoleSpecific(Specific),
}

type SharedPart = Part<TextPart, ImagePart>;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TextPart {
    Text {
        #[serde(rename = "text")]
        _text: String,
        #[serde(default, rename = "cache_control")]
        _cache: CacheControl,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ImagePart {
    ImageUrl {
        #[serde(rename = "image_url")]
        _image_url: MediaUrl<ImageUrl>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolPart {
    ToolReference { tool_name: String },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UserPart {
    VideoUrl {
        #[serde(rename = "video_url")]
        _video_url: MediaUrl<UrlFields>,
    },
    InputAudio {
        #[serde(rename = "input_audio")]
        _input_audio: Audio,
    },
    File {
        #[serde(rename = "file")]
        _file: FilePart,
    },
    Document {
        #[serde(rename = "source")]
        _source: Source,
        #[serde(rename = "title")]
        _title: String,
        #[serde(rename = "context")]
        _context: String,
        #[serde(rename = "citations", deserialize_with = "Option::deserialize")]
        _citations: Option<Citations>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum MediaUrl<Fields> {
    Url(String),
    Object(Fields),
}

#[derive(Deserialize, Serialize)]
struct UrlFields {
    url: String,
    #[serde(default)]
    detail: String,
}

#[derive(Deserialize)]
struct ImageUrl {
    #[serde(flatten)]
    _url: UrlFields,
    #[serde(default, rename = "format")]
    _format: String,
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

#[derive(Deserialize)]
struct FilePart {
    #[serde(flatten)]
    _fields: FileFields,
    #[serde(default = "default_video_metadata", rename = "video_metadata")]
    _metadata: JsonObject,
}

const fn default_video_metadata() -> JsonObject {
    JsonObject {
        entries: IgnoredAny,
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct FileFields {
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
