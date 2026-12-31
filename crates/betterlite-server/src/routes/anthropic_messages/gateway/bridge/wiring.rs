use std::borrow::Borrow;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, Weak};

use crate::api::rerank_routes::direct::environment;
use crate::app::inference::router_completion::RouterSeam;
use crate::state::ServerState;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;
use betterlite_core::api::messages_native_stream::RelayLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_router::model_catalog_lookup::alias::{AliasMap, AliasTarget, from_config};
use betterlite_vertex::credential_sources::sdk::{
    CredentialClock, GoogleAuth, HttpPolicy, SystemClock,
};
use chrono::Utc;
use http::header::ACCEPT_ENCODING;
use http::{HeaderMap, HeaderValue};
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::super::host::GatewayHost;
use super::super::port::NativeRequest;
use super::super::port::stream::StreamServices;
use super::super::standins::SummaryTarget;
use super::super::{
    GatewayMessagesDispatch, GatewayParts, GatewayRouterMessages, GatewaySetupError, host, parts,
};
use super::logging::BridgeLogging;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::success_logging::SuccessExit;
use crate::server::ServerError;

pub(crate) type EncodedFactory = Arc<dyn Fn() -> Result<ProxiedClient, TlsError> + Send + Sync>;

// The route and the router own the server logging wiring. The skills advisor borrows a bare state for unlogged subcalls.
pub(crate) trait GatewayServer: Borrow<ServerState> + Sync {
    fn logging_server(&self) -> Option<&Arc<ServerState>>;

    // A supplied transport already owns its content decoding policy.
    fn encoded_factory(&self, _tls: TlsPolicy) -> Option<EncodedFactory> {
        None
    }
}

impl GatewayServer for Arc<ServerState> {
    fn logging_server(&self) -> Option<&Arc<ServerState>> {
        Some(self)
    }

    fn encoded_factory(&self, tls: TlsPolicy) -> Option<EncodedFactory> {
        let base = &self.executor.client;
        if base.network_mock {
            return None;
        }
        let policy = Arc::clone(&base.policy);
        let limits = base.limits;
        let tracker = base.tracker.clone();
        Some(Arc::new(move || {
            // Automatic decompression would erase the declared length before we can count DATA.
            let encodings = HeaderValue::from_static("gzip,deflate");
            let builder = apply_policy(base_builder(), &tls)?
                .no_gzip()
                .no_deflate()
                .default_headers(HeaderMap::from_iter([(ACCEPT_ENCODING, encodings)]));
            let mut client = ProxiedClient::build(builder, &policy, limits)?;
            client.tracker = tracker.clone();
            Ok(client)
        }))
    }
}

impl GatewayServer for ServerState {
    fn logging_server(&self) -> Option<&Arc<ServerState>> {
        None
    }
}

fn summary_target(
    group: &str,
    aliases: &AliasMap,
    executor: &ChatExecutor,
    rows: &Config,
) -> Option<SummaryTarget> {
    let target = aliases
        .get(group)
        .and_then(AliasTarget::resolved)
        .unwrap_or(group);
    let index = executor.deployments.iter().position(|deployment| {
        deployment.model_group == target || deployment.litellm_model == target
    })?;
    // chat_deployments preserves model_list order, but resolves and sanitizes the transport base.
    let entry = rows.model_list.get(index)?;
    Some(SummaryTarget {
        index,
        api_base: entry.litellm_params.api_base.clone(),
    })
}

// LiteLLM chooses HTTPX before negotiating a protocol with the provider.
fn transport(server: &dyn GatewayServer) -> Result<(bool, Option<EncodedFactory>), TlsPolicyError> {
    let state: &ServerState = server.borrow();
    let variables = environment(state);
    let tls = TlsPolicy::resolve(&state.config, &variables, None)?;
    let toggle = "DISABLE_AIOHTTP_TRANSPORT";
    // This projection keeps the global YAML switch separate from the environment that YAML can override.
    let disabled = state.config.sections.speech_call.disable_aiohttp_transport;
    let httpx = tls.http2
        || disabled
        || betterlite_env::flag(toggle, variables.get(toggle).map_or("", String::as_str))?
            .unwrap_or(false);
    let factory = if httpx {
        server.encoded_factory(tls)
    } else {
        None
    };
    Ok((httpx, factory))
}

