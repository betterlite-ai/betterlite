use std::time::Duration;

use betterlite_config::types::ModelDeployment;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message as PromptMessage;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::google_count_tokens::decode::GoogleCountResponse;
use betterlite_vertex::google_token_counter::counter::{CountTokensCall, StudioTokenCounter};
use betterlite_vertex::google_token_counter::deployment::DeploymentParams;
use betterlite_vertex::google_token_counter::reply::{
    CountReply, TokenCountResponse as GeminiResponse,
};
use indexmap::IndexMap;

use super::super::TokenCountRequest;
use super::super::TokenCountResponse;
use super::super::UtilityRouteError;
use super::super::decode;
use super::super::internal;
use super::count::list_json;
use crate::state::ServerState;

// StudioTokenCounter.count_tokens: the studio deployment params and the client that sends the count
pub(super) async fn gemini_count(
    state: &ServerState,
    counter: &StudioTokenCounter,
    deployment: &ModelDeployment,
    model_to_use: &str,
    request: &TokenCountRequest,
) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
    let prompts: Vec<PromptMessage> = match list_json(request.messages.as_ref()) {
        Some(value) => decode(&value)?,
        None => Vec::new(),
    };
    let contents = list_json(request.contents.as_ref());
    let tools = list_json(request.tools.as_ref());
    let params = &deployment.litellm_params;
    let call = CountTokensCall {
        model_to_use,
        messages: &prompts,
        contents: contents.as_ref(),
        deployment: DeploymentParams {
            model: params.model.as_deref(),
            api_key: params.api_key.as_ref(),
            gemini_api_key: None,
            api_base: params.api_base.as_deref(),
            timeout: params
                .timeout
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
            vertex: VertexParams::default(),
            vertex_count_tokens_location: None,
        },
        request_model: &request.model,
        tools: tools.as_ref(),
        system: request.system.as_ref(),
    };
    let deadline = state.shared.client.limits.read_timeout;
    match counter
        .count_tokens(&state.shared.client, &call, deadline)
        .await
    {
        Ok(answer) => gemini_response(answer).map(Some),
        // the provider's APIError escapes _try_provider_token_count, so the request answers the generic 500
        Err(error) => Err(internal(&error)),
    }
}

pub(super) fn gemini_response(
    response: GeminiResponse,
) -> Result<TokenCountResponse, UtilityRouteError> {
    let original = response
        .original_response
        .as_ref()
        .map(gemini_reply)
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

fn gemini_reply(reply: &CountReply) -> Result<Json, UtilityRouteError> {
    match reply {
        CountReply::Google(google) => Ok(google_reply(google)),
        CountReply::Partner(partner) => decode(partner),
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
