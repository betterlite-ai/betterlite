use serde_json::{Map, Value, json};

use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_file_search_loop::ResponsesFileSearchLoopResult;
use betterlite_core::api::responses_file_search_loop::records::{FollowUpCall, UpstreamSearch};
use betterlite_core::api::responses_mcp_dispatch::records::{
    DispatchCall, DispatchDiagnostic, ResponsesMcpAnswer, ResponsesMcpDispatchResult,
    ResponsesMcpHandled,
};
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_oracle_helper_api::error::HelperError;

use super::support::{Fakes, helper_error};

// the Python helper's view: the branch, every provider call, the kept diagnostics, the searches and the answer
pub(super) fn render(
    result: &ResponsesMcpDispatchResult,
    fakes: &Fakes,
) -> Result<Value, Box<HelperError>> {
    match result {
        ResponsesMcpDispatchResult::Direct => Ok(direct_view()),
        ResponsesMcpDispatchResult::Handled(handled) => handled_view(handled, fakes),
        ResponsesMcpDispatchResult::FileSearch(found) => file_search_view(found),
    }
}

fn direct_view() -> Value {
    json!({
        "path": "direct",
        "calls": [],
        "diagnostics": [],
        "searches": [],
        "answer": Value::Null,
        "streaming": Value::Null,
    })
}

fn handled_view(handled: &ResponsesMcpHandled, fakes: &Fakes) -> Result<Value, Box<HelperError>> {
    let diagnostics = diagnostics_view(&handled.diagnostics);
    match &handled.answer {
        ResponsesMcpAnswer::Created(created) => {
            let answer = answer_view(created_response(created)?)?;
            let calls = fakes
                .create_calls()?
                .iter()
                .map(create_call_view)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(json!({
                "path": "handled",
                "calls": calls,
                "diagnostics": diagnostics,
                "searches": [],
                "answer": answer,
                "streaming": Value::Null,
            }))
        }
        ResponsesMcpAnswer::Streaming(streaming) => {
            let calls = fakes
                .provider_params()?
                .iter()
                .map(provider_call_view)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(json!({
                "path": "streaming",
                "calls": calls,
                "diagnostics": diagnostics,
                "searches": [],
                "answer": Value::Null,
                "streaming": {"discovery_events": streaming.round.mcp_discovery_events.len()},
            }))
        }
    }
}

fn created_response(created: &Created<()>) -> Result<&ResponsesApiResponse, Box<HelperError>> {
    match created {
        Created::Responses(stamped) => Ok(&stamped.response),
        Created::Raw(_) | Created::Live(_) | Created::Synthetic(_) | Created::Chat(_) => Err(
            helper_error("the scripted create answered something other than a response"),
        ),
    }
}

// the capture handler keeps exactly the two messages the Python helper records
fn reported(message: &str) -> bool {
    message.starts_with("Initial response")
        || (message.starts_with("Created ") && message.ends_with("MCP discovery events"))
}

fn diagnostics_view(diagnostics: &[DispatchDiagnostic]) -> Vec<Value> {
    diagnostics
        .iter()
        .filter(|entry| reported(&entry.message))
        .map(|entry| json!({"level": entry.level.clone(), "message": entry.message.clone()}))
        .collect()
}

fn create_call_view(call: &DispatchCall) -> Result<Value, Box<HelperError>> {
    let input = json!(&call.input);
    let tools = json!(&call.tools);
    let previous_response_id = match &call.previous_response_id {
        Some(id) => Value::String(id.clone()),
        None => Value::Null,
    };
    let params = params_view(&call.params)?;
    Ok(json!({
        "input": input,
        "model": call.model.clone(),
        "tools": tools,
        "previous_response_id": previous_response_id,
        "params": params,
    }))
}

// the stream branch's provider call as aresponses received it, minus the four forwarded names
fn provider_call_view(params: &ParameterMap) -> Result<Value, Box<HelperError>> {
    let mut fields = params_view(params)?;
    let input = take(&mut fields, "input");
    let model = take(&mut fields, "model");
    let tools = take(&mut fields, "tools");
    let previous_response_id = take(&mut fields, "previous_response_id");
    Ok(json!({
        "input": input,
        "model": model,
        "tools": tools,
        "previous_response_id": previous_response_id,
        "params": fields,
    }))
}

fn take(fields: &mut Map<String, Value>, name: &str) -> Value {
    match fields.remove(name) {
        Some(value) => value,
        None => Value::Null,
    }
}

fn params_view(params: &ParameterMap) -> Result<Map<String, Value>, Box<HelperError>> {
    let mut fields = Map::new();
    for (name, value) in params {
        fields.insert(
            name.clone(),
            serde_json::to_value(value).map_err(|error| helper_error(&error.to_string()))?,
        );
    }
    Ok(fields)
}

fn file_search_view(found: &ResponsesFileSearchLoopResult) -> Result<Value, Box<HelperError>> {
    let calls = found
        .calls
        .iter()
        .map(follow_up_call_view)
        .collect::<Result<Vec<_>, _>>()?;
    let searches: Vec<Value> = found.searches.iter().map(search_view).collect();
    let answer = answer_view(&found.response)?;
    Ok(json!({
        "path": "file_search",
        "calls": calls,
        "diagnostics": [],
        "searches": searches,
        "answer": answer,
        "streaming": Value::Null,
    }))
}

// the emulated kwargs carry previous_response_id, which the view lifts back beside the call
fn follow_up_call_view(call: &FollowUpCall) -> Result<Value, Box<HelperError>> {
    let input = json!(&call.input);
    let tools = json!(&call.tools);
    let mut fields = Map::new();
    for (name, value) in &call.kwargs {
        fields.insert(
            name.clone(),
            serde_json::to_value(value).map_err(|error| helper_error(&error.to_string()))?,
        );
    }
    let previous_response_id = take(&mut fields, "previous_response_id");
    Ok(json!({
        "input": input,
        "model": call.model.clone(),
        "tools": tools,
        "previous_response_id": previous_response_id,
        "params": fields,
    }))
}

fn search_view(search: &UpstreamSearch) -> Value {
    json!({
        "vector_store_id": search.vector_store_id.clone(),
        "query": search.query.clone(),
        "result_count": search.result_count,
        "failed": search.failed,
    })
}

fn answer_view(response: &ResponsesApiResponse) -> Result<Value, Box<HelperError>> {
    let mut output_types = Vec::with_capacity(response.output.len());
    for item in &response.output {
        let value = json!(item);
        let Some(kind) = value.get("type") else {
            return Err(helper_error("an output item has no type"));
        };
        output_types.push(kind.clone());
    }
    Ok(json!({"id": response.id.clone(), "output_types": output_types}))
}
