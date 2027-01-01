use std::collections::BTreeMap;
use std::mem;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use betterlite_a2a::client::A2A_TIMEOUT_ENV;
use betterlite_a2a::completion_bridge::EventSource;
use betterlite_a2a::send::deps::{BridgeDeps, NativeDeps};
use betterlite_a2a::watsonx_credentials::token_cache::BoundedTokenCache;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::agents::provider::a2a::LiteLLMSendMessageResponse;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::events::update_completion_start_time;
use betterlite_logging::logging_state::parked_stream::ParkedAssembled;
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use betterlite_tokenizer::count::Counter;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use opentelemetry::Context;
use secrecy::SecretString;
use tokio::time::Instant;
use uuid::Uuid;

use super::error::A2aStateError;
use super::setup::Setup;
use crate::app::agents::a2a_ports::agentcore::A2aAgentCore;
use crate::app::agents::a2a_ports::clock::A2aClock;
use crate::app::agents::a2a_ports::completion::A2aCompletion;
use crate::app::agents::a2a_ports::providers::A2aProviders;
use crate::app::agents::a2a_ports::transports::A2aHttp;
use crate::app::inference::completion_target::Client;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::state::ServerState;

const BEARER_TOKEN_NAME: &str = "AWS_BEARER_TOKEN_BEDROCK";
// get_async_httpx_client's timeout when neither the configuration nor REQUEST_TIMEOUT sets it
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
// LiteLLM's watsonx _token_cache is an unbounded module dict; this bounds it to one entry per configured agent and then some
const TOKEN_CACHE_SIZE: NonZeroUsize = NonZeroUsize::MIN.saturating_add(1023_usize);

// What asend_message and asend_message_streaming read from the process, built once at mount and shared by both ports
pub struct A2aRuntime {
    pub(super) http: ProxiedClient,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) tls: TlsPolicy,
    pub(super) counter: Arc<Counter>,
    pub(super) redactor: Arc<Redactor>,
    pub(super) providers: A2aProviders,
    pub(super) source: Sources,
    pub(super) success: SuccessExit,
}

#[derive(Clone, Copy)]
pub(super) struct Sources {
    pub(super) uuid: fn() -> Uuid,
    pub(super) wall: fn() -> DateTime<Utc>,
    pub(super) monotonic: fn() -> Instant,
}

impl EventSource for Sources {
    fn next_uuid(&mut self) -> Uuid {
        (self.uuid)()
    }

    fn now(&mut self) -> DateTime<Utc> {
        (self.wall)()
    }
}

type AgentBridge<'call> = BridgeDeps<'call, A2aCompletion, A2aProviders, Sources>;

