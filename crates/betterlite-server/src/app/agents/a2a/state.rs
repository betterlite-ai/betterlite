use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_a2a::watsonx_credentials::token_cache::BoundedTokenCache;
use betterlite_config::tls::{Verification, VerifySetting};
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_base::keepalive_interval::coerce_keepalive_interval;
use betterlite_server_mcp::agent_endpoints::a2a_routes::stream_hooks::FramedMessages;
use betterlite_server_mcp::agent_endpoints::a2a_routes::{A2aRouteState, A2aServices};
use secrecy::SecretString;
use tokio::time::Instant;

use super::error::A2aStateError;
use super::hooks::A2aLogging;
use super::lookup::A2aAccess;
use super::runtime::a2a_runtime;
use super::send::A2aSend;
use super::setup::{Backend, PushPolicy, SetupDeadline};
use super::stream::A2aUpstream;
use crate::app::agents::a2a_backend_auth::databricks::DatabricksAppAuth;
use crate::app::agents::a2a_backend_auth::entra::EntraHopAuth;
use crate::app::agents::a2a_ports::agentcore::A2aAgentCore;
use crate::app::agents::a2a_ports::clock::A2aClock;
use crate::app::agents::a2a_ports::completion::A2aCompletion;
use crate::app::agents::a2a_ports::providers::A2aProviders;
use crate::app::agents::a2a_ports::transports::A2aHttp;
use crate::app::inference::completion_target::Client;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::shared_stream_ports::{PerStreamHooks, route_stream_generator};
use crate::state::ServerState;

const BEARER_TOKEN_NAME: &str = "AWS_BEARER_TOKEN_BEDROCK";
// get_async_httpx_client's timeout when neither litellm_settings.request_timeout nor REQUEST_TIMEOUT is set
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
// LiteLLM's watsonx _token_cache is an unbounded module dict; this bounds it to one entry per configured agent and then some
const TOKEN_CACHE_SIZE: NonZeroUsize = NonZeroUsize::MIN.saturating_add(1023_usize);

// the collaborators B8589's handlers take by type: B4814's stream, B141's backend auth and B8632's hooks made per stream
pub(crate) struct ServerA2a;

impl A2aServices for ServerA2a {
    type Upstream = FramedMessages<A2aUpstream>;
    type App = Backend<DatabricksAppAuth>;
    type Hop = Backend<EntraHopAuth>;
    type Hooks = PerStreamHooks;
}

// LiteLLM's module globals for the A2A routes, read once when the routes mount
pub(crate) fn route_state(
    state: &Arc<ServerState>,
) -> Result<A2aRouteState<ServerA2a>, A2aStateError> {
    let shared = &state.shared;
    let services = &state.jwt_team_authorization.agents;
    let runtime = Arc::new(a2a_runtime(state)?);
    let access = Arc::clone(&services.access);
    let logging = Arc::clone(&shared.proxy_logging);
    let proxy = Arc::new(A2aLogging { logging });
    let (app, hop) = backend_auth(state)?;
    let generator = route_stream_generator(state, &runtime.counter);
    let push_urls = push_urls(state);
    let proxy_base_url = state.config.sections.proxy_base_url.proxy_base_url.clone();
    Ok(A2aRouteState {
        agents: Arc::new(services.access_groups.clone()),
        access: Arc::new(A2aAccess { access }),
        pre_call: Arc::new(SetupDeadline {
            step: pre_call_step(state),
        }),
        send: Arc::new(A2aSend {
            runtime: Arc::clone(&runtime),
        }),
        client: shared.http.clone(),
        upstream: FramedMessages {
            source: A2aUpstream { runtime },
            redactor: Arc::clone(&state.redactor),
        },
        app_auth: Backend(app),
        hop_auth: Backend(hop),
        custom_urls: CustomUrls { proxy_base_url },
        success: Arc::<A2aLogging>::clone(&proxy),
        failure: proxy,
        generator: Arc::new(generator),
        push_urls,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        keepalive_seconds: keepalive_seconds(state),
    })
}

fn keepalive_seconds(state: &ServerState) -> Option<f64> {
    let settings = &state.config.sections.assistant_keepalive;
    // ast-grep-ignore: no-long-names - LiteLLM's configuration key
    let keepalive = &settings.sse_keepalive_ping_interval_seconds;
    coerce_keepalive_interval(keepalive.as_ref()).map(|interval| interval.as_secs_f64())
}

// B141's adapters: the Databricks app OAuth token cache is the process's one, shared by every A2A call
fn backend_auth(
    state: &Arc<ServerState>,
) -> Result<(DatabricksAppAuth, EntraHopAuth), A2aStateError> {
    let shared = &state.shared;
    let app_auth = DatabricksAppAuth::new(shared.http.clone(), shared.live_secrets.clone())
        .map_err(A2aStateError::BackendAuth)?;
    let hop_auth = EntraHopAuth {
        server: Arc::clone(state),
    };
    Ok((app_auth, hop_auth))
}

// _validate_push_notification_url's validate_url, which pins HTTPS by the module flag even when SSL_VERIFY overrides the transport
fn push_urls(state: &ServerState) -> UrlValidator<SystemResolver> {
    let verification = match &state.config.litellm_settings.ssl_verify {
        Some(VerifySetting::Bool(false)) => Verification::Disabled,
        None | Some(VerifySetting::Bool(true) | VerifySetting::Path(_)) => Verification::Enabled,
    };
    let policy = &state.config.sections.user_url_policy;
    let hosts = policy.user_url_allowed_hosts.clone();
    UrlValidator::live(SystemResolver, Arc::new(PushPolicy(hosts)), &verification)
}

// B142's provider configs over the server's pool, AWS chain and the direct completion client, built once at mount
pub(crate) fn a2a_providers(state: &ServerState) -> Result<A2aProviders, A2aStateError> {
    let client = Client::from_server(state).map_err(A2aStateError::Completion)?;
    Ok(A2aProviders {
        http: A2aHttp {
            client: state.shared.http.clone(),
        },
        agentcore: agentcore(state),
        completion: Arc::new(A2aCompletion {
            client: Arc::new(client),
        }),
        clock: A2aClock {
            started: Instant::now(),
        },
        tokens: Arc::new(BoundedTokenCache::new(TOKEN_CACHE_SIZE)),
    })
}

// AgentCore signs with the agent's api_key, else AWS_BEARER_TOKEN_BEDROCK, else the AWS chain
fn agentcore(state: &ServerState) -> A2aAgentCore {
    let shared = &state.shared;
    let configured_bearer = shared
        .environment
        .get(BEARER_TOKEN_NAME)
        .filter(|token| !token.is_empty())
        .map(|token| SecretString::from(token.clone()));
    // litellm.request_timeout: the configured value, else REQUEST_TIMEOUT from the environment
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
