use std::sync::Arc;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_compact_http::error::ConfigFailure;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create::deps::ResponsesCreateDeps;
use betterlite_core::api::responses_create_call::aresponses;
use betterlite_core::api::responses_create_call::deps::{AsyncCreateDeps, CreateExecution};
use betterlite_core::api::responses_create_http::service::CreateHooks;
use betterlite_core::api::responses_hook_policy::callbacks::CallbackLists;
use betterlite_core::api::responses_mcp_discovery::records::DiscoverySettings;
use betterlite_core::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use betterlite_core::api::responses_mcp_dispatch::gateway_ports::GatewayFollowUp;
use betterlite_core::api::responses_mcp_dispatch::interception::DispatchInterception;
use betterlite_core::api::responses_mcp_dispatch::records::DispatchSettings;
use betterlite_core::api::responses_mcp_selection::records::SelectionSettings;
use betterlite_core::api::responses_mcp_stream_round::log::NoLog;
use betterlite_core::api::responses_routes::configs::ResponsesConfigs;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_mcp::request_headers::client_headers::MCP_AUTH_HEADER;
use betterlite_provider::api::responses_provider_contract::records::normalize_responses_request;
use betterlite_sdk::mcp_loop::responses_ports::{ResponsesMcpPorts, TOOL_TIMEOUT};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::{DateTime, FixedOffset, Utc};
use rust_decimal::Decimal;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use super::bridge::Bridge;
use super::error::Failure;
use super::gateway::SessionGateway;
use super::search::SessionSearches;
use super::session::SessionState;

// The Python session configures no callback handlers, so the pre-call's records go nowhere.
struct SilentSink;

impl LogSink for SilentSink {
    fn emit(&self, _record: LogRecord) {}
}

type SessionDeps<'deps> = ResponsesCreateDeps<
    'deps,
    SessionGateway,
    ResponsesConfigs<'deps>,
    SessionGateway,
    SessionGateway,
    (),
>;

type SessionInterception<'deps> = DispatchInterception<
    SessionGateway,
    GatewayFollowUp<'deps, SessionGateway>,
    SessionSearches,
    ResponsesMcpPorts,
    ResponsesMcpPorts,
    ResponsesMcpPorts,
    ResponsesMcpPorts,
>;

// B932's aresponses over deps built for this call, with a fresh DispatchInterception every time.
#[cfg_attr(test, mutants::skip)]
pub(crate) async fn run(
    state: &Arc<SessionState>,
    call: &ResponsesCreateCall,
) -> Result<Created<()>, Failure> {
    // LiteLLM's SDK reads the session environment with no secret manager
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(state.environment.clone())),
    };
    let gateway = SessionGateway::new(state);
    let interception = interception(state, &gateway);
    let subscription = &state.subscription;
    let copilot_native = subscription.copilot_responses_supported(&call.model).await;
    let configs = ResponsesConfigs {
        secrets: &secrets,
        subscription,
        copilot_native,
        normalize: |data| {
            let params = transcode(&data).map_err(ConfigFailure::new)?;
            transcode(&normalize_responses_request(&params)).map_err(ConfigFailure::new)
        },
    };
    let bridge = Bridge {
        state: Arc::clone(state),
        api_base: call.api_base.as_deref(),
        api_key: call.api_key.as_ref(),
    };
    let deps = create_deps(state, &gateway, &configs, &interception, &bridge);
    let mut logging = state.logging(&call.model, "aresponses", call.stream)?;
    let env = environment(state, &SilentSink, logging.start_time);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let async_deps = AsyncCreateDeps {
        resolver: &gateway,
        lookup: &configs,
        prompts: None,
    };
    let execution = CreateExecution { deps: &deps };
    aresponses(&async_deps, &execution, call, (), &mut log)
        .await
        .map_err(Failure::from)
}

#[cfg_attr(test, mutants::skip)]
fn create_deps<'deps>(
    state: &'deps Arc<SessionState>,
    gateway: &'deps SessionGateway,
    configs: &'deps ResponsesConfigs<'deps>,
    interception: &'deps SessionInterception<'deps>,
    bridge: &'deps Bridge<'deps>,
) -> SessionDeps<'deps> {
    ResponsesCreateDeps {
        resolver: gateway,
        lookup: configs,
        configs,
        source: gateway,
        supplied: None,
        environment: &state.environment,
        prompts: None,
        file_mapping: None,
        hooks: CreateHooks {
            callbacks: CallbackLists {
                global: &[],
                dynamic: &[],
            },
            resolver: gateway,
            dispatcher: gateway,
            executor: gateway,
            logging: None,
        },
        interception,
        bridge,
        drop_params: state.drop_params,
        reasoning_auto_summary: state.reasoning_auto_summary,
    }
}

#[cfg_attr(test, mutants::skip)]
fn interception<'deps>(
    state: &Arc<SessionState>,
    follow: &'deps SessionGateway,
) -> SessionInterception<'deps> {
    let ports = state.mcp.clone();
    DispatchInterception {
        create: SessionGateway::new(state),
        search: Some((
            GatewayFollowUp { create: follow },
            SessionSearches {
                state: Arc::clone(state),
            },
        )),
        discovery: ResponsesMcpDiscovery::new(
            ports.clone(),
            ports.clone(),
            ports.clone(),
            DiscoverySettings {
                header_name: MCP_AUTH_HEADER.to_owned(),
                tags: SelectionSettings::default(),
            },
            ApiLimits::default(),
        ),
        toolsets: ports.clone(),
        executor: Arc::new(ports.executor()),
        provider: Arc::new(SessionGateway::new(state)),
        round_log: Arc::new(NoLog),
        ids: Arc::new(|| Uuid::new_v4().to_string()),
        clock: Arc::new(|| Decimal::from(Utc::now().timestamp())),
        limits: ApiLimits::default(),
        settings: DispatchSettings {
            client_side_auth_header_name: MCP_AUTH_HEADER.to_owned(),
        },
        proxy_logging: false,
        key_header_name: None,
        upstream_header_names: Vec::new(),
        timeout: TOOL_TIMEOUT,
    }
}

#[cfg_attr(test, mutants::skip)]
fn environment<'env>(
    state: &'env SessionState,
    sink: &'env SilentSink,
    now: DateTime<FixedOffset>,
) -> PrePostEnv<'env> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &state.redactor,
        log: sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now,
    }
}
