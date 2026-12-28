use std::collections::BTreeMap;
use std::fmt::Display;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::runway::speech::response::task_limits;
use betterlite_core::api::speech_call::error::SpeechCallError;
use betterlite_core::api::speech_call::service::SpeechDispatch;
use betterlite_core::api::speech_call_plan::{AsyncSpeech, SpeechReturn};
use betterlite_core::api::speech_chat_bridge::{
    SpeechCompletionCall, SpeechCompletionOutput, SpeechCompletions,
};
use betterlite_core::api::speech_providers::config_source::SpeechProviderConfigs;
use betterlite_core::api::speech_providers::operations::{ProviderSpeechOperations, SpeechClients};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::files::records::BinaryContent;
use betterlite_router::routing_timeouts::plan::{RequestTimeouts, select_timeouts};
use betterlite_router::routing_timeouts::seconds::Seconds;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;
use tokio::sync::Mutex;

use super::super::calls::{AudioFailure, ServedSpeech, SpeechCallInput, generic_failure};
use super::provider_error::failure;
use super::support::{Routing, call_logging, has_slug};
use crate::routing::routing_timeouts;
use crate::state::ServerState;

pub(super) fn submission_model(deployment: &ChatDeployment) -> Option<&str> {
    // The resolved model includes custom_llm_provider even when the configured name is bare.
    match &deployment.provider {
        Provider::Unsupported { model } if has_slug(model, &["minimax", "runwayml"]) => Some(model),
        Provider::OpenAi { .. } | Provider::Unsupported { .. } => None,
    }
}

