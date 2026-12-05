use serde::Serialize;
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

// the Python helper's view: the branch that answered, every provider call, the kept diagnostics,
// the searches, and the answer's id and output types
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
            let calls = create_calls_view(&fakes.create_calls()?)?;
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
            let calls = provider_calls_view(&fakes.provider_params()?)?;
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

fn create_calls_view(calls: &[DispatchCall]) -> Result<Vec<Value>, Box<HelperError>> {
    calls.iter().map(create_call_view).collect()
}

fn create_call_view(call: &DispatchCall) -> Result<Value, Box<HelperError>> {
    let input = to_value(&call.input)?;
    let tools = match &call.tools {
        Some(found) => to_value(found)?,
        None => Value::Null,
    };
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

fn provider_calls_view(calls: &[ParameterMap]) -> Result<Vec<Value>, Box<HelperError>> {
    calls.iter().map(provider_call_view).collect()
}

// the stream branch's provider call as aresponses received it, minus the four forwarded names
fn provider_call_view(params: &ParameterMap) -> Result<Value, Box<HelperError>> {
    let mut fields = match params_view(params)? {
        Value::Object(fields) => fields,
        other => {
            return Err(helper_error(
                "the scripted provider params were not an object",
            ));
        }
    };
    let input = take(&mut fields, "input");
    let model = take(&mut fields, "model");
    let tools = take(&mut fields, "tools");
    let previous_response_id = take(&mut fields, "previous_response_id");
    Ok(json!({
        "input": input,
        "model": model,
        "tools": tools,
        "previous_response_id": previous_response_id,
        "params": Value::Object(fields),
    }))
}

fn take(fields: &mut Map<String, Value>, name: &str) -> Value {
    match fields.remove(name) {
        Some(value) => value,
        None => Value::Null,
    }
}

fn params_view(params: &ParameterMap) -> Result<Value, Box<HelperError>> {
    let mut fields = Map::new();
    for (name, value) in params {
        fields.insert(name.clone(), to_value(value)?);
    }
    Ok(Value::Object(fields))
}

fn file_search_view(found: &ResponsesFileSearchLoopResult) -> Result<Value, Box<HelperError>> {
    let calls = follow_up_calls_view(&found.calls)?;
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

fn follow_up_calls_view(calls: &[FollowUpCall]) -> Result<Vec<Value>, Box<HelperError>> {
    calls.iter().map(follow_up_call_view).collect()
}

// the emulated kwargs carry previous_response_id, which the view lifts back beside the call
fn follow_up_call_view(call: &FollowUpCall) -> Result<Value, Box<HelperError>> {
    let input = to_value(&call.input)?;
    let tools = match &call.tools {
        Some(found) => to_value(found)?,
        None => Value::Null,
    };
    let mut fields = Map::new();
    for (name, value) in &call.kwargs {
        fields.insert(name.clone(), to_value(value)?);
    }
    let previous_response_id = take(&mut fields, "previous_response_id");
    Ok(json!({
        "input": input,
        "model": call.model.clone(),
        "tools": tools,
        "previous_response_id": previous_response_id,
        "params": Value::Object(fields),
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
        let value = to_value(item)?;
        let Some(kind) = value.get("type") else {
            return Err(helper_error("an output item has no type"));
        };
        output_types.push(kind.clone());
    }
    Ok(json!({"id": response.id.clone(), "output_types": output_types}))
}

fn to_value<T>(value: &T) -> Result<Value, Box<HelperError>>
where
    T: Serialize,
{
    serde_json::to_value(value).map_err(|error| helper_error(&error.to_string()))
}
