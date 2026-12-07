use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chatgpt::headers::SystemPlatformEnvironment;
use betterlite_openai::chatgpt::headers::session::{
    LitellmParamsInput, ParamsRecord, UuidSessionIdentity,
};
use betterlite_openai::response_events::{RawResponse, ResponsesReply};
use betterlite_openai::response_input::transform_responses_request;
use betterlite_prompts::arguments::json::Object;
use uuid::Uuid;

use crate::api::api_boundaries::ApiLimits;
use crate::api::chatgpt_responses::{self, EnvironmentRequest, ResponsesConfig as ChatGptConfig};
use crate::api::copilot_responses::ResponsesConfig as CopilotConfig;
use crate::api::copilot_responses::input::{LiteLlmParams, validated_input};
use crate::api::copilot_responses::stream::StreamItemIds;
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create_http::config::{CreateParams, CreateTransformRequest, Headers};
use crate::api::subscription_dispatch::{
    ChatGptLoginParts, CopilotAuthenticatorParts, SubscriptionRuntime,
};
use crate::api::vector_store_http_write::error::BaseLlmException;

// The leaves raise their own exceptions with a status; handle_error reads the status off this carrier
fn failure(status: u16, source: &impl Display) -> ConfigFailure {
    ConfigFailure::new(BaseLlmException {
        status_code: status,
        message: source.to_string(),
        headers: BTreeMap::new(),
        status_code_is_synthesized: false,
    })
}

fn chatgpt_config(
    runtime: &SubscriptionRuntime,
) -> Result<ChatGptConfig<ChatGptLoginParts>, ConfigFailure> {
    Ok(ChatGptConfig {
        authenticator: runtime
            .chatgpt_login()
            .map_err(|source| failure(500, &source))?,
        header_settings: runtime.chatgpt_headers.clone(),
    })
}

fn copilot_config(
    runtime: &SubscriptionRuntime,
) -> Result<CopilotConfig<CopilotAuthenticatorParts>, ConfigFailure> {
    Ok(CopilotConfig {
        credentials: runtime
            .copilot_authenticator()
            .map_err(|source| failure(500, &source))?,
        settings: runtime.copilot_chat.clone(),
        max_recurse_depth: runtime.max_recurse_depth,
        item_ids: StreamItemIds::default(),
    })
}

// ChatGPTResponsesAPIConfig.validate_environment: the login's token, base and account id under the caller's headers
pub(super) async fn chatgpt_env(
    runtime: &SubscriptionRuntime,
    headers: Headers,
    model: &str,
    params: &CreateParams,
) -> Result<Headers, ConfigFailure> {
    let mut config = chatgpt_config(runtime)?;
    // LiteLLM hands the leaf GenericLiteLLMParams, whose model_dump is dict(litellm_params) here
    let record: ParamsRecord =
        transcode(&params.to_map()).map_err(|source| failure(500, &source))?;
    let params = LitellmParamsInput::Mapping(record);
    config
        .validate_environment(EnvironmentRequest {
            headers,
            params: &params,
            model,
            platform: &SystemPlatformEnvironment,
            session: &UuidSessionIdentity,
        })
        .await
        .map_err(|source| failure(source.http_status().unwrap_or(500), &source))
}

// ChatGPTResponsesAPIConfig.get_complete_url: an explicit base wins over the authenticator's
pub(super) fn chatgpt_url(
    runtime: &SubscriptionRuntime,
    params: &CreateParams,
) -> Result<String, ConfigFailure> {
    let config = chatgpt_config(runtime)?;
    Ok(config.get_complete_url(params.api_base.as_deref()))
}

// transform_responses_api_request: the shared OpenAI preparation, then the Codex shape
pub(super) fn chatgpt_request(
    runtime: &SubscriptionRuntime,
    request: &CreateTransformRequest<'_>,
) -> Result<Object, ConfigFailure> {
    let config = chatgpt_config(runtime)?;
    config
        .transform_request(request.model, request.input, request.optional_params, None)
        .map_err(|source| failure(source.http_status().unwrap_or(500), &source))
}

// transform_response_api_response: a buffered SSE body is recovered into one response here
pub(super) fn chatgpt_reply(
    reply: &RawResponse<'_>,
    state: &mut LoggingState,
    env: &PrePostEnv<'_>,
) -> Result<ResponsesReply, ConfigFailure> {
    chatgpt_responses::transform_reply(
        reply,
        env.now.timestamp(),
        state,
        env,
        &ApiLimits::default(),
    )
    .map_err(|source| failure(source.http_status().unwrap_or(500), &source))
}

// GithubCopilotResponsesAPIConfig.validate_environment: an empty stored key is MissingKey at 401
pub(super) async fn copilot_env(
    runtime: &SubscriptionRuntime,
    headers: Headers,
    model: &str,
) -> Result<Headers, ConfigFailure> {
    let mut config = copilot_config(runtime)?;
    // GenericLiteLLMParams has no input attribute, so the proxy request never sets X-Initiator here
    config
        .validate_environment(headers, &LiteLlmParams::Map, model, Uuid::new_v4())
        .await
        .map_err(|source| failure(source.status(), &source))
}

// get_complete_url: an explicit base, then the cached endpoint, then the settings' base; a route's
// unset deployment base arrives as an empty string, which LiteLLM's `api_base or ...` treats as absent
pub(super) async fn copilot_url(
    runtime: &SubscriptionRuntime,
    params: &CreateParams,
) -> Result<String, ConfigFailure> {
    let mut config = copilot_config(runtime)?;
    let explicit = params.api_base.as_deref().filter(|value| !value.is_empty());
    Ok(config.get_complete_url(explicit).await)
}

// the Copilot reasoning override keeps every non-null field, then the shared OpenAI preparation runs
pub(super) fn copilot_request(
    request: &CreateTransformRequest<'_>,
) -> Result<Object, ConfigFailure> {
    let input = validated_input(request.input);
    transform_responses_request(
        request.model,
        &input,
        request.optional_params,
        ProviderId::GithubCopilot,
        None,
    )
    .map_err(ConfigFailure::new)
}
