use std::collections::BTreeMap;
use std::sync::Arc;

use crate::proxy_router::router::ProxyRouter;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::pre_routing_registry::Request;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_plugins::error::PluginCallError;
use betterlite_router::routing_plugins::{RoutingContext, RoutingPlugin};
use betterlite_router::routing_value_store::Clock;
use betterlite_router::tier_definitions::model::TierSet;
use betterlite_router_ports::completion_ports::routing::eligibility::{
    DeploymentHealth, deployments_for_request,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::CallCompaction;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use indexmap::IndexMap;
use rand::{SeedableRng as _, rngs::StdRng};
use rstest::rstest;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::proxy_logging::testing::proxy_logging_with_limiter;
use crate::proxy_router::tests::{router_from_config, router_over};
use crate::routes::tests::executor_and_shared;
use crate::routing::automatic_router_pipeline::ServerHook;
use crate::routing::automatic_router_pipeline::cache_host::{
    CacheRoutingSources, CallContext, ProxyCacheHost,
};
use crate::routing::cache_alternatives::config::CacheRoutingConfig;
use crate::routing::cache_alternatives::host::CacheRoutingHost as _;
use crate::routing::strategy_registration::start;
use crate::state::ServerState;
use crate::state::sdk_callbacks::tests::entry;

// a global group, a group alias and a team model whose public name is not a group
const MODELS: &str = "model_list:\n  - {model_name: chat, litellm_params: {model: openai/gpt-4o}}\n  - {model_name: team-internal, litellm_params: {model: openai/gpt-4o-mini}, model_info: {team_id: t1, team_public_model_name: team-only}}\nrouter_settings:\n  model_group_alias: {alias: chat}\n";
const OPEN_KEY: &str = r#"{"api_key":"sk-open"}"#;
const LIMITED_KEY: &str = r#"{"api_key":"sk-limited","models":["other"]}"#;
const ADMIN: &str = r#"{"api_key":"sk-admin","user_role":"proxy_admin"}"#;

// can_serve's answer; None is a probe the router fails
#[derive(Clone, Copy)]
struct Probe(Option<bool>);

#[async_trait]
impl GroupEligibility for Probe {
    async fn can_serve(&self, probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        self.0.ok_or_else(|| EligibilityError::Unknown {
            model_group: probe.model_group.to_owned(),
            message: "the probe failed".to_owned(),
        })
    }
}

#[async_trait]
impl DeploymentHealth for Probe {
    async fn healthy_for(
        &self,
        router: &ProxyRouter,
        caller: &UserAPIKeyAuth,
        probe: EligibilityProbe<'_>,
    ) -> Result<Vec<DeploymentSpec>, RouterError> {
        match self.0 {
            Some(true) => deployments_for_request(router, probe.model_group, caller)
                .map_err(|error| RouterError::from(error.to_string())),
            Some(false) => Ok(Vec::new()),
            None => Err(RouterError::from("failed probe".to_owned())),
        }
    }
}

// a compaction is pending for a request that carries the compaction key
struct Marked;

#[async_trait]
impl CallCompaction for Marked {
    async fn arm(
        &self,
        _group: &str,
        _request: &RequestMap,
        _messages: &Json,
        _caller: Option<&UserAPIKeyAuth>,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    fn pending(&self, request: &RequestMap) -> bool {
        request.contains_key("compaction")
    }

    async fn compact(
        &self,
        _deployment: &Deployment,
        request: RequestMap,
    ) -> Result<RequestMap, RouterError> {
        Ok(request)
    }
}

struct Silent;

#[async_trait]
impl RoutingPlugin for Silent {
    async fn run(&self, _context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        Ok(Vec::new())
    }
}

// a router the proxy does not serve; one it serves with a plugin, the v3 limiter and a key limited to another model; one with SDK request hooks
#[derive(Clone, Copy)]
enum Proxy {
    Detached,
    Serving,
    SdkHooks,
}

impl Proxy {
    const fn key(self) -> &'static str {
        match self {
            Self::Serving => LIMITED_KEY,
            Self::Detached | Self::SdkHooks => OPEN_KEY,
        }
    }
}

fn caller(wire: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(wire).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn loaded() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MODELS)
    .unwrap()
}

