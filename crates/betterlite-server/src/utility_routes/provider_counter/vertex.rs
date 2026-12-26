mod credentials;
mod tests;

use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::tls::Verification;
use betterlite_config::types::ModelDeployment;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_prompts::message_content::Message as PromptMessage;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::credential_sources::sdk::{
    CredentialClock, GoogleAuth, HttpPolicy, SystemClock,
};
use betterlite_vertex::google_token_counter::counter::{
    CountRuntime, CountTokensCall, VertexTokenCounter,
};
use betterlite_vertex::google_token_counter::deployment::DeploymentParams;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_refresh::CredentialRefresh;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;

use self::credentials::RouteCredentials;
use super::super::TokenCountRequest;
use super::super::TokenCountResponse;
use super::super::UtilityRouteError;
use super::super::decode;
use super::super::internal;
use super::count::list_json;
use super::gemini::gemini_response;
use crate::server::chat_setup::vertex_embedding::media_clock;
use crate::state::ServerState;

// the vertex_ai arm of the provider counter: LiteLLM's VertexAITokenCounter over the deployment's pinned project, location and credentials
pub(crate) struct VertexCounter {
    // boxed so this variant stays close to the size of the enum's older variants
    pub(super) counter: Box<VertexTokenCounter>,
    pin: VertexPin,
}

impl VertexCounter {
    pub(super) fn from_deployment(state: &ServerState, index: usize) -> Self {
        Self {
            counter: Box::new(VertexTokenCounter {
                settings: state.config.sections.vertex_credential_sources.clone(),
            }),
            pin: state
                .executor
                .deployments
                .get(index)
                .map_or_else(VertexPin::default, VertexPin::from_chat),
        }
    }
}

// LiteLLM reads each alias pair with `or`, so an empty first spelling falls through to the second
#[derive(Default)]
struct VertexPin {
    project: Option<String>,
    location: Option<String>,
    credentials: Option<ConfiguredCredentials>,
}

impl VertexPin {
    fn from_chat(chat: &ChatDeployment) -> Self {
        Self {
            project: first_text(
                chat.vertex_project.as_deref(),
                chat.vertex_project_secondary
                    .as_ref()
                    .map(|(_alias, text)| text.as_str()),
            )
            .map(str::to_owned),
            location: first_text(
                chat.vertex_location.as_deref(),
                chat.vertex_location_secondary
                    .as_ref()
                    .map(|(_alias, text)| text.as_str()),
            )
            .map(str::to_owned),
            credentials: first_credential(
                chat.vertex_credentials.as_ref(),
                chat.vertex_credentials_secondary
                    .as_ref()
                    .map(|(_alias, secret)| secret),
            ),
        }
    }
}

fn first_text<'text>(
    primary: Option<&'text str>,
    secondary: Option<&'text str>,
) -> Option<&'text str> {
    primary
        .filter(|text| !text.is_empty())
        .or_else(|| secondary.filter(|text| !text.is_empty()))
}

fn first_credential(
    primary: Option<&SecretString>,
    secondary: Option<&SecretString>,
) -> Option<ConfiguredCredentials> {
    let chosen = primary
        .filter(|secret| !secret.expose_secret().is_empty())
        .or_else(|| secondary.filter(|secret| !secret.expose_secret().is_empty()))?;
    Some(ConfiguredCredentials::Text(chosen.clone()))
}

struct RequestLists {
    prompts: Vec<PromptMessage>,
    contents: Option<Json>,
    tools: Option<Json>,
}

fn request_lists(request: &TokenCountRequest) -> Result<RequestLists, UtilityRouteError> {
    let prompts: Vec<PromptMessage> = match list_json(request.messages.as_ref()) {
        Some(value) => decode(&value)?,
        None => Vec::new(),
    };
    Ok(RequestLists {
        prompts,
        contents: list_json(request.contents.as_ref()),
        tools: list_json(request.tools.as_ref()),
    })
}

