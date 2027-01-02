pub(crate) mod preview;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use rand::Rng;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::Section as _;
use betterlite_config::sections::cache_cost_routing::{Config, Raw};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_error::error::ErrorClass;
use betterlite_logging::datadog_llm_obs::values::mapping_field;
use betterlite_models::decisions::Json;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::complexity::{
    ComplexityCall, ComplexityPorts, ResolveItem, decide, placement,
};
use betterlite_router::cache_cost_routing::{
    CacheAwareChoice, CachedModelChooser, ChooseCached, PreRoutingResponse,
};
use betterlite_router::complexity_pipeline::turn::{PendingCompaction, Semantic};
use betterlite_router::complexity_pipeline::{Observations, PipelineError};
use betterlite_router::complexity_placement::TierPlacement;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use betterlite_router::complexity_placement_gates::vision::CatalogVision;
use betterlite_router::complexity_sessions::ports::SessionRequest;
use betterlite_router::context_placement::ContextPlacement;
use betterlite_router::context_placement::facts::CatalogModelInfo;
use betterlite_router::context_placement::request::OutOfBand;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::strategy_registration::complexity::ComplexityStrategy;
use betterlite_router_ports::completion_ports::routing::eligibility::verdict;
use betterlite_router_ports::proxy_router::pre_call_inputs::RouterTokenCounter;
use futures_util::FutureExt as _;

use super::cache_host::{CacheRoutingSources, CallContext, ProxyCacheHost};
use super::messages::ClassificationError;
use super::{
    Attempt, ServerHook, Surface, caller_request, failure, internal, messages, resources, trusted,
};
use crate::routing::cache_alternatives::CacheAlternatives;
use crate::routing::cache_alternatives::config::CacheRoutingConfig;
use crate::routing::cache_cost_routing::CacheCostRoutingService;
use crate::routing::semantic_router::caller_context;

#[async_trait]
impl GroupEligibility for ServerHook<'_> {
    async fn can_serve(&self, probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        let Some(caller) = self.caller else {
            return self.eligibility.can_serve(probe).await;
        };
        let group = probe.model_group;
        self.eligibility
            .healthy_for(self.router, caller, probe)
            .await
            .map(|pool| !pool.is_empty())
            .map_err(|error| verdict(group, &error))
    }
}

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
    let catalog = &shared.model_cost.load().catalog;
    let context = ContextPlacement {
        config: &strategy.context_window,
        deployments: &attempt.snapshot.catalog,
        model_info: &CatalogModelInfo { catalog },
        counter: &RouterTokenCounter {
            counter: Arc::clone(&service.state.chat_calls().map_err(internal)?.counter),
        },
    };
    let tier = call_placement(attempt, strategy, &context)?;
    let config = cache_settings(attempt, marker)?;
    let sources = cache_sources(attempt, strategy, config).await;
    let chooser = sources
        .as_ref()
        .map(|source| alternatives(service, strategy, source));
    let cache = chooser
        .as_ref()
        .map(|host| CacheCostRoutingService::new(&config, &tier.tiers.labels, &tier, host));
    let routing = cache.as_ref().map(CacheCostRoutingService::routing);
    let derived = resources::registered(attempt, strategy)?;
    let price = derived.baseline(attempt, strategy);
    let ports = ComplexityPorts {
        placement: &tier,
        vision: &CatalogVision { catalog },
        eligibility: service,
        pins: shared.cache.as_ref(),
        semantic: derived
            .keywords
            .as_ref()
            .map(|index| -> &dyn Semantic { index }),
        cache_cost: routing.as_ref(),
        savings_baseline: if attempt.preview.is_some() {
            None
        } else {
            price.await
        },
    };
    attempt.classify(call, strategy, &ports).await
}

