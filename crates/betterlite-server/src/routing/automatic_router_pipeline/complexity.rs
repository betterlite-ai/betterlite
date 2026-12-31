use std::sync::Arc;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::cache_cost_routing::{Config, Raw};
use betterlite_config::sections::complexity_turn_overrides::KeywordMatching;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_error::error::ErrorClass;
use betterlite_logging::datadog_llm_obs::values::mapping_field;
use betterlite_models::decisions::Json;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::complexity::{
    ComplexityCall, ComplexityPorts, decide_placed,
};
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::complexity_pipeline::turn::{PendingCompaction, Semantic};
use betterlite_router::complexity_pipeline::{Observations, PipelineError};
use betterlite_router::complexity_placement::TierPlacement;
use betterlite_router::complexity_placement_gates::vision::CatalogVision;
use betterlite_router::complexity_scoring::decision::SavingsBaseline;
use betterlite_router::complexity_sessions::ports::SessionRequest;
use betterlite_router::complexity_turn_overrides::semantic::SemanticKeywordIndex;
use betterlite_router::context_placement::facts::CatalogModelInfo;
use betterlite_router::context_placement::request::OutOfBand;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::strategy_registration::complexity::ComplexityStrategy;
use betterlite_router_ports::proxy_router::pre_call_inputs::RouterTokenCounter;
use rand::{make_rng, rngs::StdRng};

use super::cache_host::{CacheRoutingSources, CallContext, ProxyCacheHost};
use super::{Attempt, ServerHook, baseline, failure, internal, messages};
use crate::routing::cache_alternatives::CacheAlternatives;
use crate::routing::cache_alternatives::config::CacheRoutingConfig;
use crate::routing::cache_cost_routing::CacheCostRoutingService;
use crate::routing::semantic_router::caller_context;

impl PendingCompaction for ServerHook<'_> {
    fn pending(&self, kwargs: &JsonMap) -> bool {
        self.compaction.is_some_and(|handle| handle.pending(kwargs))
    }
}

pub(super) async fn route(
    attempt: &Attempt<'_>,
    strategy: &ComplexityStrategy,
    marker: Option<&DeploymentSpec>,
    call: HookCall<'_>,
) -> Result<Option<PreRoutingResponse>, ErrorClass> {
    let service = attempt.service;
    let shared = &service.state.shared;
    let snapshot = shared.model_cost.load();
    let catalog = &snapshot.catalog;
    let calls = service.state.chat_calls().map_err(internal)?;
    let Some(claims) = &attempt.live.claims else {
        return Err(internal("affinity cache unavailable"));
    };
    let semantic = if strategy.turns.keyword_matching == KeywordMatching::Semantic {
        SemanticKeywordIndex::new(
            &strategy.turns,
            &strategy.resolved.tiers,
            Arc::clone(&attempt.live.registration.ports.embedder),
        )
        .inspect_err(|error| tracing::warn!(%error, "semantic keywords unavailable"))
        .ok()
    } else {
        None
    };
    let savings = baseline::resolve(attempt, strategy, marker).await;
    let ports = ComplexityPorts {
        deployments: &attempt.snapshot.catalog,
        model_info: &CatalogModelInfo { catalog },
        counter: &RouterTokenCounter {
            counter: Arc::clone(&calls.counter),
        },
        vision: &CatalogVision { catalog },
        eligibility: service.eligibility,
        claims,
        pins: shared.cache.as_ref(),
        semantic: semantic.as_ref().map(|index| -> &dyn Semantic { index }),
        cache_cost: None,
        savings_baseline: savings.as_ref().map(|value| SavingsBaseline {
            model: &value.model,
            deployment_id: value.deployment_id.as_deref(),
        }),
    };
    place(attempt, strategy, marker, call, ports).await
}