// VertexTokenCounter.count_tokens: the deployment params, one request-scoped credential cache and the media fetcher the message conversion reads
pub(super) async fn vertex_count(
    state: &ServerState,
    counter: &VertexCounter,
    deployment: &ModelDeployment,
    model_to_use: &str,
    request: &TokenCountRequest,
) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
    let lists = request_lists(request)?;
    let call = count_call(counter, deployment, model_to_use, request, &lists);
    let (cache, refresh, fetcher) = route_runtime(state)?;
    let snapshot = state.shared.model_cost.load();
    let runtime = CountRuntime {
        transport: &state.shared.client,
        refresh: &refresh,
        catalog: snapshot.catalog.as_ref(),
        mint: cache.as_ref(),
        fetcher: &fetcher,
    };
    let answer = counter
        .counter
        .count_tokens(&runtime, &call, state.shared.client.limits.read_timeout)
        .await;
    refresh.shutdown().await;
    match answer {
        Ok(Some(response)) => gemini_response(response).map(Some),
        Ok(None) => Ok(None),
        // the provider's APIError escapes _try_provider_token_count, so the request answers the generic 500
        Err(error) => Err(internal(&error)),
    }
}

fn count_call<'call>(
    counter: &'call VertexCounter,
    deployment: &'call ModelDeployment,
    model_to_use: &'call str,
    request: &'call TokenCountRequest,
    lists: &'call RequestLists,
) -> CountTokensCall<'call> {
    CountTokensCall {
        model_to_use,
        messages: &lists.prompts,
        contents: lists.contents.as_ref(),
        deployment: deployment_params(deployment, &counter.pin),
        request_model: &request.model,
        tools: lists.tools.as_ref(),
        system: request.system.as_ref(),
    }
}

fn deployment_params<'call>(
    deployment: &'call ModelDeployment,
    pin: &'call VertexPin,
) -> DeploymentParams<'call> {
    let params = &deployment.litellm_params;
    DeploymentParams {
        model: params.model.as_deref(),
        api_key: params.api_key.as_ref(),
        gemini_api_key: None,
        api_base: params.api_base.as_deref(),
        timeout: params
            .timeout
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
        vertex: VertexParams {
            project: pin.project.as_deref(),
            ai_project: None,
            location: pin.location.as_deref(),
            ai_location: None,
            credentials: pin.credentials.as_ref(),
            ai_credentials: None,
        },
        vertex_count_tokens_location: None,
    }
}

fn route_runtime(
    state: &ServerState,
) -> Result<
    (
        Arc<CredentialCache>,
        CredentialRefresh,
        Fetcher<SystemResolver>,
    ),
    UtilityRouteError,
> {
    let clock: Arc<dyn CredentialClock> = Arc::new(SystemClock);
    let executor = Arc::new(RouteCredentials {
        environment: state.config.sections.vertex_credential_sources.adc.clone(),
        google: GoogleAuth {
            client: state.shared.client.clone(),
            policy: HttpPolicy::default(),
        },
        clock: Arc::clone(&clock),
        aws: Arc::new(state.shared.aws_credentials.clone()),
    });
    let cache = Arc::new(CredentialCache::new(clock, executor));
    let refresh = CredentialRefresh::new(Arc::clone(&cache), TaskTracker::new());
    Ok((cache, refresh, media_fetcher(state)?))
}

fn media_fetcher(state: &ServerState) -> Result<Fetcher<SystemResolver>, UtilityRouteError> {
    let policy = &state.config.sections.user_url_policy;
    let validator = UrlValidator::new(
        SystemResolver,
        &policy.user_url_allowed_hosts,
        &Verification::Enabled,
    );
    Fetcher::new(
        state.shared.client.clone(),
        UserUrlFetcher {
            validator,
            validation: policy.user_url_validation,
        },
        state
            .config
            .sections
            .image_url_download
            .max_download_size_mb,
        media_clock(),
    )
    .map_err(|error| internal(&error))
}
