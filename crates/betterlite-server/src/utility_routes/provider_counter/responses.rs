use betterlite_anthropic::count_tokens::counter::TokenCountResponse as AnthropicResponse;
use betterlite_bedrock::count_call::counter::TokenCountResponse as BedrockResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::count_tokens::counter::TokenCountResponse as OpenAiResponse;
use betterlite_vertex::google_count_tokens::decode::GoogleCountResponse;
use betterlite_vertex::google_token_counter::error::CountTokensError;
use betterlite_vertex::google_token_counter::reply::{
    CountReply, TokenCountResponse as GeminiResponse,
};
use indexmap::IndexMap;
use serde::Serialize;

use super::super::TokenCountResponse;
use super::super::UtilityRouteError;

fn convert<T: Serialize>(value: &T) -> Result<Json, UtilityRouteError> {
    let encoded = serde_json::to_value(value)
        .map_err(|error| UtilityRouteError::internal(error.to_string()))?;
    serde_json::from_value(encoded).map_err(|error| UtilityRouteError::internal(error.to_string()))
}

pub(super) fn openai_response(
    response: OpenAiResponse,
) -> Result<TokenCountResponse, UtilityRouteError> {
    let original = response
        .original_response
        .as_ref()
        .map(convert)
        .transpose()?;
    Ok(TokenCountResponse {
        total_tokens: response.total_tokens,
        request_model: response.request_model,
        model_used: response.model_used,
        tokenizer_type: response.tokenizer_type,
        original_response: original,
        error: response.error,
        error_message: response.error_message,
        status_code: response.status_code,
    })
}

pub(super) fn anthropic_response(
    response: AnthropicResponse,
) -> Result<TokenCountResponse, UtilityRouteError> {
    Ok(TokenCountResponse {
        total_tokens: response.total_tokens,
        request_model: response.request_model,
        model_used: response.model_used,
        tokenizer_type: response.tokenizer_type,
        original_response: response.original_response.map(Json::Object),
        error: response.error,
        error_message: response.error_message,
        status_code: response.status_code,
    })
}

pub(super) fn bedrock_response(
    response: BedrockResponse,
) -> Result<TokenCountResponse, UtilityRouteError> {
    Ok(TokenCountResponse {
        total_tokens: response.total_tokens,
        request_model: response.request_model,
        model_used: response.model_used,
        tokenizer_type: response.tokenizer_type,
        original_response: response.original_response.map(Json::Object),
        error: response.error,
        error_message: response.error_message,
        status_code: response.status_code,
    })
}

pub(super) fn gemini_response(
    response: GeminiResponse,
) -> Result<TokenCountResponse, UtilityRouteError> {
    let original = match &response.original_response {
        Some(reply) => Some(gemini_reply(reply)?),
        None => None,
    };
    Ok(TokenCountResponse {
        total_tokens: response.total_tokens,
        request_model: response.request_model,
        model_used: response.model_used,
        tokenizer_type: response.tokenizer_type,
        original_response: original,
        error: response.error,
        error_message: response.error_message,
        status_code: response.status_code,
    })
}

fn gemini_reply(reply: &CountReply) -> Result<Json, UtilityRouteError> {
    match reply {
        CountReply::Google(google) => Ok(google_reply(google)),
        CountReply::Partner(partner) => convert(partner),
    }
}

// the count reply Google sent, under the camelCase names its wire uses
fn google_reply(google: &GoogleCountResponse) -> Json {
    let mut fields = IndexMap::new();
    if let Some(total) = google.total_tokens {
        fields.insert(
            String::from("totalTokens"),
            Json::Number(serde_json::Number::from(total)),
        );
    }
    if let Some(characters) = google.total_billable_characters {
        fields.insert(
            String::from("totalBillableCharacters"),
            Json::Number(serde_json::Number::from(characters)),
        );
    }
    if let Some(details) = &google.prompt_tokens_details {
        let items = details
            .iter()
            .map(|tokens| {
                Json::Object(IndexMap::from([
                    (
                        String::from("modality"),
                        Json::Text(tokens.modality.clone()),
                    ),
                    (
                        String::from("tokenCount"),
                        Json::Number(serde_json::Number::from(tokens.token_count)),
                    ),
                ]))
            })
            .collect();
        fields.insert(String::from("promptTokensDetails"), Json::List(items));
    }
    if let Some(tokenizer) = &google.tokenizer_used {
        fields.insert(
            String::from("tokenizer_used"),
            Json::Text(tokenizer.clone()),
        );
    }
    Json::Object(fields)
}

// the HTTP status the provider's failure carries, as _try_provider_token_count reports it
pub(super) fn gemini_failure(error: &CountTokensError) -> UtilityRouteError {
    let status = match error {
        CountTokensError::Google(cause) => cause.status_code(),
        CountTokensError::Partner(_)
        | CountTokensError::History(_)
        | CountTokensError::Message { .. }
        | CountTokensError::Overflow => 500,
    };
    UtilityRouteError::count_error("token_counting_error", status, error.to_string())
}
