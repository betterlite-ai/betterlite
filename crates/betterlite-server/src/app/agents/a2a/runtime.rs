use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_a2a::client::A2A_TIMEOUT_ENV;
use betterlite_a2a::completion_bridge::EventSource;
use betterlite_a2a::send::deps::{BridgeDeps, NativeDeps};
use betterlite_config::tls::TlsPolicy;
use betterlite_http::proxy::ProxiedClient;
use betterlite_redact::secret::Redactor;
use betterlite_tokenizer::count::Counter;
use chrono::{DateTime, Utc};
use tokio::time::Instant;
use uuid::Uuid;

use super::error::A2aStateError;
use super::state::a2a_providers;
use crate::app::agents::a2a_ports::completion::A2aCompletion;
use crate::app::agents::a2a_ports::providers::A2aProviders;
use crate::app::inference::success_logging::SuccessExit;
use crate::state::ServerState;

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
}

pub(crate) fn a2a_runtime(state: &Arc<ServerState>) -> Result<A2aRuntime, A2aStateError> {
    let shared = &state.shared;
    let calls = state.chat_calls().map_err(A2aStateError::Counter)?;
    let environment = &shared.environment;
    let tls = TlsPolicy::resolve(&state.config, environment, None).map_err(A2aStateError::Tls)?;
    let providers = a2a_providers(state)?;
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