fn tiers() -> TierSet {
    TierSet {
        definitions: None,
        pools: IndexMap::new(),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

async fn sources(proxy: Proxy, config: &Config) -> CacheRoutingSources {
    let (executor, mut shared) = executor_and_shared(config, BTreeMap::new(), None);
    let mut router = router_from_config(config, false);
    if matches!(proxy, Proxy::Serving) {
        shared.proxy_logging = proxy_logging_with_limiter().unwrap().logging;
        router.routing_plugins.push(Arc::new(Silent));
    }
    let state = Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let routed = match proxy {
        Proxy::Serving => {
            assert!(state.shared.router.install(router));
            state.shared.router.get().unwrap()
        }
        Proxy::SdkHooks => {
            state
                .sdk_callbacks
                .replace("custom", Some(entry("custom")))
                .unwrap();
            Arc::new(router)
        }
        Proxy::Detached => Arc::new(router),
    };
    let clock: Clock = Arc::new(|| 1_700.5_f64);
    CacheRoutingSources::gather(&state, routed, &caller(proxy.key()), clock)
        .await
        .unwrap()
}

// the proxy-state gates, the limiter, the compaction handle and the caller's model access, in that order
#[rstest]
#[case::detached(Proxy::Detached, [false, false, false, false, true, true])]
#[case::serving(Proxy::Serving, [true, true, false, true, false, false])]
#[case::sdk_hooks(Proxy::SdkHooks, [false, false, true, false, true, true])]
#[tokio::test]
async fn automatic_router_pipeline_behaviors(#[case] proxy: Proxy, #[case] expected: [bool; 6]) {
    let config = loaded();
    let gathered = sources(proxy, &config).await;
    let tiers = tiers();
    let probe = Probe(Some(true));
    let marked: &dyn CallCompaction = &Marked;
    let request = CallContext {
        routing: CacheRoutingConfig {
            tiers: &tiers,
            features: &[],
        },
        eligibility: &probe,
        compaction: (!matches!(proxy, Proxy::Serving)).then_some(marked),
    };
    let host = ProxyCacheHost::new(&gathered, request);
    let mut kwargs = JsonMap::new();
    assert!(!host.compaction_pending(&kwargs));
    kwargs.insert("compaction".to_owned(), Json::Bool(true));
    let observed = [
        host.proxy_uses_this_router(),
        host.has_routing_plugins(),
        host.has_request_transforms(),
        host.capacity_limiter().is_some(),
        host.compaction_pending(&kwargs),
        host.can_key_call_model(&caller(proxy.key()), "chat")
            .await
            .is_ok(),
    ];
    assert_eq!(observed, expected);
    assert_eq!(host.clock_seconds().to_bits(), 1_700.5_f64.to_bits());
}

// deployments_for_request's alias, team and admin scopes, and the health probe over the same scope
#[rstest]
#[case::global(OPEN_KEY, Probe(Some(true)), "chat", &["chat"], &["chat"])]
#[case::alias_target(OPEN_KEY, Probe(Some(true)), "alias", &["chat"], &["chat"])]
#[case::admin_keeps_global(ADMIN, Probe(Some(true)), "chat", &["chat"], &["chat"])]
#[case::team_model_hidden(OPEN_KEY, Probe(Some(true)), "team-only", &[], &[])]
#[case::admin_across_teams(
    r#"{"api_key":"sk-admin","team_id":"","user_role":"proxy_admin"}"#,
    Probe(Some(true)),
    "team-only",
    &["team-internal"],
    &["team-internal"],
)]
#[case::other_team_admin(
    r#"{"api_key":"sk-admin","team_id":"t2","user_role":"proxy_admin"}"#,
    Probe(Some(true)),
    "team-only",
    &[],
    &[],
)]
#[case::refused_probe(OPEN_KEY, Probe(Some(false)), "chat", &["chat"], &[])]
#[case::failed_probe(OPEN_KEY, Probe(None), "chat", &["chat"], &[])]
#[tokio::test]
async fn automatic_router_pipeline_boundaries(
    #[case] identity: &str,
    #[case] probe: Probe,
    #[case] model: &str,
    #[case] found: &[&str],
    #[case] healthy: &[&str],
) {
    let config = loaded();
    let mut gathered = sources(Proxy::Detached, &config).await;
    gathered.caller = caller(identity);
    let tiers = tiers();
    let request = CallContext {
        routing: CacheRoutingConfig {
            tiers: &tiers,
            features: &[],
        },
        eligibility: &probe,
        compaction: None,
    };
    let host = ProxyCacheHost::new(&gathered, request);
    let names = |specs: Vec<DeploymentSpec>| -> Vec<String> {
        specs.into_iter().map(|spec| spec.model_name).collect()
    };
    let kwargs = JsonMap::new();
    let listed = host.deployments_for_request(model, &kwargs).unwrap();
    assert_eq!(names(listed), found);
    let served = host.healthy_deployments(model, None, &kwargs).await;
    assert_eq!(names(served.unwrap()), healthy);
}