pub(super) async fn speech(
    state: &ServerState,
    call: SpeechCallInput<'_>,
    deployment: &ChatDeployment,
    index: Option<usize>,
    model: &str,
) -> Result<ServedSpeech, AudioFailure> {
    let routing = Routing::new(state);
    let snapshot = state.shared.model_cost.load();
    let sections = &state.config.sections;
    let custom_map = &sections.proxy_custom_dispatch.custom_provider_map;
    let names = custom_map
        .iter()
        .map(|item| item.provider.clone())
        .collect();
    let mut context = routing.context(&snapshot.catalog);
    context.custom_providers = &names;
    let env = context.environment;
    let submission = Submission::resolve(state, deployment, index, env, &call.timeouts)?;
    let tasks = task_client(state, model, env).await?;
    let initial = submission.initial(state, deployment).await?;
    let settings = &state.config.sections.speech_call;
    let configs = SpeechProviderConfigs::default();
    let (mut request, versions) = call.provider_request(deployment, model, submission.timeout.0)?;
    let clients = SpeechClients {
        shared: &initial,
        tasks: &tasks,
        deployment: submission_model(deployment).map(|_| deployment.model_id.as_str()),
        httpx: submission.httpx,
        runway_versions: &versions,
        fresh: || async { submission.client(state).await.ok() },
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
    let mut logging = call_logging(state, "speech", &request.model).map_err(|error| {
        AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
    })?;
    let redactor = &state.executor.redactor;
    let audio = if submission_model(deployment).is_some() {
        request.model.clone_from(&deployment.litellm_model);
        let providers = &sections.provider_resolution.deployments;
        request.custom_llm_provider = index.and_then(|position| providers.get(position)?.clone());
        let service = AsyncSpeech {
            invoker: &dispatch,
            resolution: &context,
        };
        match service
            .aspeech(request, &Mutex::new(logging))
            .await
            .map_err(|error| {
                error
                    .exception(redactor)
                    .map_or_else(|| client_failure(error), |mapped| failure(mapped, model))
            })? {
            SpeechReturn::Finished(content) => content,
            SpeechReturn::Coroutine(pending) => pending.await.map_err(client_failure)?,
        }
    } else {
        request.aspeech = true;
        dispatch
            .speech(&request, &mut logging, redactor)
            .await
            .map_err(|error| failure(error, model))?
    };
    Ok(served(audio, deployment))
}

async fn task_client(
    state: &ServerState,
    model: &str,
    environment: &BTreeMap<String, String>,
) -> Result<ProxiedClient, AudioFailure> {
    if !model.starts_with("runwayml/") {
        return Ok(state.shared.client.clone());
    }
    let limits =
        task_limits(state.config.sections.routing_timeouts.global).map_err(client_failure)?;
    let tls = TlsPolicy::resolve(&state.config, environment, None).map_err(client_failure)?;
    let policy = Arc::new(ProxyPolicy::resolve_httpx(environment));
    build_client(state, tls, limits, policy).await
}

fn submission_timeout(
    state: &ServerState,
    deployment: &ChatDeployment,
    index: Option<usize>,
    request: &RequestTimeouts,
) -> Result<Seconds, AudioFailure> {
    if submission_model(deployment).is_none() {
        return Ok(Seconds(deployment.timeout_seconds));
    }
    let settings = routing_timeouts::resolve(&state.config.sections.routing_timeouts)
        .map_err(client_failure)?;
    let params = index
        .and_then(|position| settings.deployments.get(position).copied())
        .unwrap_or_default();
    Ok(select_timeouts(request, &params, &settings.router).attempt)
}

struct Submission {
    timeout: Seconds,
    tls: TlsPolicy,
    limits: TransportLimits,
    policy: Arc<ProxyPolicy>,
    httpx: bool,
}

impl Submission {
    fn resolve(
        state: &ServerState,
        deployment: &ChatDeployment,
        index: Option<usize>,
        environment: &BTreeMap<String, String>,
        request: &RequestTimeouts,
    ) -> Result<Self, AudioFailure> {
        let verify = index
            .and_then(|position| state.config.model_list.get(position))
            .and_then(|entry| entry.litellm_params.ssl_verify);
        let tls = TlsPolicy::resolve(&state.config, environment, verify).map_err(client_failure)?;
        let toggle = "DISABLE_AIOHTTP_TRANSPORT";
        let httpx = tls.http2
            || state.config.sections.speech_call.disable_aiohttp_transport
            || betterlite_env::flag(toggle, environment.get(toggle).map_or("", String::as_str))
                .map_err(client_failure)?
                .unwrap_or(false);
        let policy = if httpx {
            Arc::new(ProxyPolicy::resolve_httpx(environment))
        } else {
            Arc::clone(&state.shared.client.policy)
        };
        let timeout = submission_timeout(state, deployment, index, request)?;
        let duration = timeout
            .duration("the speech attempt timeout")
            .map_err(client_failure)?;
        Ok(Self {
            timeout,
            tls,
            limits: TransportLimits {
                connect_timeout: duration,
                read_timeout: duration,
                ..TransportLimits::DEFAULT
            },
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
        if shared.network_mock || submission_model(deployment).is_none() {
            return Ok(shared.clone());
        }
        if !self.httpx
            && let Some(client) = shared.deployments.get(&deployment.model_id)
            && client.limits.connect_timeout == self.limits.connect_timeout
            && client.limits.read_timeout == self.limits.read_timeout
            && state
                .executor
                .deployments
                .iter()
                .filter(|entry| entry.model_id == deployment.model_id)
                .nth(1)
                .is_none()
        {
            return Ok(client.clone());
        }
        self.client(state).await
    }

    async fn client(&self, state: &ServerState) -> Result<ProxiedClient, AudioFailure> {
        // A retry must retain the deployment's verification settings even if the global policy is weaker.
        build_client(
            state,
            self.tls.clone(),
            self.limits,
            Arc::clone(&self.policy),
        )
        .await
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

fn client_failure(source: impl Display) -> AudioFailure {
    let message = "could not initialize the speech client";
    tracing::warn!("{message}: {source}");
    AudioFailure::Other(generic_failure(message.to_owned(), None, None, None, None))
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
