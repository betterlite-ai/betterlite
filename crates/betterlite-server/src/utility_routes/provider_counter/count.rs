use std::{future::Future, pin::Pin};

use betterlite_anthropic::count_tokens::counter::AnthropicTokenCounter;
use betterlite_anthropic::count_tokens::counter::TokenCounter as _;
use betterlite_bedrock::count_call::counter::BedrockTokenCounter;
use betterlite_bedrock::count_call::counter::TokenCounter as _;
use betterlite_bedrock::count_call::handler::BedrockCountTokensHandler;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::types::ModelDeployment;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::count_tokens::counter::OpenAiTokenCounter;
use betterlite_openai::count_tokens::counter::TokenCounter as _;
use betterlite_vertex::google_token_counter::counter::StudioTokenCounter;
use betterlite_vertex::google_token_counter::counter::TokenCounter as _;

use super::super::TokenCountRequest;
use super::super::TokenCountResponse;
use super::super::UtilityRouteError;
use super::anthropic::anthropic_count;
use super::bedrock::bedrock_count;
use super::gemini::gemini_count;
use super::openai::openai_count;
use super::vertex::{VertexCounter, vertex_count};
use crate::state::ServerState;

type ProviderAnswer = Result<Option<TokenCountResponse>, UtilityRouteError>;
type ProviderFuture<'call> = Pin<Box<dyn Future<Output = ProviderAnswer> + Send + 'call>>;

pub(crate) enum ProviderCounter {
    OpenAi(OpenAiTokenCounter),
    Anthropic(AnthropicTokenCounter<ProxiedClient>),
    Bedrock(BedrockTokenCounter<BedrockCountTokensHandler<ProxiedClient, AwsCredentialChain>>),
    Gemini(StudioTokenCounter),
    Vertex(VertexCounter),
}

impl ProviderCounter {
    #[must_use]
    pub(crate) fn should_use(&self, provider: Option<&str>) -> bool {
        match self {
            Self::OpenAi(counter) => counter.should_use_token_counting_api(provider),
            Self::Anthropic(counter) => counter.should_use_token_counting_api(provider),
            Self::Bedrock(counter) => counter.should_use_token_counting_api(provider),
            Self::Gemini(counter) => counter.should_use_token_counting_api(provider),
            Self::Vertex(counter) => counter.counter.should_use_token_counting_api(provider),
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
        match self {
            Self::OpenAi(counter) => openai_count(counter, deployment, model_to_use, request).await,
            Self::Anthropic(counter) => {
                anthropic_count(counter, deployment, model_to_use, request).await
            }
            Self::Bedrock(counter) => {
                // the boxed dyn future keeps the aws-sdk types out of the route's Send check
                let pending: ProviderFuture<'_> =
                    Box::pin(bedrock_count(counter, deployment, model_to_use, request));
                pending.await
            }
            Self::Gemini(counter) => {
                gemini_count(state, counter, deployment, model_to_use, request).await
            }
            Self::Vertex(counter) => {
                vertex_count(state, counter, deployment, model_to_use, request).await
            }
        }
    }
}

// the request's JSON lists as one Json list, the shape the provider counters decode
pub(super) fn list_json(items: Option<&Vec<JsonObject>>) -> Option<Json> {
    let entries = items?;
    let objects = entries.iter().cloned().map(Json::Object).collect();
    Some(Json::List(objects))
}