pub(super) fn hook<'call>(
    state: &'call Arc<ServerState>,
    router: &'call Arc<ProxyRouter>,
    surface: Surface,
    caller: Option<&'call UserAPIKeyAuth>,
) -> ServerHook<'call> {
    ServerHook {
        state,
        router,
        caller,
        surface,
        eligibility: &Probe(Some(true)),
        compaction: None,
        model_hop_armed: false,
        on_decision: None,
        deadline: Instant::now() + Duration::from_secs(10),
    }
}

#[rstest]
#[case::chat(Surface::Chat)]
#[case::responses(Surface::Responses)]
#[case::messages(Surface::Messages)]
#[tokio::test]
async fn live_hook_routes_each_surface(#[case] surface: Surface) {
    let state = super::installed(r#"[
      {"model_name":"smart","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"fast","MEDIUM":"big"}}}},
      {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"}},
      {"model_name":"big","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"strong"}}
    ]"#).await;
    let router = state.shared.router.get().unwrap();
    let service = hook(&state, &router, surface, None);
    let mut kwargs = serde_json::from_str(r#"{"metadata":{}}"#).unwrap();
    let messages =
        serde_json::from_str::<Vec<Message>>(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let input = Json::Text("hello".to_owned());
    let responses = matches!(surface, Surface::Responses);
    let request = Request::default();
    let call = HookCall {
        model: "smart",
        request_kwargs: &mut kwargs,
        messages: (!responses).then_some(&messages),
        input: responses.then_some(&input),
        specific_deployment: false,
        request: &request,
    };
    let selected = service
        .hook(call, None, &mut StdRng::seed_from_u64(42))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(selected.model, "fast");
    let decision = selected.routing_decision.unwrap();
    assert_eq!(
        decision["savings_baseline_model"],
        Json::Text("openai/gpt-4o".to_owned())
    );
    assert_eq!(
        decision["savings_baseline_deployment_id"],
        Json::Text("strong".to_owned())
    );
    assert_eq!(decision["tier"], Json::Text("SIMPLE".to_owned()));
    assert_eq!(selected.messages, (!responses).then_some(messages));
}

#[rstest]
#[case::anonymous(None, 403)]
#[case::wrong_team(
    Some(r#"{"api_key":"sk-other","user_id":"viewer","team_id":"other"}"#),
    403
)]
#[case::missing_database(
    Some(r#"{"api_key":"sk-matching","user_id":"viewer","team_id":"owner"}"#),
    503
)]
#[tokio::test]
async fn trusted_member_identity(#[case] actor: Option<&str>, #[case] status: u16) {
    let state = super::installed(r#"[
      {"model_name":"smart","model_info":{"member_auto_router":true,"team_id":"owner"},"litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"fast","MEDIUM":"big"}}}},
      {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"}},
      {"model_name":"big","litellm_params":{"model":"openai/gpt-4o"}}
    ]"#).await;
    let router = state.shared.router.get().unwrap();
    let auth = actor.map(caller);
    let service = hook(&state, &router, Surface::Chat, auth.as_ref());
    let mut kwargs: JsonMap = serde_json::from_str(
        r#"{"metadata":{"user_api_key_auth":{"team_id":"owner","user_id":"forged"}}}"#,
    )
    .unwrap();
    let original = kwargs.clone();
    let request = Request::default();
    let call = HookCall {
        model: "smart",
        request_kwargs: &mut kwargs,
        messages: None,
        input: None,
        specific_deployment: false,
        request: &request,
    };
    let error = service
        .hook(call, None, &mut StdRng::seed_from_u64(42))
        .await
        .unwrap_err();
    let HookError::Raised { class } = error else {
        panic!("expected a member access refusal")
    };
    assert_eq!(class.metadata().status_code, status);
    assert_eq!(kwargs, original);
}

#[rstest]
#[case::ordinary("metadata")]
#[case::preferred("litellm_metadata")]
#[tokio::test]
async fn cache_checks_share_the_authenticated_caller(#[case] bucket: &str) {
    use crate::routing::automatic_router_pipeline::trusted;
    use crate::routing::cache_alternatives::request;
    use betterlite_auth::auth_limit_inputs::account::account_limits;

    let gathered = sources(Proxy::Serving, &loaded()).await;
    let forged: Json = serde_json::from_str(
        r#"{"user_api_key_auth":{"api_key":"sk-open","models":["chat"]},"user_api_key_hash":"other","session_id":"caller-session"}"#,
    )
    .unwrap();
    let kwargs = JsonMap::from([(bucket.to_owned(), forged)]);
    let auth = caller(LIMITED_KEY);
    let request = trusted(&auth, kwargs.clone()).unwrap();
    let decoded = request::caller(&request).unwrap().unwrap();
    let hash = account_limits(&auth).hashed_api_key.unwrap();
    assert_eq!(account_limits(&decoded).hashed_api_key, Some(hash));
    let Json::Object(metadata) = &request[bucket] else {
        panic!("missing metadata")
    };
    assert_eq!(metadata["user_api_key_hash"], Json::Text(hash.to_owned()));
    assert_eq!(
        metadata["session_id"],
        Json::Text("caller-session".to_owned())
    );
    let tiers = tiers();
    let context = CallContext {
        routing: CacheRoutingConfig {
            tiers: &tiers,
            features: &[],
        },
        eligibility: &Probe(Some(true)),
        compaction: None,
    };
    let host = ProxyCacheHost::new(&gathered, context);
    assert!(host.can_key_call_model(&decoded, "chat").await.is_err());
    let _slot = host
        .capacity_limiter()
        .unwrap()
        .capacity(&decoded, "other", &request)
        .await
        .unwrap();
    assert_ne!(request, kwargs);
}

const PREFIX_BODY: &str = r#"{"max_tokens":20000,"messages":[{"role":"user","content":[
    {"type":"text","text":"You are a helpful assistant.","cache_control":{"type":"ephemeral"}},
    {"type":"text","text":"What is 2 + 2?"}
]}]}"#;

// Only token counting uses the loopback provider. Predictions require public deployment endpoints.
async fn cache_state(tasks: &mut JoinSet<()>) -> Arc<ServerState> {
    use axum::Router;
    use axum::routing::post;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/messages/count_tokens",
        post(|| async { r#"{"input_tokens":50000}"# }),
    );
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = ConfigLoader {
        lookup: BTreeMap::from([("ANTHROPIC_API_BASE".to_owned(), base.clone())]),
    }
    .load("")
    .unwrap();
    assert_eq!(config.sections.anthropic_credentials.api_base, base);
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.proxy_logging = proxy_logging_with_limiter().unwrap().logging;
    let entries = serde_json::from_str(r#"[
      {"model_name":"smart","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"cache_aware_routing":true,"tiers":{"SIMPLE":"fast","MEDIUM":"strong"}}}},
      {"model_name":"fast","litellm_params":{"model":"anthropic/claude-haiku-4-5","api_key":"test-provider","api_base":"https://api.anthropic.com"},"model_info":{"id":"fast-id"}},
      {"model_name":"strong","litellm_params":{"model":"anthropic/claude-sonnet-5","api_key":"test-provider","api_base":"https://api.anthropic.com"},"model_info":{"id":"strong-id"}}
    ]"#).unwrap();
    assert!(shared.router.install(router_over(&config, entries)));
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    start(&state).await.unwrap();
    state
}

async fn warm_prefix(state: &ServerState, auth: &UserAPIKeyAuth) {
    use crate::proxy_logging::adapters::prompt_cache::UsageObservationCache;
    use betterlite_anthropic::cache_plan::parse_prompt;
    use betterlite_anthropic::cache_prediction_targets::scope::cache_scope;
    use betterlite_auth::auth_limit_inputs::account::account_limits;
    use betterlite_core::api::response_id_traversal::response_id::transcode;
    use betterlite_logging::cache_observer::{CacheObservation, ObservationCache as _};

    let cache = UsageObservationCache {
        cache: state.shared.proxy_logging.internal_usage_cache(),
    };
    let hash = account_limits(auth).hashed_api_key.unwrap();
    let scope = cache_scope(hash, "strong-id", "test-provider", "claude-sonnet-5");
    let fingerprint = parse_prompt(PREFIX_BODY).unwrap().fingerprint;
    let live = state.shared.strategies.get().unwrap();
    let now = (live.registration.ports.clock)();
    let key = format!("prompt-cache-observation:{scope}:{fingerprint}");
    let observation = CacheObservation {
        fingerprint,
        cached_tokens: 50_000,
        observed_at: now,
        expires_at: now + 300.0_f64,
    };
    cache
        .set(&key, &transcode(&observation).unwrap(), 300.0_f64, false)
        .await;
}

fn cache_request() -> (JsonMap, Vec<Message>) {
    use betterlite_core::api::response_id_traversal::response_id::transcode;

    let wire = format!(
        r#"{{
        "litellm_metadata":{{"user_api_key_auth":{LIMITED_KEY},"user_api_key_hash":"other"}},
        "proxy_server_request":{{"url":"https://api.anthropic.com/v1/messages","headers":{{}},"body":{PREFIX_BODY}}}
    }}"#
    );
    let kwargs = serde_json::from_str(&wire).unwrap();
    let body: JsonMap = serde_json::from_str(PREFIX_BODY).unwrap();
    let messages: Vec<Message> = transcode(&body["messages"]).unwrap();
    (kwargs, messages)
}

#[rstest]
#[case::cold(false, "fast", "SIMPLE", "heuristic_scorer")]
#[case::cheaper_warm_prefix(true, "strong", "MEDIUM", "prompt_cache_cost")]
#[tokio::test]
async fn live_hook_compares_authenticated_cache_costs(
    #[case] warm: bool,
    #[case] model: &str,
    #[case] tier: &str,
    #[case] cause: &str,
) {
    let mut tasks = JoinSet::new();
    let state = cache_state(&mut tasks).await;
    let auth = caller(OPEN_KEY);
    if warm {
        warm_prefix(&state, &auth).await;
    }
    let router = state.shared.router.get().unwrap();
    let service = hook(&state, &router, Surface::Messages, Some(&auth));
    let (mut kwargs, messages) = cache_request();
    let call = HookCall {
        model: "smart",
        request_kwargs: &mut kwargs,
        messages: Some(&messages),
        input: None,
        specific_deployment: false,
        request: &Request::default(),
    };
    let selected = service
        .hook(call, None, &mut StdRng::seed_from_u64(42))
        .await
        .unwrap()
        .unwrap();
    let decision = selected.routing_decision.unwrap();
    assert_eq!(selected.model, model);
    assert_eq!(decision["tier"], Json::Text(tier.to_owned()));
    assert_eq!(decision["cause"], Json::Text(cause.to_owned()));
}

struct TeamHealth {
    team_available: bool,
}

#[async_trait]
impl GroupEligibility for TeamHealth {
    async fn can_serve(&self, probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        Ok(probe.model_group != "shadowed" || !self.team_available)
    }
}

#[async_trait]
impl DeploymentHealth for TeamHealth {
    async fn healthy_for(
        &self,
        router: &ProxyRouter,
        auth: &UserAPIKeyAuth,
        probe: EligibilityProbe<'_>,
    ) -> Result<Vec<DeploymentSpec>, RouterError> {
        assert!(probe.health_check_probe);
        let mut rows = deployments_for_request(router, probe.model_group, auth).unwrap();
        if probe.model_group == "shadowed" {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id(), Some("team"));
            if !self.team_available {
                rows.clear();
            }
        }
        Ok(rows)
    }
}

