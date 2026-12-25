pub mod decision;
pub mod saved;

use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_server_base::json_body::BodyError;
use betterlite_server_management::member_router_writes::body::text;
use serde::Deserialize;

use crate::router_preview_validation::{self, error::PreviewError};

#[derive(Deserialize)]
#[serde(untagged)]
enum System {
    Text(String),
    Blocks(Vec<JsonObject>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    prompt: Option<String>,
    messages: Option<Vec<JsonObject>>,
    system: Option<System>,
    tools: Option<Vec<JsonObject>>,
    complexity_router_config: JsonObject,
    router_name: Option<String>,
    default_model: Option<String>,
    saved_model_id: Option<String>,
    team_id: Option<String>,
}

#[derive(Debug)]
pub struct Request {
    pub body: JsonObject,
    pub config: JsonObject,
    pub router_name: String,
    pub default_model: Option<String>,
    pub saved_model_id: Option<String>,
    pub team_id: Option<String>,
}

fn turn(prompt: Option<String>, messages: Option<Vec<JsonObject>>) -> Result<Vec<Json>, BodyError> {
    let rows = match (prompt, messages) {
        (Some(ask), None) if !ask.trim().is_empty() => vec![JsonObject::from_iter([
            ("role".to_owned(), Json::Text("user".to_owned())),
            ("content".to_owned(), Json::Text(ask)),
        ])],
        (None, Some(rows)) if !rows.is_empty() => rows,
        _ => {
            return Err(BodyError::value_error(
                &["body"],
                "Provide exactly one nonempty prompt or messages list".to_owned(),
            ));
        }
    };
    for (index, row) in rows.iter().enumerate() {
        let issue = |reason: &str| {
            BodyError::value_error(&["body", "messages"], format!("messages[{index}] {reason}"))
        };
        if text(row.get("role")).is_none_or(|role| role.trim().is_empty()) {
            return Err(issue("needs a non-empty string role"));
        }
        if !matches!(
            row.get("content"),
            None | Some(Json::Text(_) | Json::List(_) | Json::Null)
        ) {
            return Err(issue("content must be a string, a list of blocks, or null"));
        }
    }
    Ok(rows.into_iter().map(Json::Object).collect())
}

pub fn route_probe(bytes: &[u8]) -> Result<Request, PreviewError> {
    let input: Input = router_preview_validation::parse(bytes)?;
    if input.saved_model_id.as_deref() == Some("") {
        return Err(PreviewError::Body(BodyError::value_error(
            &["body", "saved_model_id"],
            "Expected a nonempty id".to_owned(),
        )));
    }
    let messages = turn(input.prompt, input.messages)?;
    let mut body = JsonObject::from_iter([("messages".to_owned(), Json::List(messages))]);
    if let Some(system) = input.system {
        let value = match system {
            System::Text(value) => Json::Text(value),
            System::Blocks(rows) => Json::List(rows.into_iter().map(Json::Object).collect()),
        };
        body.insert("system".to_owned(), value);
    }
    if let Some(tools) = input.tools {
        body.insert(
            "tools".to_owned(),
            Json::List(tools.into_iter().map(Json::Object).collect()),
        );
    }
    Ok(Request {
        body,
        config: checked(input.complexity_router_config)?,
        router_name: input
            .router_name
            .unwrap_or_else(|| "auto_router_routing_test".to_owned()),
        default_model: input.default_model,
        saved_model_id: input.saved_model_id,
        team_id: input.team_id,
    })
}

fn checked(mut config: JsonObject) -> Result<JsonObject, PreviewError> {
    config.retain(|_, value| !matches!(value, Json::Null));
    for field in ["plugins", "classifier_plugin"] {
        if config.contains_key(field) {
            return Err(PreviewError::Plugin(field));
        }
    }
    if let Some(error) = router_preview_validation::validate(config.clone()).error {
        return Err(PreviewError::Body(BodyError::value_error(
            &["body", "complexity_router_config"],
            error,
        )));
    }
    Ok(config)
}

#[cfg(test)]
use crate::router_preview_validation::MAX_BYTES;
mod tests;
