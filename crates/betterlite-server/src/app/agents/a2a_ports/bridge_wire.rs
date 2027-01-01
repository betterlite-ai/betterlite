use betterlite_a2a::client::records::compat::{MessageKind, Role, TaskKind, TaskStatus};
use betterlite_a2a::completion_bridge::wire::MessageSendParams;
use betterlite_core::agents::json::AgentJson;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize, Serializer};

// AgentCore signs the SDK model dump, including nulls that the native A2A wire omits.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Params {
    configuration: Option<Configuration>,
    message: Message,
    metadata: Option<AgentJson>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Configuration {
    accepted_output_modes: Option<Vec<String>>,
    blocking: Option<bool>,
    history_length: Option<i64>,
    push_notification_config: Option<PushNotification>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PushNotification {
    authentication: Option<Authentication>,
    id: Option<String>,
    token: Option<PushSecret>,
    url: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Authentication {
    credentials: Option<PushSecret>,
    schemes: Vec<String>,
}

#[derive(Deserialize)]
struct PushSecret(SecretString);

impl Serialize for PushSecret {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.0.expose_secret())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Message {
    context_id: Option<String>,
    extensions: Option<Vec<String>>,
    #[serde(default)]
    kind: MessageKind,
    message_id: String,
    metadata: Option<AgentJson>,
    parts: Vec<Part>,
    reference_task_ids: Option<Vec<String>>,
    role: Role,
    task_id: Option<String>,
}

// The bridge copies the input parts into history but chooses its own message and task fields.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Submission {
    id: String,
    jsonrpc: String,
    result: SubmittedTask,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubmittedTask {
    context_id: String,
    history: Vec<HistoryMessage>,
    id: String,
    kind: TaskKind,
    status: TaskStatus,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HistoryMessage {
    context_id: String,
    kind: MessageKind,
    message_id: String,
    parts: Vec<Part>,
    role: Role,
    task_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Part {
    Text {
        text: String,
        metadata: Option<AgentJson>,
    },
    Data {
        data: AgentJson,
        metadata: Option<AgentJson>,
    },
    File {
        file: FileContent,
        metadata: Option<AgentJson>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
enum FileContent {
    Bytes {
        bytes: String,
        mime_type: Option<String>,
        name: Option<String>,
    },
    Uri {
        uri: String,
        mime_type: Option<String>,
        name: Option<String>,
    },
}

pub(super) fn for_signing(
    source: &MessageSendParams,
) -> Result<MessageSendParams, serde_json::Error> {
    let params: Params = serde_json::from_value(serde_json::to_value(source)?)?;
    let mut wire: MessageSendParams = serde_json::from_value(serde_json::to_value(params)?)?;
    // The bridge decodes these two nulls as None and would omit them from the signed envelope.
    wire.metadata.get_or_insert(AgentJson::Null);
    wire.message.metadata.get_or_insert(AgentJson::Null);
    Ok(wire)
}
