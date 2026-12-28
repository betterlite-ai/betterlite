use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::runway::speech::response::task_limits;
use betterlite_core::api::speech_call::call::SpeechCall;
use betterlite_core::api::speech_call::error::{SpeechCallError, SpeechException, SpeechFailure};
use betterlite_core::api::speech_call::operations::SpeechOperations;
use betterlite_core::api::speech_call::service::SpeechDispatch;
use betterlite_core::api::speech_call_plan::{AsyncSpeech, SpeechReturn};
use betterlite_core::api::speech_chat_bridge::{
    SpeechCompletionCall, SpeechCompletionOutput, SpeechCompletions,
};
use betterlite_core::api::speech_providers::config_source::SpeechProviderConfigs;
use betterlite_core::api::speech_providers::operations::{ProviderSpeechOperations, SpeechClients};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::routing_timeouts::seconds::Seconds;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;
use tokio::sync::Mutex;

use super::super::calls::{AudioFailure, ServedSpeech, SpeechCallInput, generic_failure};
use super::build_client;
use super::provider_error::{client_failure, provider_failure};
use super::support::{Routing, call_logging, has_slug};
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
    mut call: SpeechCallInput<'_>,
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
    let target = submission_model(deployment);
    let (timeout, versions) = call.prepare_submission(state, deployment, index, target)?;
    let submission = Submission::resolve(state, index, env, timeout)?;
    let tasks = task_client(state, versions.is_some(), env).await?;
    let request = request(call, deployment, timeout.0)?;
    let clients = SpeechClients {
        shared: &submission.initial(state, deployment).await?,
        tasks: &tasks,
        deployment: target.map(|_| deployment.model_id.as_str()),
        httpx: submission.httpx,
        runway_versions: versions.as_deref().unwrap_or_default(),
        fresh: || async { submission.client(state).await.ok() },
    };
    let operations = ProviderSpeechOperations {
        transport: &clients,
        settings: &sections.speech_call,
        secrets: &state.shared.live_secrets,
        credentials: Some(&state.shared.aws_credentials),
    };
    let audio = invoke(state, model, request, &context, &operations).await?;
    Ok(served(audio, deployment))
}

async fn invoke<O: SpeechOperations + Sync>(
    state: &ServerState,
    model: &str,
    request: SpeechCall,
    context: &ResolutionContext<'_>,
    operations: &O,
) -> Result<BinaryContent, AudioFailure> {
    let settings = &state.config.sections.speech_call;
    let configs = SpeechProviderConfigs::default();
    let dispatch = SpeechDispatch {
        settings,
        resolution: context,
        transport: &state.shared.client,
        completions: &NoCompletions,
        configs: &configs,
        operations,
    };
    let mut logging = call_logging(state, "speech", model).map_err(|error| {
        AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
    })?;
    let redactor = &state.executor.redactor;
    if !has_slug(model, &["minimax", "runwayml"]) {
        return dispatch
            .speech(&request, &mut logging, redactor)
            .await
            .map_err(failure);
    }
    let service = AsyncSpeech {
        invoker: &dispatch,
        resolution: context,
    };
    let result = service.aspeech(request, &Mutex::new(logging)).await;
    match result.map_err(|error| provider_failure(&error, redactor))? {
        SpeechReturn::Finished(content) => Ok(content),
        SpeechReturn::Coroutine(pending) => pending.await.map_err(client_failure),
    }
}

fn request(
    call: SpeechCallInput<'_>,
    deployment: &ChatDeployment,
    timeout: f64,
) -> Result<SpeechCall, AudioFailure> {
    let options = call.options;
    let mut kwargs = Object::new();
    if call.headers_supplied {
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
        custom_llm_provider: call.custom_llm_provider,
        base_url: None,
        max_retries: None,
        timeout_seconds: Some(timeout),
        metadata: None,
        response_format: call.response_format,
        speed: options.speed,
        instructions: options.instructions,
        headers: None,
        client: None,
        shared_session: None,
        aspeech: true,
        kwargs,
    })
}

async fn task_client(
    state: &ServerState,
    runway: bool,
    environment: &BTreeMap<String, String>,
) -> Result<ProxiedClient, AudioFailure> {
    if !runway {
        return Ok(state.shared.client.clone());
    }
    let limits =
        task_limits(state.config.sections.routing_timeouts.global).map_err(client_failure)?;
    let tls = TlsPolicy::resolve(&state.config, environment, None).map_err(client_failure)?;
    let policy = Arc::new(ProxyPolicy::resolve_httpx(environment));
    build_client(state, tls, limits, policy).await
}

struct Submission {
    tls: TlsPolicy,
    limits: TransportLimits,
    policy: Arc<ProxyPolicy>,
    httpx: bool,
}

impl Submission {
    fn resolve(
        state: &ServerState,
        index: Option<usize>,
        environment: &BTreeMap<String, String>,
        timeout: Seconds,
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
        let duration = timeout
            .duration("the speech attempt timeout")
            .map_err(client_failure)?;
        Ok(Self {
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
        let tls = self.tls.clone();
        let policy = Arc::clone(&self.policy);
        build_client(state, tls, self.limits, policy).await
    }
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

fn failure(exception: SpeechException) -> AudioFailure {
    let status = match &exception.failure {
        SpeechFailure::Mapped(class) => class.metadata().status_code,
        SpeechFailure::Class { .. } => 500,
    };
    AudioFailure::Other(generic_failure(
        exception.message,
        None,
        None,
        Some(status),
        None,
    ))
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
