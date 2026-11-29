use std::convert::Infallible;

use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::search_tool_routing::attempt::{SearchAttempt, select_attempt};
use betterlite_router::search_tool_routing::entry::{
    SearchToolEntry, SearchToolList, SearchToolParams,
};
use rand::TryRng;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    operation: Operation,
    search_tools: Vec<Row>,
    #[serde(default)]
    search_tool_name: Option<String>,
    #[serde(default)]
    call_params: JsonMap,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Matching,
    Replace,
    Select,
}

// one row as the database hands update_router_search_tools, extra fields and all
#[derive(Debug, Deserialize)]
struct Row {
    #[serde(default)]
    search_tool_id: Option<String>,
    #[serde(default)]
    search_tool_name: Option<String>,
    // a null map is read as empty, as the row parser feeding the router list does
    #[serde(default)]
    litellm_params: Option<JsonMap>,
    #[serde(default)]
    search_tool_info: Option<Json>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input.operation {
            Operation::Matching => matching(input),
            Operation::Replace => replace(input),
            Operation::Select => select(input),
        }
    }
}

fn matching(input: &Input) -> HelperResult {
    let list = SearchToolList::new(entries(input)?);
    let name = name(input)?;
    let matching = list
        .matching(name)
        .map_err(|error| value_error(error.to_string()))?;
    let tools: Vec<Value> = matching.iter().map(entry_json).collect();
    Ok(json!({"matching": tools}))
}

fn replace(input: &Input) -> HelperResult {
    let list = SearchToolList::new(Vec::new());
    list.replace(entries(input)?);
    let snapshot = list.snapshot();
    let tools: Vec<Value> = snapshot.iter().map(entry_json).collect();
    Ok(json!({"search_tools": tools}))
}

fn select(input: &Input) -> HelperResult {
    let list = SearchToolList::new(entries(input)?);
    let name = name(input)?;
    let attempt = select_attempt(&list, name, &input.call_params, &mut FirstDraw)
        .map_err(|error| value_error(error.to_string()))?;
    Ok(attempt_json(&attempt))
}

fn entries(input: &Input) -> Result<Vec<SearchToolEntry>, Box<HelperError>> {
    let mut tools = Vec::with_capacity(input.search_tools.len());
    for row in &input.search_tools {
        tools.push(entry(row)?);
    }
    Ok(tools)
}

fn entry(row: &Row) -> Result<SearchToolEntry, Box<HelperError>> {
    let fields = row.litellm_params.clone().unwrap_or_default();
    Ok(SearchToolEntry {
        search_tool_id: row.search_tool_id.clone(),
        search_tool_name: row.search_tool_name.clone(),
        litellm_params: params(&fields)?,
        search_tool_info: row.search_tool_info.clone(),
    })
}

fn params(fields: &JsonMap) -> Result<SearchToolParams, Box<HelperError>> {
    let mut extra = fields.clone();
    let search_provider = take_text(&mut extra, "search_provider")?;
    let api_key = take_text(&mut extra, "api_key")?.map(SecretString::from);
    let api_base = take_text(&mut extra, "api_base")?;
    Ok(SearchToolParams {
        search_provider,
        api_key,
        api_base,
        extra,
    })
}

fn take_text(fields: &mut JsonMap, key: &str) -> Result<Option<String>, Box<HelperError>> {
    match fields.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text)),
        Some(_) => Err(value_error(format!("{key} must be a string"))),
    }
}

fn name(input: &Input) -> Result<&str, Box<HelperError>> {
    input
        .search_tool_name
        .as_deref()
        .ok_or_else(|| value_error(String::from("search_tool_name is required")))
}

fn entry_json(entry: &SearchToolEntry) -> Value {
    json!({
        "search_tool_id": entry.search_tool_id,
        "search_tool_name": entry.search_tool_name,
        "litellm_params": params_json(&entry.litellm_params),
        "search_tool_info": entry.search_tool_info,
    })
}

// the typed fields are put back where the row had them, for the wire shape LiteLLM keeps
fn params_json(params: &SearchToolParams) -> Value {
    let mut fields = Map::new();
    if let Some(provider) = &params.search_provider {
        fields.insert(String::from("search_provider"), json!(provider));
    }
    if let Some(api_key) = &params.api_key {
        fields.insert(String::from("api_key"), json!(api_key.expose_secret()));
    }
    if let Some(api_base) = &params.api_base {
        fields.insert(String::from("api_base"), json!(api_base));
    }
    for (key, value) in &params.extra {
        fields.insert(key.clone(), json!(value));
    }
    Value::Object(fields)
}

fn attempt_json(attempt: &SearchAttempt) -> Value {
    let params: Map<String, Value> = attempt
        .params
        .iter()
        .map(|(key, value)| (key.clone(), json!(value)))
        .collect();
    let api_key = attempt.api_key.as_ref().map_or(Value::Null, |key| {
        Value::String(key.expose_secret().to_owned())
    });
    json!({
        "search_provider": &attempt.search_provider,
        "api_key": api_key,
        "api_base": &attempt.api_base,
        "params": Value::Object(params),
    })
}

fn value_error(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("ValueError"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

// random.choice on one matching tool always takes it, and the oracle case keeps one
struct FirstDraw;

impl TryRng for FirstDraw {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        Ok(0)
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        Ok(0)
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        dst.fill(0);
        Ok(())
    }
}