impl A2aRuntime {
    pub(super) fn send_ports<'call, Trace>(
        &'call self,
        source: &'call mut Sources,
        trace_ids: &'call Trace,
    ) -> (NativeDeps<'call>, AgentBridge<'call>)
    where
        Trace: Fn() -> String + Sync,
    {
        let native = NativeDeps {
            http: &self.http,
            environment: &self.environment,
            tls: &self.tls,
            counter: &self.counter,
            trace_ids,
        };
        let bridge = BridgeDeps {
            completion: self.providers.completion.as_ref(),
            providers: &self.providers,
            source,
        };
        (native, bridge)
    }

    // The send route always defers until its post-call hook returns. Its own assembled slot keeps concurrent replies separate.
    pub(super) fn park_reply(
        &self,
        logging: &mut LoggingState,
        reply: &LiteLLMSendMessageResponse,
    ) {
        let response = match serde_json::to_value(reply).and_then(serde_json::from_value) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "the agent reply could not be logged");
                return;
            }
        };
        update_completion_start_time(logging, self.success.handler.clock.now());
        logging.parked.assembled = Some(ParkedAssembled {
            response,
            cache_hit: None,
        });
    }

    pub(super) fn log_reply(
        &self,
        logging: &mut LoggingState,
        response: Json,
    ) -> Result<(), LoggingStateError> {
        let reply = FullReply {
            result: SuccessResult::Typed(response),
            answered_at: logging
                .completion_start_time
                .unwrap_or_else(|| self.success.handler.clock.now()),
        };
        let state = self.take_logging(logging)?;
        self.success.log_full_reply(&state, reply);
        if let Some(setup) = Context::current().get::<Arc<Setup>>() {
            let _queued = setup.deferred.set(());
        }
        Ok(())
    }

    // Both A2A ports lend the log at the end of the call. The tracked callback needs to own it after the request returns.
    pub(super) fn take_logging(
        &self,
        logging: &mut LoggingState,
    ) -> Result<Arc<Mutex<LoggingState>>, LoggingStateError> {
        let init = LoggingInit {
            model: logging.model.clone(),
            call_type: logging.call_type.clone(),
            start_time: logging.start_time,
            litellm_call_id: logging.litellm_call_id.clone(),
            function_id: logging.function_id.clone(),
            litellm_trace_id: Some(logging.litellm_trace_id.clone()),
            messages: None,
            stream: logging.stream,
            kwargs: IndexMap::new(),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        };
        let setup = CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        };
        let replacement =
            LoggingState::new(init, setup, &self.redactor, String::new, || Duration::ZERO)?;
        Ok(Arc::new(Mutex::new(mem::replace(logging, replacement))))
    }
}

pub(crate) fn a2a_runtime(state: &Arc<ServerState>) -> Result<A2aRuntime, A2aStateError> {
    let shared = &state.shared;
    let calls = state.chat_calls().map_err(A2aStateError::Counter)?;
    let environment = &shared.environment;
    let tls = TlsPolicy::resolve(&state.config, environment, None).map_err(A2aStateError::Tls)?;
    let client = Client::from_server(state).map_err(A2aStateError::Completion)?;
    // B142's provider configs over the server's pool, AWS chain and the direct completion client
    let providers = A2aProviders {
        http: A2aHttp {
            client: shared.http.clone(),
        },
        agentcore: agentcore(state),
        completion: Arc::new(A2aCompletion {
            client: Arc::new(client),
        }),
        clock: A2aClock {
            started: Instant::now(),
        },
        tokens: Arc::new(BoundedTokenCache::new(TOKEN_CACHE_SIZE)),
    };
    Ok(A2aRuntime {
        http: shared.http.clone(),
        environment: environment
            .get_key_value(A2A_TIMEOUT_ENV)
            .map(|(name, value)| (name.clone(), value.clone()))
            .into_iter()
            .collect(),
        tls,
        counter: Arc::clone(&calls.counter),
        redactor: Arc::clone(&state.redactor),
        providers,
        source: Sources {
            uuid: Uuid::new_v4,
            wall: Utc::now,
            monotonic: Instant::now,
        },
        success: SuccessExit::for_server(state)
            .map_err(|source| A2aStateError::Logging(Box::new(source)))?,
    })
}

// AgentCore signs with the agent's api_key, else AWS_BEARER_TOKEN_BEDROCK, else the AWS chain
pub(in crate::app::agents) fn agentcore(state: &ServerState) -> A2aAgentCore {
    let shared = &state.shared;
    let configured_bearer = shared
        .environment
        .get(BEARER_TOKEN_NAME)
        .filter(|token| !token.is_empty())
        .map(|token| SecretString::from(token.clone()));
    let global = &state.config.sections.routing_timeouts.global;
    let environment = global.explicitly_set.then_some(global.seconds);
    let timeout = state
        .config
        .litellm_settings
        .request_timeout
        .or(environment)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .unwrap_or(DEFAULT_TIMEOUT);
    A2aAgentCore {
        client: shared.http.clone(),
        credentials: shared.aws_credentials.clone(),
        configured_bearer,
        regions: state.config.sections.bedrock_aws_endpoints.clone(),
        timeout,
        now: SystemTime::now,
    }
}
