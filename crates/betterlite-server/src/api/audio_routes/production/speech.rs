use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex as StdMutex};

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::proxy::bypass::resolve_httpx;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::runway::speech::response::task_limits;
use betterlite_core::api::runway::tasks::poll::TaskTransport;
use betterlite_core::api::runway::video_lifecycle::artifact::ArtifactTransport;
use betterlite_core::api::speech_call::call::SpeechCall;
use betterlite_core::api::speech_call::error::{SpeechCallError, SpeechException, SpeechFailure};
use betterlite_core::api::speech_call::service::SpeechDispatch;
use betterlite_core::api::speech_call_plan::{AsyncSpeech, SpeechReturn};
use betterlite_core::api::speech_chat_bridge::{
    SpeechCompletionCall, SpeechCompletionOutput, SpeechCompletions,
};
use betterlite_core::api::speech_providers::SpeechInvocation;
use betterlite_core::api::speech_providers::config_source::SpeechProviderConfigs;
use betterlite_core::api::speech_providers::operations::{ProviderSpeechOperations, SpeechClients};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::reported_cost_from_headers;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_provider::provider::Provider;
use betterlite_router::routing_timeouts::seconds::Seconds;
use futures_util::{StreamExt as _, stream};
use tokio::sync::Mutex;

use super::super::calls::{
    AudioFailure, ServedSpeech, SpeechCallInput, SpeechRoute, generic_failure,
};
use super::provider_error::{client_failure, provider_failure};
use super::support::{Routing, call_logging};
use super::{ProviderCall, build_client, openai};
use crate::server::chat_setup::custom_providers;
use crate::state::ServerState;

pub(super) async fn speech<Context>(
    state: &ServerState,
    mut call: SpeechCallInput<'_>,
    deployment: &ChatDeployment,
    provider: &ProviderCall<'_, Context>,
    route: &SpeechRoute<'_>,
) -> Result<ServedSpeech, AudioFailure> {
    let routing = Routing::new(state);
    let snapshot = state.shared.model_cost.load();
    let names = custom_providers(&state.config);
    let mut context = routing.context(&snapshot.catalog);
    context.custom_providers = &names;
    let env = context.environment;
    let target = route.submission;
    let (timeout, versions) = call.prepare_submission(state, deployment, provider.index, target)?;
    let submission = Submission::resolve(state, provider.index, env, timeout)?;
    let request = request(call, &deployment.litellm_model, route, timeout.0)?;
    let selected = target.map(|_| deployment.model_id.as_str());
    let tls = &submission.tls;
    let limits = submission.limits;
    let policy = &submission.policy;
    let connect = || build_client(state, tls.clone(), limits, Arc::clone(policy));
    let clients = SpeechClients {
        shared: &match submission.reusable(state, selected) {
            Some(client) => client,
            None => connect().await?,
        },
        tasks: &match versions {
            Some(_) => task_client(state, env, None).await?,
            None => state.shared.client.clone(),
        },
        shared_poll: match route.poll_base {
            Some(base) => Some((base, task_client(state, env, Some(tls)).await?)),
            None => None,
        },
        deployment: selected,
        httpx: submission.httpx,
        runway_versions: versions.as_deref().unwrap_or_default(),
        fresh: || async { connect().await.ok() },
    };
    let override_slug = request.custom_llm_provider.as_deref();
    let eden = override_slug.unwrap_or_else(|| Provider::slug(deployment)) == "edenai";
    let wire = openai::Observed(&clients, &provider.headers, StdMutex::default());
    let audio = invoke(state, target, request, &context, &wire).await?;
    Ok(served(audio, deployment, eden))
}