fn call_placement<'call>(
    attempt: &'call Attempt<'_>,
    strategy: &'call ComplexityStrategy,
    context: &'call ContextPlacement<'call>,
) -> Result<TierPlacement<'call>, ErrorClass> {
    let Some(claims) = &attempt.live.claims else {
        return Err(internal("affinity cache unavailable"));
    };
    let mut tier = placement(strategy, context, claims);
    if let Some(draft) = attempt.preview
        && draft.default_model.is_none()
        && !draft.config.contains_key("default_model")
    {
        tier.default_model = None;
    }
    Ok(tier)
}

struct TrustedChooser<'call> {
    caller: &'call UserAPIKeyAuth,
    alternatives: CacheAlternatives<ProxyCacheHost<'call>>,
}

#[async_trait]
impl CachedModelChooser for TrustedChooser<'_> {
    async fn choose(&self, request: ChooseCached<'_>) -> Option<CacheAwareChoice> {
        let kwargs = trusted(self.caller, request.request_kwargs.clone()).ok()?;
        let authenticated = ChooseCached {
            request_kwargs: &kwargs,
            ..request
        };
        self.alternatives.choose(authenticated).await
    }
}

fn alternatives<'frame>(
    service: &ServerHook<'frame>,
    strategy: &'frame ComplexityStrategy,
    source: &'frame CacheRoutingSources,
) -> TrustedChooser<'frame> {
    let request = CallContext {
        routing: CacheRoutingConfig {
            tiers: &strategy.resolved.tiers,
            features: &[],
        },
        eligibility: service.eligibility,
        compaction: service.compaction,
    };
    let host = ProxyCacheHost::new(source, request);
    TrustedChooser {
        caller: &source.caller,
        alternatives: CacheAlternatives { host },
    }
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
    let configured = settings.deployments.into_iter().next().flatten();
    Ok(configured.unwrap_or_default())
}

impl<'call> Attempt<'call> {
    fn take_random(&self) -> Result<&'call mut (dyn Rng + Send), ErrorClass> {
        self.random
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| internal("placement draw already taken"))
    }

    fn observations(&self, kwargs: &JsonMap) -> Result<Observations<'_>, ErrorClass> {
        Ok(Observations {
            caller: caller_context(&caller_request(kwargs), self.privacy).map_err(internal)?,
            compaction: Some(self.service),
            translations: None,
            encrypted_task: None,
            deadline: Some(self.service.deadline),
        })
    }

    async fn classify(
        &self,
        call: HookCall<'_>,
        strategy: &ComplexityStrategy,
        ports: &ComplexityPorts<'_>,
    ) -> Result<Option<PreRoutingResponse>, ErrorClass> {
        let mut resolved = messages::resolve(self.service, &call).await?;
        if let Some(draft) = self.preview {
            preview::restore_calls(&mut resolved, draft)?;
        }
        let kwargs = &*call.request_kwargs;
        let observations = self.observations(kwargs)?;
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
            compaction_pending: self.service.pending(kwargs),
            out_of_band: OutOfBand {
                instructions: instructions.as_ref(),
                system: system.as_ref(),
                body_tools: body_tools.as_ref(),
                request_tools: tools.as_ref(),
            },
            request_kwargs: call.request_kwargs,
        };
        let resolve = |item: &Json| messages::item(self.service, item);
        let turn = ComplexityCall {
            request,
            observations,
            resolve_item: (self.service.surface == Surface::Responses)
                .then_some::<&ResolveItem<'_, ClassificationError>>(&resolve),
            random: self.take_random()?,
        };
        decide(strategy, ports, turn)
            .boxed()
            .await
            .map(|result| result.map(|decision| decision.response))
            .map_err(pipeline_error)
    }
}

fn pipeline_error(error: ClassificationError) -> ErrorClass {
    match error {
        ClassificationError::Pipeline(PipelineError::Gate(gate)) => {
            failure(gate.status_code(), gate.to_string())
        }
        ClassificationError::Pipeline(source) => internal(source),
        ClassificationError::Messages(_) | ClassificationError::Text(_) => {
            failure(400, error.to_string())
        }
    }
}
