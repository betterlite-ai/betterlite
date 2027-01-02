mod answer;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::proxy::bypass::resolve_httpx;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::runway::tasks::poll::TaskTransport;
use betterlite_core::api::runway::video_lifecycle::artifact::ArtifactTransport;
use betterlite_core::api::speech_call::call::SpeechCall;
use betterlite_core::api::speech_call::service::SpeechDispatch;
use betterlite_core::api::speech_call_plan::AsyncSpeech;
use betterlite_core::api::speech_providers::SpeechInvocation;
use betterlite_core::api::speech_providers::config_source::SpeechProviderConfigs;
use betterlite_core::api::speech_providers::operations::{ProviderSpeechOperations, SpeechClients};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_provider::provider::Provider;
use betterlite_router::routing_timeouts::seconds::Seconds;
use tokio::sync::Mutex;

use self::answer::{failure, served};
use super::super::calls::{
    AudioFailure, ServedSpeech, SpeechCallInput, SpeechRoute, generic_failure,
};
use super::gemini::GeminiCompletions;
use super::provider_error::{client_failure, provider_failure};
use super::support::{Routing, build_client, speech_log, task_client};
use super::{ProviderCall, openai};
use crate::server::chat_setup::custom_providers;
use crate::state::ServerState;

pub(super) async fn speech<Context>(
    state: &ServerState,
    mut call: SpeechCallInput<'_>,
    deployment: &ChatDeployment,
    provider: &ProviderCall<'_, Context>,
    route: &SpeechRoute<'_>,
) -> Result<ServedSpeech, AudioFailure>
where
    Context: Sync,
{
    let routing = Routing::new(state);
    let snapshot = state.shared.model_cost.load();
    let names = custom_providers(&state.config);
    let mut context = routing.context(&snapshot.catalog);
    context.custom_providers = &names;
    let (env, target) = (context.environment, route.submission);
    let (timeout, versions) = call.prepare_submission(state, deployment, provider.index, target)?;
    let submission = Submission::resolve(state, provider.index, env, timeout)?;
    let request = request(call, &deployment.litellm_model, route, timeout.0)?;
    let selected = target.map(|_| deployment.model_id.as_str());
    let shared = submission.shared_client(state, selected).await?;
    let (tasks, shared_poll) = submission
        .task_clients(state, env, versions.is_some(), route.poll_base)
        .await?;
    let clients = SpeechClients {
        shared: &shared,
        tasks: &tasks,
        shared_poll,
        deployment: selected,
        httpx: submission.httpx,
        runway_versions: versions.as_deref().unwrap_or_default(),
        fresh: || async { submission.connect(state).await.ok() },
    };
    let override_slug = request.custom_llm_provider.as_deref();
    let eden = override_slug.unwrap_or_else(|| Provider::slug(deployment)) == "edenai";
    let wire = openai::Observed(&clients, &provider.headers, StdMutex::default());
    let completions = GeminiCompletions {
        server: state,
        deployment,
        headers: &provider.headers,
        completion: &provider.completion,
    };
    let leg = Leg {
        submission: target,
        logging: provider.logging,
    };
    let audio = invoke(&completions, leg, request, &context, &wire).await?;
    Ok(served(audio, deployment, eden))
}

struct Leg<'call> {
    submission: Option<&'call str>,
    logging: &'call StdMutex<LoggingState>,
}

async fn invoke<T>(
    completions: &GeminiCompletions<'_>,
    leg: Leg<'_>,
    request: SpeechCall,
    context: &ResolutionContext<'_>,
    transport: &T,
) -> Result<BinaryContent, AudioFailure>
where
    T: SpeechTransport + TaskTransport + ArtifactTransport,
{
    let state = completions.server;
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
        completions,
        configs: &SpeechProviderConfigs::default(),
        operations: &operations,
    };
    let redactor = &state.executor.redactor;
    let mut lent = speech_log(redactor, leg.logging)?;
    let answered = if leg.submission.is_none() {
        let response = dispatch.speech(&request, &mut lent, redactor).await;
        response.map_err(failure)
    } else {
        let service = AsyncSpeech {
            invoker: &SpeechInvocation(&dispatch),
            resolution: context,
        };
        // the async service locks its own context around the provider call, so that context holds only the lent state
        let context_state = Mutex::new(lent);
        let result = service.aspeech(request, &context_state).await;
        lent = context_state.into_inner();
        answer::submitted(result.map_err(|error| provider_failure(&error, redactor))).await
    };
    *leg.logging.lock().unwrap_or_else(PoisonError::into_inner) = lent;
    answered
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
        metadata: call.metadata,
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

type PollClient<'base> = (&'base str, ProxiedClient);

struct Submission {
    tls: TlsPolicy,
    limits: TransportLimits,
    policy: Arc<ProxyPolicy>,
    httpx: bool,
}

impl Submission {
    async fn task_clients<'base>(
        &self,
        state: &ServerState,
        env: &BTreeMap<String, String>,
        versioned: bool,
        base: Option<&'base str>,
    ) -> Result<(ProxiedClient, Option<PollClient<'base>>), AudioFailure> {
        let tasks = if versioned {
            task_client(state, env, None).await?
        } else {
            state.shared.client.clone()
        };
        let poll = match base {
            Some(url) => Some((url, task_client(state, env, Some(&self.tls)).await?)),
            None => None,
        };
        Ok((tasks, poll))
    }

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

    async fn connect(&self, state: &ServerState) -> Result<ProxiedClient, AudioFailure> {
        build_client(
            state,
            self.tls.clone(),
            self.limits,
            Arc::clone(&self.policy),
        )
        .await
    }

    async fn shared_client(
        &self,
        state: &ServerState,
        selected: Option<&str>,
    ) -> Result<ProxiedClient, AudioFailure> {
        let shared = &state.shared.client;
        let Some(id) = selected.filter(|_| !shared.network_mock) else {
            return Ok(shared.clone());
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
            return Ok(client.clone());
        }
        self.connect(state).await
    }
}
