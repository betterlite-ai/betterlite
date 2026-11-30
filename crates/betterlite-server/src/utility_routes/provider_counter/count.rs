use std::time::{Duration, SystemTime};

use betterlite_anthropic::count_tokens::counter::{
    AnthropicTokenCounter, CountTokensCall as AnthropicCall, TokenCounter as _,
};
use betterlite_bedrock::count_call::counter::{
    BedrockTokenCounter, CountTokensCall as BedrockCall, CountTokensDeployment, TokenCounter as _,
};
use betterlite_bedrock::count_call::handler::BedrockCountTokensHandler;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::types::ModelDeployment;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::count_tokens::counter::{
    CountTokensCall as OpenAiCall, OpenAiTokenCounter, TokenCounter as _,
};
use betterlite_openai::count_tokens::messages::ChatMessage;
use betterlite_openai::count_tokens::python_text::PyValue;
use betterlite_prompts::message_content::Message as PromptMessage;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::google_token_counter::counter::{
    CountTokensCall as GeminiCall, StudioTokenCounter, TokenCounter as _,
};
use betterlite_vertex::google_token_counter::deployment::DeploymentParams;

use super::super::TokenCountRequest;
use super::super::TokenCountResponse;
use super::super::UtilityRouteError;
use super::super::metadata::param_map;
use super::responses;
use crate::state::ServerState;

pub(crate) enum ProviderCounter {
    OpenAi(OpenAiTokenCounter),
    Anthropic(AnthropicTokenCounter<ProxiedClient>),
    Bedrock(BedrockTokenCounter<BedrockCountTokensHandler<ProxiedClient, AwsCredentialChain>>),
    Gemini(StudioTokenCounter),
}

impl ProviderCounter {
    #[must_use]
    pub(crate) fn should_use(&self, provider: Option<&str>) -> bool {
        match self {
            Self::OpenAi(counter) => counter.should_use_token_counting_api(provider),
            Self::Anthropic(counter) => counter.should_use_token_counting_api(provider),
            Self::Bedrock(counter) => counter.should_use_token_counting_api(provider),
            Self::Gemini(counter) => counter.should_use_token_counting_api(provider),
        }
    }

    // BaseTokenCounter.count_tokens for the provider that answered; None falls through to local counting
    pub(crate) async fn count(
        &self,
        state: &ServerState,
        deployment: &ModelDeployment,
        model_to_use: &str,
        request: &TokenCountRequest,
    ) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
        let messages = list_json(&request.messages);
        let tools = list_json(&request.tools);
        let contents = list_json(&request.contents);
        let system = request.system.clone();
        match self {
            Self::OpenAi(counter) => {
                let chat: Vec<ChatMessage> = match &messages {
                    Some(value) => from_json(value)?,
                    None => Vec::new(),
                };
                let typed_tools: Option<Vec<_>> =
                    tools.as_ref().map(|value| from_json(value)).transpose()?;
                let typed_system: Option<PyValue> =
                    system.as_ref().map(|value| from_json(value)).transpose()?;
                let call = OpenAiCall {
                    model_to_use,
                    messages: &chat,
                    deployment: Some(&deployment.litellm_params),
                    request_model: &request.model,
                    tools: typed_tools.as_deref(),
                    system: typed_system.as_ref(),
                };
                counter
                    .count_tokens(&call)
                    .await
                    .map(responses::openai_response)
                    .transpose()
            }
            Self::Anthropic(counter) => {
                let call = AnthropicCall {
                    model_to_use,
                    messages: messages.as_ref(),
                    contents: contents.as_ref(),
                    deployment: Some(&deployment.litellm_params),
                    request_model: &request.model,
                    tools: tools.as_ref(),
                    system: system.as_ref(),
                };
                counter
                    .count_tokens(&call)
                    .await
                    .map(responses::anthropic_response)
                    .transpose()
            }
            Self::Bedrock(counter) => {
                let parameters = CountTokensDeployment {
                    litellm_params: param_map(&deployment.litellm_params),
                };
                let call = BedrockCall {
                    model_to_use,
                    messages: messages.as_ref(),
                    deployment: Some(&parameters),
                    request_model: &request.model,
                    tools: tools.as_ref(),
                    system: system.as_ref(),
                    now: SystemTime::now(),
                };
                counter
                    .count_tokens(&call)
                    .await
                    .map(responses::bedrock_response)
                    .transpose()
            }
            Self::Gemini(counter) => {
                let prompts: Vec<PromptMessage> = match &messages {
                    Some(value) => from_json(value)?,
                    None => Vec::new(),
                };
                let call = GeminiCall {
                    model_to_use,
                    messages: &prompts,
                    contents: contents.as_ref(),
                    deployment: DeploymentParams {
                        model: deployment.litellm_params.model.as_deref(),
                        api_key: deployment.litellm_params.api_key.as_ref(),
                        gemini_api_key: None,
                        api_base: deployment.litellm_params.api_base.as_deref(),
                        timeout: deployment
                            .litellm_params
                            .timeout
                            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
                        vertex: VertexParams {
                            project: None,
                            ai_project: None,
                            location: None,
                            ai_location: None,
                            credentials: None,
                            ai_credentials: None,
                        },
                        vertex_count_tokens_location: None,
                    },
                    request_model: &request.model,
                    tools: tools.as_ref(),
                    system: system.as_ref(),
                };
                let deadline = state.shared.client.limits.read_timeout;
                match counter
                    .count_tokens(&state.shared.client, &call, deadline)
                    .await
                {
                    Ok(answer) => responses::gemini_response(answer).map(Some),
                    Err(error) => Err(responses::gemini_failure(&error)),
                }
            }
        }
    }
}

fn from_json<T: serde::de::DeserializeOwned>(value: &Json) -> Result<T, UtilityRouteError> {
    let encoded = serde_json::to_value(value)
        .map_err(|error| UtilityRouteError::internal(error.to_string()))?;
    serde_json::from_value(encoded).map_err(|error| UtilityRouteError::internal(error.to_string()))
}

fn list_json(items: &Option<Vec<JsonObject>>) -> Option<Json> {
    items
        .as_ref()
        .map(|entries| Json::List(entries.iter().cloned().map(Json::Object).collect()))
}