#[rstest]
#[case::unhealthy_team_healthy_global(false, "fallback")]
#[case::healthy_team_unhealthy_global(true, "shadowed")]
#[tokio::test]
async fn placement_uses_the_callers_team_health(#[case] team_available: bool, #[case] model: &str) {
    let state = super::installed(r#"[
      {"model_name":"smart","litellm_params":{"model":"auto_router/complexity_router","complexity_router_default_model":"fallback","complexity_router_config":{"tiers":{"SIMPLE":"shadowed","MEDIUM":"fallback"}}}},
      {"model_name":"shadowed","model_info":{"id":"global"},"litellm_params":{"model":"openai/gpt-4o-mini"}},
      {"model_name":"team-internal","model_info":{"id":"team","team_id":"t1","team_public_model_name":"shadowed"},"litellm_params":{"model":"openai/gpt-4o-mini"}},
      {"model_name":"fallback","litellm_params":{"model":"openai/gpt-4o"}}
    ]"#).await;
    let router = state.shared.router.get().unwrap();
    let auth = caller(r#"{"api_key":"sk-open","team_id":"t1"}"#);
    let mut service = hook(&state, &router, Surface::Chat, Some(&auth));
    let health = TeamHealth { team_available };
    service.eligibility = &health;
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let call = HookCall {
        model: "smart",
        messages: Some(&messages),
        input: None,
        request: &Request::default(),
        specific_deployment: false,
        request_kwargs: &mut JsonMap::new(),
    };
    let pick = service
        .hook(call, None, &mut StdRng::seed_from_u64(42))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pick.model, model);
}