impl GatewayParts {
    fn wire(mut self, server: &dyn GatewayServer, rows: &Config, clock: host::Clock) -> Self {
        self.polyfill = self.polyfill.and_then(|mut polyfill| {
            polyfill.aliases = from_config(&rows.sections.deployment_catalog.model_group_alias);
            polyfill.target = self
                .summary_model
                .as_deref()
                .and_then(|group| summary_target(group, &polyfill.aliases, &self.executor, rows));
            if let Some(state) = server.logging_server() {
                let success = SuccessExit::for_server(state)
                    .map_err(|error| GatewaySetupError::Success(Box::new(error)))?;
                let exit = FailureExit::for_server(state).map_err(|error| {
                    GatewaySetupError::Success(Box::new(ServerError::from(error)))
                })?;
                let failure = Arc::new(exit);
                let limits =
                    RelayLimits::from_settings(&state.config.sections.messages_native_stream);
                let (httpx, factory) = transport(server)?;
                polyfill.logging = Some(BridgeLogging {
                    clock,
                    streams: Arc::new(StreamServices {
                        failure: Arc::clone(&failure),
                        registry: Arc::default(),
                        limits,
                        httpx,
                        factory,
                        encoded: OnceCell::new(),
                        next_id: Uuid::new_v4,
                    }),
                    success,
                    failure,
                    loggers: state.callback_loggers.resolver(),
                    redactor: Arc::clone(&state.redactor),
                });
            }
            Ok(polyfill)
        });
        self
    }

    pub(super) fn bridge_logging(&self) -> Option<&BridgeLogging> {
        self.polyfill
            .as_ref()
            .ok()
            .and_then(|polyfill| polyfill.logging.as_ref())
    }

    pub(in super::super) fn native_request(
        &self,
        host: Arc<GatewayHost>,
        logging: Option<Arc<Mutex<LoggingState>>>,
        superseded: Arc<AtomicBool>,
    ) -> NativeRequest {
        let streams = self
            .bridge_logging()
            .map(|wiring| Arc::clone(&wiring.streams));
        NativeRequest {
            host,
            logging,
            shared: Weak::clone(&self.shared),
            superseded,
            streams,
        }
    }
}

impl GatewayMessagesDispatch {
    pub(crate) fn new(
        server: &dyn GatewayServer,
        interceptors: Arc<[Arc<dyn MessagesInterceptor>]>,
        clock: host::Clock,
    ) -> Self {
        let state: &ServerState = server.borrow();
        let google = GoogleAuth {
            client: state.executor.client.clone(),
            policy: HttpPolicy::default(),
        };
        let vertex_clock: Arc<dyn CredentialClock> = Arc::new(SystemClock);
        Self::new_with_vertex_auth(server, interceptors, clock, google, vertex_clock)
    }

    pub(crate) fn new_with_vertex_auth(
        server: &dyn GatewayServer,
        interceptors: Arc<[Arc<dyn MessagesInterceptor>]>,
        clock: host::Clock,
        vertex_google: GoogleAuth,
        vertex_credential_clock: Arc<dyn CredentialClock>,
    ) -> Self {
        let state: &ServerState = server.borrow();
        let rows = parts::GatewayRows {
            config: &state.config,
            executor: Arc::clone(&state.executor),
            calls: state.chat_calls(),
        };
        let built = parts::gateway_parts(
            state,
            rows,
            Arc::clone(&clock),
            vertex_google,
            vertex_credential_clock,
        );
        Self {
            parts: Arc::new(built.wire(server, &state.config, clock)),
            interceptors,
            callbacks: state.sdk_callbacks.clone(),
            logging: Arc::clone(&state.shared.proxy_logging),
        }
    }
}

impl GatewayRouterMessages {
    // the seam's rows and ChatCalls, so a user_config row never resolves to a config.yaml deployment or its key
    pub(crate) fn new(
        server: &dyn GatewayServer,
        seam: &RouterSeam<'_>,
    ) -> Result<Self, Arc<GatewaySetupError>> {
        let state: &ServerState = server.borrow();
        let clock: host::Clock = Arc::new(|| Utc::now().fixed_offset());
        let google = GoogleAuth {
            client: state.executor.client.clone(),
            policy: HttpPolicy::default(),
        };
        let rows = parts::GatewayRows {
            config: seam.config,
            executor: Arc::clone(&seam.calls.executor),
            calls: Ok(Arc::clone(&seam.calls)),
        };
        let built = parts::gateway_parts(
            state,
            rows,
            Arc::clone(&clock),
            google,
            Arc::new(SystemClock),
        );
        let parts = Arc::new(built.wire(server, seam.config, clock));
        let host = parts.host.clone()?;
        Ok(Self { parts, host })
    }
}