async fn invoke<T>(
    state: &ServerState,
    target: Option<&str>,
    request: SpeechCall,
    context: &ResolutionContext<'_>,
    transport: &T,
) -> Result<BinaryContent, AudioFailure>
where
    T: SpeechTransport + TaskTransport + ArtifactTransport,
{
    let settings = &state.config.sections.speech_call;
    let operations = ProviderSpeechOperations {
        transport,
        settings,
        secrets: &state.shared.live_secrets,
        credentials: Some(&state.shared.aws_credentials),
    };
    let dispatch = SpeechDispatch {
        settings,
        secrets: &state.shared.live_secrets,
        resolution: context,
        transport: &state.shared.client,
        completions: &NoCompletions,
        configs: &SpeechProviderConfigs::default(),
        operations: &operations,
    };
    let model = target.unwrap_or(&request.model);
    let mut logging = call_logging(state, "speech", model).map_err(|error| {
        AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
    })?;
    let redactor = &state.executor.redactor;
    if target.is_none() {
        let response = dispatch.speech(&request, &mut logging, redactor).await;
        return response.map_err(failure);
    }
    let service = AsyncSpeech {
        invoker: &SpeechInvocation(&dispatch),
        resolution: context,
    };
    let result = service.aspeech(request, &Mutex::new(logging)).await;
    match result.map_err(|error| provider_failure(&error, redactor))? {
        SpeechReturn::Finished(audio) => Ok(audio),
        SpeechReturn::Coroutine(pending) => pending.await.map_err(client_failure),
    }
}

fn request(
    call: SpeechCallInput<'_>,
    model: &str,
    route: &SpeechRoute<'_>,
    timeout: f64,
) -> Result<SpeechCall, AudioFailure> {
    let connection = route.connection;
    let api_base = connection.map(|entry| entry.api_base.as_str());
    let mut kwargs = Object::new();
    if call.headers_supplied {
        let headers = serde_json::to_value(&call.options.extra_headers).map_err(|source| {
            AudioFailure::Other(generic_failure(source.to_string(), None, None, None, None))
        })?;
        kwargs.insert(String::from("extra_headers"), headers);
    }
    Ok(SpeechCall {
        model: model.to_owned(),
        input: call.input.to_owned(),
        voice: call.voice,
        api_key: call.api_key.or_else(|| route.api_key.cloned()),
        api_base: api_base.filter(|base| !base.is_empty()).map(str::to_owned),
        api_version: None,
        organization: call
            .organization
            .or_else(|| connection?.organization.clone()),
        project: call.project,
        custom_llm_provider: call.custom_llm_provider,
        base_url: None,
        max_retries: None,
        timeout_seconds: Some(timeout),
        metadata: None,
        response_format: call.response_format,
        speed: call.options.speed,
        instructions: call.options.instructions,
        headers: None,
        client: None,
        shared_session: None,
        aspeech: true,
        kwargs,
    })
}

async fn task_client(
    state: &ServerState,
    environment: &BTreeMap<String, String>,
    verification: Option<&TlsPolicy>,
) -> Result<ProxiedClient, AudioFailure> {
    let limits =
        task_limits(state.config.sections.routing_timeouts.global).map_err(client_failure)?;
    let tls = verification
        .cloned()
        .map_or_else(|| TlsPolicy::resolve(&state.config, environment, None), Ok)
        .map_err(client_failure)?;
    build_client(state, tls, limits, Arc::new(resolve_httpx(environment))).await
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
            Arc::new(resolve_httpx(environment))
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

    fn reusable(&self, state: &ServerState, selected: Option<&str>) -> Option<ProxiedClient> {
        let shared = &state.shared.client;
        let Some(id) = selected.filter(|_| !shared.network_mock) else {
            return Some(shared.clone());
        };
        if !self.httpx
            && let Some(client) = shared.deployments.get(id)
            && client.limits.connect_timeout == self.limits.connect_timeout
            && client.limits.read_timeout == self.limits.read_timeout
            && state
                .executor
                .deployments
                .iter()
                .filter(|entry| entry.model_id == id)
                .nth(1)
                .is_none()
        {
            return Some(client.clone());
        }
        None
    }
}

fn served(content: BinaryContent, deployment: &ChatDeployment, eden: bool) -> ServedSpeech {
    let content_type = content.headers.get("content-type").cloned();
    let cost = eden
        .then(|| reported_cost_from_headers(&content.headers.into_iter().collect()))
        .flatten();
    ServedSpeech {
        response_cost: cost,
        content_type,
        body: stream::once(ready(Ok::<Vec<u8>, HttpError>(content.body))).boxed(),
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
    }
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
