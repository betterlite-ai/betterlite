use betterlite_a2a::agent_card::ProtocolVersion;
use betterlite_a2a::version_convert::{self, JsonObject, normalize_stream_event};
use betterlite_core::agents::json::AgentJson;
use betterlite_proxy::agent_endpoints::a2a_stream::ports::StreamEventConverter;
use indexmap::IndexMap;

const VERSION_HEADER: &str = "a2a-version";

// LiteLLM's _PASCAL_TO_WIRE: the A2A 1.0 method names and the 0.3 wire names they stand for
const PASCAL_TO_WIRE: [(&str, &str); 11] = [
    ("SendMessage", "message/send"),
    ("SendStreamingMessage", "message/stream"),
    ("GetTask", "tasks/get"),
    ("ListTasks", "tasks/list"),
    ("CancelTask", "tasks/cancel"),
    ("SubscribeToTask", "tasks/resubscribe"),
    (
        "CreateTaskPushNotificationConfig",
        "tasks/pushNotificationConfig/set",
    ),
    (
        "GetTaskPushNotificationConfig",
        "tasks/pushNotificationConfig/get",
    ),
    (
        "ListTaskPushNotificationConfigs",
        "tasks/pushNotificationConfig/list",
    ),
    (
        "DeleteTaskPushNotificationConfig",
        "tasks/pushNotificationConfig/delete",
    ),
    ("GetExtendedAgentCard", "agent/getAuthenticatedExtendedCard"),
];

#[must_use]
pub fn wire_method(method: &str) -> Option<&'static str> {
    PASCAL_TO_WIRE
        .iter()
        .find(|(pascal, _wire)| *pascal == method)
        .map(|(_pascal, wire)| *wire)
}

// LiteLLM's _served_version: the agent's own version governs, then a PascalCase method or an a2a-version 1.x header
#[must_use]
pub fn served_version(
    card: &JsonObject,
    original_method: Option<&str>,
    headers: &IndexMap<String, String>,
) -> ProtocolVersion {
    match card.get("protocolVersion").and_then(AgentJson::as_str) {
        Some("0.3") => return ProtocolVersion::V0_3,
        Some("1.0") => return ProtocolVersion::V1_0,
        Some(_) | None => {}
    }
    let pascal = original_method.and_then(wire_method).is_some();
    let header_1x = headers
        .get(VERSION_HEADER)
        .is_some_and(|value| value.starts_with("1."));
    if pascal || header_1x {
        ProtocolVersion::V1_0
    } else {
        ProtocolVersion::V0_3
    }
}

// B4812's normalize_stream_event at the version this request is served at, for both stream relays
#[derive(Clone, Copy, Debug)]
pub struct ServedEvents {
    pub version: ProtocolVersion,
}

impl StreamEventConverter for ServedEvents {
    fn convert(&self, event: JsonObject, request_id: Option<&AgentJson>) -> JsonObject {
        let jsonrpc_id = request_id.and_then(version_convert::request_id);
        normalize_stream_event(event, self.version, jsonrpc_id.as_ref())
    }
}