async fn place(
    attempt: &Attempt<'_>,
    strategy: &ComplexityStrategy,
    marker: Option<&DeploymentSpec>,
    call: HookCall<'_>,
    ports: ComplexityPorts<'_>,
) -> Result<Option<PreRoutingResponse>, ErrorClass> {
    let service = attempt.service;
    let config = cache_settings(attempt, marker)?;
    let sources = cache_sources(attempt, strategy, config).await;
    let tiers = &strategy.resolved.tiers;
    let request = CallContext {
        routing: CacheRoutingConfig {
            tiers,
            features: &[],
        },
        authority: call.request.authority,
        eligibility: service.eligibility,
        compaction: service.compaction,
    };
    let chooser = sources.as_ref().map(|source| CacheAlternatives {
        host: ProxyCacheHost::new(source, request),
    });
    let context = ports.context(strategy);
    let placement = ports.placement(strategy, &context);
    let cache = chooser
        .as_ref()
        .map(|host| CacheCostRoutingService::new(&config, &tiers.labels, &placement, host));
    let routing = cache.as_ref().map(CacheCostRoutingService::routing);
    let configured = ComplexityPorts {
        cache_cost: routing.as_ref(),
        ..ports
    };
    run(attempt, strategy, call, &configured, &placement).await
}

async fn cache_sources(
    attempt: &Attempt<'_>,
    strategy: &ComplexityStrategy,
    config: Config,
) -> Option<CacheRoutingSources> {
    let session = &strategy.sessions;
    if !config.enabled
        || strategy.adaptive.is_some()
        || session.plugins_configured.0
        || session.uses_tier_pin()
    {
        return None;
    }
    let service = attempt.service;
    CacheRoutingSources::gather(
        service.state,
        Arc::clone(service.router),
        service.caller?,
        Arc::clone(&attempt.live.registration.ports.clock),
    )
    .await
    .inspect_err(|error| tracing::warn!(%error, "cache comparison unavailable"))
    .ok()
}

fn cache_settings(
    attempt: &Attempt<'_>,
    marker: Option<&DeploymentSpec>,
) -> Result<Config, ErrorClass> {
    let Some(row) = marker else {
        return Ok(Config::default());
    };
    let document = JsonMap::from([(
        "model_list".to_owned(),
        Json::List(vec![Json::Object(row.to_json())]),
    )]);
    let raw: Raw = transcode(&document).map_err(internal)?;
    let settings = raw
        .convert(&attempt.service.state.shared.environment)
        .map_err(internal)?;
    Ok(settings
        .deployments
        .into_iter()
        .flatten()
        .next()
        .unwrap_or_default())
}

async fn run(
    attempt: &Attempt<'_>,
    strategy: &ComplexityStrategy,
    call: HookCall<'_>,
    ports: &ComplexityPorts<'_>,
    placement: &TierPlacement<'_>,
) -> Result<Option<PreRoutingResponse>, ErrorClass> {
    let resolved = messages::resolve(attempt.service, &call).await?;
    let kwargs = &*call.request_kwargs;
    let caller =
        caller_context(&messages::caller_request(kwargs), attempt.privacy).map_err(internal)?;
    let observations = Observations {
        caller,
        compaction: Some(attempt.service),
        ..Observations::default()
    };
    let body = mapping_field(kwargs, "proxy_server_request")
        .and_then(|proxy| mapping_field(proxy, "body"));
    let field = |key: &str| body.and_then(|payload| payload.get(key)).cloned();
    let (instructions, system, body_tools) =
        (field("instructions"), field("system"), field("tools"));
    let tools = kwargs.get("tools").cloned();

    let request = SessionRequest {
        model: call.model,
        messages: call.messages,
        resolved: Some(&resolved),
        input: call.input,
        specific_deployment: call.specific_deployment,
        compaction_pending: attempt.service.pending(kwargs),
        out_of_band: OutOfBand {
            instructions: instructions.as_ref(),
            system: system.as_ref(),
            body_tools: body_tools.as_ref(),
            request_tools: tools.as_ref(),
        },
        request_kwargs: call.request_kwargs,
    };
    let turn = ComplexityCall {
        request,
        observations: &observations,
        random: &mut make_rng::<StdRng>(),
    };
    let result = Box::pin(decide_placed(strategy, ports, turn, placement))
        .await
        .map_err(pipeline_error)?;
    Ok(result.map(|decision| decision.response))
}

fn pipeline_error(error: PipelineError) -> ErrorClass {
    if let PipelineError::Gate(ref gate) = error {
        return failure(gate.status_code(), gate.to_string());
    }
    internal(error)
}
