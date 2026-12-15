use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessError;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::usage_sum::{PromptTokensDetails, Usage};
use betterlite_vertex::gemini_response::complete::{
    CompleteRequest, CompleteResponse, assemble_complete_response,
};
use betterlite_vertex::gemini_response::decode::decode_generate_content;
use betterlite_vertex::gemini_response_parts::projection::CallMode;
use http::HeaderMap;
use serde_json::Number;
use uuid::Uuid;

use super::{chat, convert};

pub(super) fn generate(state: &LoggingState) -> Result<Json, SuccessError> {
    let upstream = state.httpx_response.as_ref().ok_or_else(|| {
        SuccessError::LoggedResult(
            "Google GenAI Generate Content: httpx_response is None".to_owned(),
        )
    })?;
    let request = CompleteRequest {
        model: &state.model,
        now: state
            .completion_start_time
            .unwrap_or(state.start_time)
            .timestamp(),
        call_mode: if matches!(state.optional_params.get("functions"), Some(Json::List(_))) {
            CallMode::LegacyFunction
        } else {
            CallMode::Tools
        },
    };
    // GenAI passes a fresh HTTP 200 without headers to the Gemini transform.
    let response = decode_generate_content(&upstream.body)
        .and_then(|body| {
            assemble_complete_response(&body, &HeaderMap::new(), &request, &mut Uuid::new_v4)
        })
        .map_err(|_error| {
            SuccessError::LoggedResult("Could not transform the GenAI response".to_owned())
        })?;
    project(response, request.now)
}

fn project(response: CompleteResponse, created: i64) -> Result<Json, SuccessError> {
    let mut choices: Vec<Extra> = convert(&response.choices)?;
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
    let mut fields = Extra::from([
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
        ("usage".to_owned(), usage_fields(&response.usage)),
    ]);
    insert_metadata(&mut fields, response);
    Ok(Json::Object(fields))
}

fn insert_metadata(fields: &mut Extra, response: CompleteResponse) {
    fields.insert("model".to_owned(), Json::Text(response.model));
    fields.insert("id".to_owned(), Json::Text(response.id));
    let mut hidden = Extra::new();
    if let Some(metadata) = response.metadata {
        for (key, values) in [
            ("vertex_ai_grounding_metadata", metadata.grounding_metadata),
            (
                "vertex_ai_url_context_metadata",
                metadata.url_context_metadata,
            ),
            ("vertex_ai_safety_results", metadata.safety_results),
            ("vertex_ai_citation_metadata", metadata.citation_metadata),
        ] {
            fields.insert(key.to_owned(), Json::List(values.clone()));
            hidden.insert(key.to_owned(), Json::List(values));
        }
    }
    if let Some(provider) = response.provider_specific_fields {
        let specific =
            Extra::from([("traffic_type".to_owned(), Json::Text(provider.traffic_type))]);
        hidden.insert(
            "provider_specific_fields".to_owned(),
            Json::Object(specific),
        );
    }
    fields.insert("_hidden_params".to_owned(), Json::Object(hidden));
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
    let mut prompt = Json::Null;
    if let Some(details) = &usage.prompt_tokens_details {
        let cached = details
            .cached_tokens
            .map_or(Json::Null, |count| Json::Number(Number::from(count)));
        fields.insert("cache_read_input_tokens".to_owned(), cached.clone());
        prompt = prompt_details(details, cached);
    }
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
