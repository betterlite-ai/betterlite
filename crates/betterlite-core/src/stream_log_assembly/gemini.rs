use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessError;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::usage_sum::{PromptTokensDetails, Usage};
use serde::Serialize;
use serde_json::Number;

use super::{chat, convert};

pub struct Request<'call> {
    pub body: &'call [u8],
    pub model: &'call str,
    pub now: i64,
    pub legacy_functions: bool,
}

pub type Transform = fn(&Request<'_>) -> Result<Json, SuccessError>;

pub(super) fn generate(state: &LoggingState, transform: Transform) -> Result<Json, SuccessError> {
    let upstream = state.httpx_response.as_ref().ok_or_else(|| {
        SuccessError::LoggedResult(
            "Google GenAI Generate Content: httpx_response is None".to_owned(),
        )
    })?;
    transform(&Request {
        body: &upstream.body,
        model: &state.model,
        now: state
            .completion_start_time
            .unwrap_or(state.start_time)
            .timestamp(),
        legacy_functions: matches!(state.optional_params.get("functions"), Some(Json::List(_))),
    })
}

pub fn project<Choices>(
    candidates: &Choices,
    usage: &Usage,
    created: i64,
) -> Result<Extra, SuccessError>
where
    Choices: Serialize,
{
    let mut choices: Vec<Extra> = convert(candidates)?;
    for choice in &mut choices {
        if let Some(Json::Text(native)) = choice.shift_remove("native_finish_reason") {
            let fields = Extra::from([("native_finish_reason".to_owned(), Json::Text(native))]);
            choice.insert("provider_specific_fields".to_owned(), Json::Object(fields));
        }
        if choice.get("logprobs") == Some(&Json::Null) {
            choice.shift_remove("logprobs");
        }
        if let Some(Json::Object(message)) = choice.get_mut("message") {
            chat::format_message(message);
        }
    }
    Ok(Extra::from([
        (
            "object".to_owned(),
            Json::Text("chat.completion".to_owned()),
        ),
        ("created".to_owned(), Json::Number(Number::from(created))),
        ("system_fingerprint".to_owned(), Json::Null),
        (
            "choices".to_owned(),
            Json::List(choices.into_iter().map(Json::Object).collect()),
        ),
        ("usage".to_owned(), usage_fields(usage)),
    ]))
}

fn usage_fields(usage: &Usage) -> Json {
    let mut fields = Extra::from([
        (
            "prompt_tokens".to_owned(),
            Json::Number(Number::from(usage.prompt_tokens)),
        ),
        (
            "completion_tokens".to_owned(),
            Json::Number(Number::from(usage.completion_tokens)),
        ),
        (
            "total_tokens".to_owned(),
            Json::Number(Number::from(usage.total_tokens)),
        ),
    ]);
    let prompt = usage
        .prompt_tokens_details
        .as_ref()
        .map_or(Json::Null, |details| {
            let cached = details
                .cached_tokens
                .map_or(Json::Null, |count| Json::Number(Number::from(count)));
            fields.insert("cache_read_input_tokens".to_owned(), cached.clone());
            prompt_details(details, cached)
        });
    fields.insert("prompt_tokens_details".to_owned(), prompt);
    let completion = usage
        .completion_tokens_details
        .as_ref()
        .map_or(Json::Null, |details| {
            Json::Object(present(&[
                ("text_tokens", details.text_tokens),
                ("image_tokens", details.image_tokens),
                ("audio_tokens", details.audio_tokens),
                ("video_tokens", details.video_tokens),
                ("reasoning_tokens", details.reasoning_tokens),
            ]))
        });
    fields.insert("completion_tokens_details".to_owned(), completion);
    Json::Object(fields)
}

fn present(values: &[(&str, Option<i64>)]) -> Extra {
    values
        .iter()
        .filter_map(|(name, value)| {
            value.map(|count| ((*name).to_owned(), Json::Number(Number::from(count))))
        })
        .collect()
}

fn prompt_details(details: &PromptTokensDetails, cached: Json) -> Json {
    let mut counters = Extra::from([("cached_tokens".to_owned(), cached)]);
    for (key, value) in [
        ("audio_tokens", details.audio_tokens),
        ("text_tokens", details.text_tokens),
        ("image_tokens", details.image_tokens),
        ("video_tokens", details.video_tokens),
    ] {
        counters.insert(
            key.to_owned(),
            value.map_or(Json::Null, |count| Json::Number(Number::from(count))),
        );
    }
    counters.extend(present(&[
        ("web_search_requests", details.web_search_requests),
        (
            "google_maps_grounding_requests",
            details.google_maps_grounding_requests,
        ),
        ("tool_use_tokens", details.tool_use_tokens),
    ]));
    Json::Object(counters)
}
