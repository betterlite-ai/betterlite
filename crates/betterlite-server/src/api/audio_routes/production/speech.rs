use std::fmt::Display;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::runway::speech::response::task_limits;
use betterlite_core::api::speech_call::call::SpeechCall;
use betterlite_core::api::speech_call::error::SpeechCallError;
use betterlite_core::api::speech_call::service::SpeechDispatch;
use betterlite_core::api::speech_chat_bridge::{
    SpeechCompletionCall, SpeechCompletionOutput, SpeechCompletions,
};
use betterlite_core::api::speech_providers::config_source::SpeechProviderConfigs;
use betterlite_core::api::speech_providers::operations::{ProviderSpeechOperations, SpeechClients};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;

use super::super::calls::{AudioFailure, ServedSpeech, SpeechCallInput, generic_failure};
use super::provider_error::failure;
use super::support::{Routing, call_logging, has_slug};
use crate::state::ServerState;

pub(super) async fn speech(
    state: &ServerState,
    call: SpeechCallInput<'_>,
    deployment: &ChatDeployment,
) -> Result<ServedSpeech, AudioFailure> {
    let tasks = task_client(state, &deployment.litellm_model).await?;
    let submission = Submission::resolve(state, deployment)?;
    let initial = submission.initial(state, deployment).await?;
    let routing = Routing::new(state);
    let snapshot = state.shared.model_cost.load();
    let context = routing.context(&snapshot.catalog);
    let settings = &state.config.sections.speech_call;
    let configs = SpeechProviderConfigs::default();
    let clients = SpeechClients {
        shared: &initial,
        tasks: &tasks,
        deployment: has_slug(&deployment.litellm_model, &["minimax", "runwayml"])
            .then_some(deployment.model_id.as_str()),
        httpx: submission.httpx,
        fresh: || submission.fresh(state),
    };
    let operations = ProviderSpeechOperations {
        transport: &clients,
        settings,
        secrets: &state.shared.live_secrets,
        credentials: Some(&state.shared.aws_credentials),
    };
    let dispatch = SpeechDispatch {
        settings,
        resolution: &context,
        transport: &state.shared.client,
        completions: &NoCompletions,
        configs: &configs,
        operations: &operations,
    };
    let request = request(call, deployment)?;
    let mut logging = call_logging(state, "speech", &request.model).map_err(|error| {
        AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
    })?;
    let audio = dispatch
        .speech(&request, &mut logging, &state.executor.redactor)
        .await
        .map_err(|error| failure(error, &deployment.litellm_model, &state.executor.redactor))?;
    Ok(served(audio, deployment))
}

async fn task_client(state: &ServerState, model: &str) -> Result<ProxiedClient, AudioFailure> {
    if !model.starts_with("runwayml/") {
        return Ok(state.shared.client.clone());
    }
    let limits =
        task_limits(state.config.sections.routing_timeouts.global).map_err(client_failure)?;
    let tls = TlsPolicy::resolve(&state.config, &state.shared.environment, None)
        .map_err(client_failure)?;
    build_client(state, tls, limits, httpx_proxy(state)?).await
}