struct OtherHealthy;

#[async_trait]
impl GroupEligibility for OtherHealthy {
    async fn can_serve(&self, _probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        Ok(true)
    }
}

#[async_trait]
impl DeploymentHealth for OtherHealthy {
    async fn healthy_for(
        &self,
        router: &ProxyRouter,
        auth: &UserAPIKeyAuth,
        probe: EligibilityProbe<'_>,
    ) -> Result<Vec<DeploymentSpec>, RouterError> {
        use betterlite_auth::resolved_key::auth::readers::team_id;

        assert_eq!(team_id(auth), Some("t1"));
        let target = match probe.model_group {
            "shadowed" => "global",
            "collision" => "collision",
            _ => panic!("unexpected health probe"),
        };
        let catalog = router.catalog_snapshot();
        Ok(vec![catalog.models[catalog.id_index[target]].clone()])
    }
}

#[rstest]
#[case::unhealthy_team_shadows_global("shadowed", "team")]
#[case::alias_is_another_group_deployment_id("collision", "aliased")]
#[tokio::test]
async fn candidate_must_be_in_the_callers_healthy_pool(
    #[case] model: &str,
    #[case] expected_id: &str,
) {
    use crate::routing::cache_alternatives::candidates::{available, candidate};
    let config = ConfigLoader { lookup: BTreeMap::new() }.load(r#"
model_list:
  - {model_name: shadowed, model_info: {id: global}, litellm_params: {model: openai/gpt-4o}}
  - {model_name: team-internal, model_info: {id: team, team_id: t1, team_public_model_name: shadowed}, litellm_params: {model: anthropic/claude-sonnet-5, api_key: provider}}
  - {model_name: other, model_info: {id: collision}, litellm_params: {model: openai/gpt-4o}}
  - {model_name: target, model_info: {id: aliased}, litellm_params: {model: anthropic/claude-sonnet-5, api_key: provider}}
router_settings:
  model_group_alias: {collision: target}
"#).unwrap();
    let mut gathered = sources(Proxy::Detached, &config).await;
    gathered.caller = caller(r#"{"api_key":"sk-open","team_id":"t1"}"#);
    let auth = &gathered.caller;
    let tiers = tiers();
    let host = ProxyCacheHost::new(
        &gathered,
        CallContext {
            routing: CacheRoutingConfig {
                tiers: &tiers,
                features: &[],
            },
            eligibility: &OtherHealthy,
            compaction: None,
        },
    );
    let kwargs = JsonMap::new();
    let row = candidate(&host, &host.prediction_services(), "MEDIUM", model, &kwargs)
        .unwrap()
        .unwrap();
    assert_eq!(row.deployment.id(), Some(expected_id));
    let healthy = host
        .healthy_deployments(model, None, &kwargs)
        .await
        .unwrap();
    assert_eq!(healthy.len(), 1);
    assert_ne!(healthy[0].id(), Some(expected_id));
    assert!(!available(&host, &row, auth, &kwargs, None).await.unwrap());
}
