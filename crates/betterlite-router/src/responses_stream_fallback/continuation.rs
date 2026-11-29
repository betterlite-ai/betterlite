use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use thiserror::Error;

// The developer instruction Router._build_responses_continuation_input appends, with the em dash it sends.
pub const CONTINUATION_INSTRUCTION: &str = "The previous assistant response was interrupted mid-stream. Continue exactly where it stopped \u{2014} do not repeat any of its content. Your response must read as a seamless continuation.";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ContinuationError {
    #[error("input must be a string, a list of Responses input items or null, not {found}")]
    WrongInputType { found: &'static str },
}

// Router._build_responses_continuation_input: the caller's input, then the instruction and the partial assistant text.
pub fn continuation_input(
    input: Option<&Json>,
    generated_content: &str,
) -> Result<Json, ContinuationError> {
    let mut items = match input {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Text(text)) => vec![message("user", "input_text", text)],
        Some(Json::List(items)) => items.clone(),
        Some(other) => {
            return Err(ContinuationError::WrongInputType { found: kind(other) });
        }
    };
    items.push(message("developer", "input_text", CONTINUATION_INSTRUCTION));
    items.push(message("assistant", "output_text", generated_content));
    Ok(Json::List(items))
}

fn message(role: &str, part_type: &str, text: &str) -> Json {
    let mut part = JsonObject::new();
    part.insert("type".to_owned(), Json::Text(part_type.to_owned()));
    part.insert("text".to_owned(), Json::Text(text.to_owned()));
    let mut message = JsonObject::new();
    message.insert("type".to_owned(), Json::Text(String::from("message")));
    message.insert("role".to_owned(), Json::Text(role.to_owned()));
    message.insert("content".to_owned(), Json::List(vec![Json::Object(part)]));
    Json::Object(message)
}

const fn kind(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "a boolean",
        Json::Number(_) => "a number",
        Json::Text(_) => "a string",
        Json::List(_) => "a list",
        Json::Object(_) => "an object",
    }
}
