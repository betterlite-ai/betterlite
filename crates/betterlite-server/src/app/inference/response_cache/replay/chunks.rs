use std::mem::take;

use betterlite_cache::replay::ReplayError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

const CHUNK_OBJECT: &str = "chat.completion.chunk";
const COPIED_FIELDS: [&str; 4] = ["id", "created", "model", "system_fingerprint"];
const USAGE_FIELDS: [&str; 3] = ["completion_tokens", "prompt_tokens", "total_tokens"];

// convert_to_streaming_response_async: one chunk per cached answer, or one per word when a single choice carries the text
pub(super) fn replay_chunks(cached: &JsonObject) -> Result<Vec<JsonObject>, ReplayError> {
    let Some(Json::List(listed)) = cached.get("choices") else {
        return Err(ReplayError::Shape {
            expected: "chat completion with a choices list",
        });
    };
    let mut choices = Vec::with_capacity(listed.len());
    for (index, choice) in listed.iter().enumerate() {
        choices.push(streaming_choice(choice, index)?);
    }
    let mut base = JsonObject::new();
    base.insert("object".to_owned(), Json::Text(CHUNK_OBJECT.to_owned()));
    for field in COPIED_FIELDS {
        if let Some(value) = cached.get(field) {
            base.insert(field.to_owned(), value.clone());
        }
    }
    let usage = match cached.get("usage") {
        Some(Json::Object(counts)) => Some(usage_of(counts)),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    let slices = match choices.as_slice() {
        [only] => content_slices(only),
        [] | [_, _, ..] => Vec::new(),
    };
    if slices.len() <= 1 {
        base.insert("choices".to_owned(), Json::List(choices));
        if let Some(counts) = usage {
            base.insert("usage".to_owned(), Json::Object(counts));
        }
        return Ok(vec![base]);
    }
    Ok(sliced(&base, &choices, &slices, usage.as_ref()))
}

fn streaming_choice(choice: &Json, index: usize) -> Result<Json, ReplayError> {
    let shape = ReplayError::Shape {
        expected: "chat completion choice with a message",
    };
    let Json::Object(fields) = choice else {
        return Err(shape);
    };
    let Some(Json::Object(message)) = fields.get("message") else {
        return Err(shape);
    };
    let mut delta = JsonObject::new();
    for field in ["content", "role", "function_call", "tool_calls"] {
        match message.get(field) {
            None | Some(Json::Null) => {}
            Some(value) => {
                delta.insert(field.to_owned(), value.clone());
            }
        }
    }
    if let Some(Json::List(calls)) = delta.get_mut("tool_calls") {
        indexed_tool_calls(calls);
    }
    let finish_reason = match fields.get("finish_reason") {
        None | Some(Json::Null) => fields.get("finish_details").cloned(),
        Some(reason) => Some(reason.clone()),
    };
    let mut streamed = JsonObject::new();
    streamed.insert("index".to_owned(), Json::Number(Number::from(index)));
    streamed.insert("delta".to_owned(), Json::Object(delta));
    streamed.insert(
        "finish_reason".to_owned(),
        finish_reason.unwrap_or(Json::Null),
    );
    let logprobs = fields.get("logprobs").cloned().unwrap_or(Json::Null);
    streamed.insert("logprobs".to_owned(), logprobs);
    Ok(Json::Object(streamed))
}

// a cached tool call without its own index takes its position in the list
fn indexed_tool_calls(calls: &mut [Json]) {
    if !matches!(calls.first(), Some(Json::Object(_))) {
        return;
    }
    for (position, call) in calls.iter_mut().enumerate() {
        if let Json::Object(fields) = call
            && !fields.contains_key("index")
        {
            fields.insert("index".to_owned(), Json::Number(Number::from(position)));
        }
    }
}

// Usage(completion_tokens=..., prompt_tokens=..., total_tokens=...) with 0 for a missing count
fn usage_of(counts: &JsonObject) -> JsonObject {
    let mut usage = JsonObject::new();
    for field in USAGE_FIELDS {
        let count = counts
            .get(field)
            .cloned()
            .unwrap_or_else(|| Json::Number(Number::from(0_u8)));
        usage.insert(field.to_owned(), count);
    }
    usage
}

fn content_slices(choice: &Json) -> Vec<String> {
    let Json::Object(fields) = choice else {
        return Vec::new();
    };
    let Some(Json::Object(delta)) = fields.get("delta") else {
        return Vec::new();
    };
    match delta.get("content") {
        Some(Json::Text(content)) => split_words(content),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => Vec::new(),
    }
}

// re.findall(r"\s*\S+\s*", content): leading space joins the first word and trailing space the word before it
fn split_words(content: &str) -> Vec<String> {
    let mut slices: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut seen_word = false;
    let mut after_space = false;
    for character in content.chars() {
        let space = character.is_whitespace();
        if !space && seen_word && after_space {
            slices.push(take(&mut current));
        }
        if !space {
            seen_word = true;
        }
        after_space = space;
        current.push(character);
    }
    if seen_word {
        slices.push(current);
    }
    slices
}

// each word is a copy of the chunk; later slices carry the content alone, and only the last one the finish reason and usage
fn sliced(
    base: &JsonObject,
    choices: &[Json],
    slices: &[String],
    usage: Option<&JsonObject>,
) -> Vec<JsonObject> {
    let last = slices.len().saturating_sub(1);
    let mut chunks = Vec::with_capacity(slices.len());
    for (position, piece) in slices.iter().enumerate() {
        let mut choice = match choices.first() {
            Some(Json::Object(fields)) => fields.clone(),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => JsonObject::new(),
        };
        let mut delta = match choice.get("delta") {
            Some(Json::Object(fields)) if position == 0 => fields.clone(),
            Some(_) | None => JsonObject::new(),
        };
        delta.insert("content".to_owned(), Json::Text(piece.clone()));
        choice.insert("delta".to_owned(), Json::Object(delta));
        if position > 0 {
            choice.insert("logprobs".to_owned(), Json::Null);
        }
        if position != last {
            choice.insert("finish_reason".to_owned(), Json::Null);
        }
        let mut chunk = base.clone();
        chunk.insert("choices".to_owned(), Json::List(vec![Json::Object(choice)]));
        if position == last
            && let Some(counts) = usage
        {
            chunk.insert("usage".to_owned(), Json::Object(counts.clone()));
        }
        chunks.push(chunk);
    }
    chunks
}
