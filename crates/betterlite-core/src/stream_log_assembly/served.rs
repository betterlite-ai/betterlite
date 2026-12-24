use betterlite_models::decisions::Extra;
use serde::{Deserialize, Serialize};

// B580 accepts a wider upstream schema. A served Messages dict first passes AnthropicResponse validation.
#[derive(Deserialize, Serialize)]
pub(super) struct ServedMessage {
    id: String,
    #[serde(rename = "type")]
    kind: Kind,
    role: Role,
    model: String,
    content: Vec<Block>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    stop_reason: Option<StopReason>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    stop_sequence: Option<String>,
    usage: Usage,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Message,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Assistant,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum StopReason {
    EndTurn,
    MaxTokens,
    StopSequence,
    ToolUse,
    Refusal,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Extra,
        #[serde(flatten)]
        extra: Extra,
    },
    Thinking {
        thinking: String,
        #[serde(deserialize_with = "Deserialize::deserialize")]
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
}

#[derive(Deserialize, Serialize)]
struct Usage {
    input_tokens: i64,
    output_tokens: i64,
    #[serde(flatten)]
    extra: Extra,
}
