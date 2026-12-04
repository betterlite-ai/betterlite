use std::collections::BTreeMap;

use betterlite_core::api::responses_mcp_stream_round::round::ResponsesMcpStreamRound;
use betterlite_core::api::responses_parameters::mcp_headers::McpHeaders;
use betterlite_openai::api::responses_objects::ResponseOutputItem;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};

// Item identity only: item models differ between the two stacks while type, id and call_id agree.
fn projected(items: &[ResponseOutputItem]) -> Result<Vec<Value>, Box<HelperError>> {
    items
        .iter()
        .map(|item| {
            let value = serde_json::to_value(item).or_value_error()?;
            Ok(json!({
                "type": value.get("type"),
                "id": value.get("id"),
                "call_id": value.get("call_id"),
            }))
        })
        .collect()
}

pub(super) fn state_value(round: &ResponsesMcpStreamRound) -> Result<Value, Box<HelperError>> {
    Ok(json!({
        "phase": round.phase,
        "finished": round.finished,
        "is_async": round.is_async,
        "model": round.model,
        "headers": header_view(&round.headers),
        "should_auto_execute": round.should_auto_execute,
        "cached_response_id": round.cached_response_id,
        "initial_creation_error": round.initial_creation_error.is_some(),
        "stream_error": round.stream_error.as_ref().map(|error| json!({
            "status_code": error.status_code,
            "message": error.message,
        })),
        "error_event_emitted": round.error_event_emitted,
        "last_sequence_number": round.last_sequence_number,
        "round_index": round.round_index,
        "output_index_offset": round.output_index_offset,
        "round_max_output_index": round.round_max_output_index,
        "composed_output": projected(&round.composed_output)?,
        "pending_mcp_call_items": projected(&round.pending_mcp_call_items)?,
        "collected_response_id": round
            .collected_response
            .as_ref()
            .map(|response| response.id.as_str()),
        "mcp_discovery_len": round.mcp_discovery_events.len(),
        "tool_execution_len": round.tool_execution_events.len(),
        "follow_up_pending": round.collected_response.is_some() && round.tool_results_for_response,
    }))
}

fn header_view(headers: &McpHeaders) -> Value {
    json!({
        "mcp_auth_header": headers
            .auth_header
            .as_ref()
            .map(|value| value.expose_secret().to_owned()),
        "mcp_server_auth_headers": headers.server_auth_headers.as_ref().map(exposed_servers),
        "oauth2_headers": headers.oauth2_headers.as_ref().map(exposed_headers),
        "raw_headers": headers.raw_headers,
    })
}

fn exposed_servers(
    servers: &BTreeMap<String, BTreeMap<String, SecretString>>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    servers
        .iter()
        .map(|(alias, entries)| (alias.clone(), exposed_headers(entries)))
        .collect()
}

fn exposed_headers(headers: &BTreeMap<String, SecretString>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}