fn httpx_proxy(state: &ServerState) -> Result<Arc<ProxyPolicy>, AudioFailure> {
    // HTTPX uses the environment proxies independently of the aiohttp trust switches.
    let proxies = state
        .shared
        .environment
        .iter()
        .filter(|(name, _)| {
            name.to_ascii_lowercase().ends_with("_proxy") || name.as_str() == "REQUEST_METHOD"
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    ProxyPolicy::resolve(&ProxyTrust::default(), &proxies)
        .map(Arc::new)
        .map_err(client_failure)
}

struct Submission {
    tls: TlsPolicy,
    limits: TransportLimits,
    policy: Arc<ProxyPolicy>,
    httpx: bool,
}

impl Submission {
    fn resolve(state: &ServerState, deployment: &ChatDeployment) -> Result<Self, AudioFailure> {
        let verify = state
            .executor
            .deployments
            .iter()
            .position(|entry| entry.model_id == deployment.model_id)
            .and_then(|index| state.config.model_list.get(index))
            .and_then(|entry| entry.litellm_params.ssl_verify);
        let tls = TlsPolicy::resolve(&state.config, &state.shared.environment, verify)
            .map_err(client_failure)?;
        let httpx = tls.http2
            || state
                .config
                .sections
                .aiohttp_transport_toggle
                .disable_aiohttp_transport;
        let policy = if httpx {
            httpx_proxy(state)?
        } else {
            Arc::clone(&state.shared.client.policy)
        };
        let limits = TransportLimits {
            connect_timeout: deployment.timeout,
            read_timeout: deployment.timeout,
            ..TransportLimits::DEFAULT
        };
        Ok(Self {
            tls,
            limits,
            policy,
            httpx,
        })
    }

    async fn initial(
        &self,
        state: &ServerState,
        deployment: &ChatDeployment,
    ) -> Result<ProxiedClient, AudioFailure> {
        let shared = &state.shared.client;
        if shared.network_mock || !has_slug(&deployment.litellm_model, &["minimax", "runwayml"]) {
            return Ok(shared.clone());
        }
        let client = shared
            .deployments
            .get(&deployment.model_id)
            .unwrap_or(shared);
        if !self.httpx
            && client.limits.connect_timeout == self.limits.connect_timeout
            && client.limits.read_timeout == self.limits.read_timeout
        {
            return Ok(client.clone());
        }
        build_client(
            state,
            self.tls.clone(),
            self.limits,
            Arc::clone(&self.policy),
        )
        .await
    }

    async fn fresh(&self, state: &ServerState) -> Option<ProxiedClient> {
        // A retry must retain the deployment's verification settings even if the global policy is weaker.
        build_client(
            state,
            self.tls.clone(),
            self.limits,
            Arc::clone(&self.policy),
        )
        .await
        .ok()
    }
}

async fn build_client(
    state: &ServerState,
    tls: TlsPolicy,
    limits: TransportLimits,
    policy: Arc<ProxyPolicy>,
) -> Result<ProxiedClient, AudioFailure> {
    let shared = &state.shared.client;
    // Applying TLS policy can read SSL_CERT_FILE synchronously.
    let mut client = shared
        .tracker
        .spawn_blocking(move || {
            let builder = apply_policy(base_builder(), &tls)?;
            ProxiedClient::build(builder, &policy, limits).map_err(TlsError::Http)
        })
        .await
        .map_err(client_failure)?
        .map_err(client_failure)?;
    client.tracker = shared.tracker.clone();
    client.network_mock = shared.network_mock;
    Ok(client)
}

fn client_failure<T>(source: T) -> AudioFailure
where
    T: Display,
{
    tracing::warn!("could not initialize the speech client: {source}");
    AudioFailure::Other(generic_failure(
        String::from("could not initialize the speech client"),
        None,
        None,
        None,
        None,
    ))
}

fn request(
    call: SpeechCallInput<'_>,
    deployment: &ChatDeployment,
) -> Result<SpeechCall, AudioFailure> {
    if !has_slug(&deployment.litellm_model, &["minimax", "runwayml"]) {
        call.named_voice()?;
    }
    let options = call.options;
    let mut kwargs = Object::new();
    if !options.extra_headers.is_empty() {
        let headers = serde_json::to_value(&options.extra_headers).map_err(|source| {
            AudioFailure::Other(generic_failure(source.to_string(), None, None, None, None))
        })?;
        kwargs.insert(String::from("extra_headers"), headers);
    }
    Ok(SpeechCall {
        model: deployment.litellm_model.clone(),
        input: call.input.to_owned(),
        voice: call.voice,
        api_key: call.api_key.or_else(|| deployment.api_key.clone()),
        api_base: Some(deployment.api_base.clone()).filter(|base| !base.is_empty()),
        api_version: None,
        organization: deployment.organization.clone(),
        project: None,
        custom_llm_provider: None,
        base_url: None,
        max_retries: None,
        timeout_seconds: Some(deployment.timeout_seconds),
        metadata: None,
        response_format: options
            .response_format
            .map(|format| format.wire_name().to_owned()),
        speed: options.speed,
        instructions: options.instructions.clone(),
        headers: None,
        client: None,
        shared_session: None,
        aspeech: true,
        kwargs,
    })
}

pub(super) fn served(content: BinaryContent, deployment: &ChatDeployment) -> ServedSpeech {
    ServedSpeech {
        content_type: content_type(&content.headers),
        body: stream::once(ready(Ok::<Vec<u8>, HttpError>(content.body))).boxed(),
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
    }
}

fn content_type(headers: &IndexMap<String, String>) -> Option<String> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.clone())
}

struct NoCompletions;

impl SpeechCompletions for NoCompletions {
    type Error = SpeechCallError;
    fn speech_completion(
        &self,
        _call: SpeechCompletionCall<'_>,
    ) -> impl Future<Output = Result<SpeechCompletionOutput, SpeechCallError>> + Send {
        ready(Err(SpeechCallError::Internal {
            message: String::from("the speech bridge is not composed on the audio route"),
        }))
    }
}
