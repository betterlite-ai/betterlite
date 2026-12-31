use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::cache_aware_routing::services::PredictionServices;
use betterlite_anthropic::count_tokens::handler::AnthropicCountTokensHandler;
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::cost::prompt_cache_scenarios::PriceEnvironment;
use betterlite_core::cost::prompt_cache_scenarios::prompt_cache_prediction::{
    LoggerTransforms, has_request_transforms,
};
use betterlite_core::cost::prompt_cache_scenarios::service::{
    CatalogCacheCostService, PromptCacheMinimum,
};
use betterlite_core::message_utilities::prompt_cache_checks::PromptCacheSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogSnapshot;
use betterlite_prompts::message_content::Message;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityProbe, GroupEligibility,
};
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::scope::{across_teams, all_deployments};
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_value_store::Clock;
use betterlite_sdk::router_completion::ports::CallCompaction;

use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::auth::entity_model_access::EntityModelRule;
use crate::cost_service::CostService;
use crate::proxy_logging::adapters::prompt_cache::UsageObservationCache;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::proxy_router::router::ProxyRouter;
use crate::routing::automatic_router_pipeline::error::CacheHostError;
use crate::routing::cache_alternatives::config::CacheRoutingConfig;
use crate::routing::cache_alternatives::host::{CacheRoutingHost, CapacityLimiter};
use crate::state::ServerState;
use crate::state::entity_model_access::content::production_rule;
use crate::state::sdk_callbacks::Slot as SdkCallbacks;
use crate::virtual_key_auth::ports::Clock as BillingClock;

pub(crate) trait RequestTransforms {
    fn request_transforms(&self, sdk: &SdkCallbacks) -> Vec<LoggerTransforms<'static>>;
}

// _choose_cached_model's proxy reads, taken once per call before the comparison starts
pub struct CacheRoutingSources {
    shared_router: bool,
    request_transforms: bool,
    snapshot: Arc<CatalogSnapshot>,
    cost: Arc<CostService<ProviderFormulas>>,
    minimum: PromptCacheSettings,
    settings: AnthropicSettings,
    cache: UsageObservationCache,
    counter: AnthropicCountTokensHandler<ProxiedClient>,
    limiter: Option<Arc<RateLimitPreCallHook>>,
    rule: Arc<EntityModelRule>,
    caller: UserAPIKeyAuth,
    max_recurse_depth: i64,
    billing: BillingClock,
    clock: Clock,
    router: Arc<ProxyRouter>,
}

impl CacheRoutingSources {
    // the router the hook runs on, the internal usage cache, the v3 limiter, the caller's access rule and the routing clock
    pub async fn gather(
        state: &Arc<ServerState>,
        router: Arc<ProxyRouter>,
        caller: &UserAPIKeyAuth,
        clock: Clock,
    ) -> Result<Self, CacheHostError> {
        let (shared, sections) = (&state.shared, &state.config.sections);
        let logging = &shared.proxy_logging;
        let _published = callbacks(logging).await;
        let Ok(cost) = &state.cost_service.service else {
            return Err(CacheHostError::Pricing);
        };
        let catalog = ConfigCatalog {
            router: Arc::clone(&router),
        };
        let rule = production_rule(state, caller, &state.auth_key_lookup.tasks, Some(&catalog))
            .map_err(CacheHostError::Access)?;
        let transforms = logging.request_transforms(&state.sdk_callbacks);
        Ok(Self {
            shared_router: shared
                .router
                .get()
                .is_some_and(|serving| Arc::ptr_eq(&serving, &router)),
            request_transforms: has_request_transforms(&transforms),
            snapshot: cost.lookup.model_cost.load(),
            cost: Arc::clone(cost),
            minimum: PromptCacheSettings {
                minimum_token_override: sections.gemini_cache_create.minimum_token_override,
            },
            settings: AnthropicSettings::from(&sections.anthropic_credentials),
            cache: UsageObservationCache {
                cache: logging.internal_usage_cache(),
            },
            counter: AnthropicCountTokensHandler {
                transport: shared.client.clone(),
                request_timeout: shared.client.limits.read_timeout,
                beta_version: sections.anthropic_count_tokens.beta_version.clone(),
            },
            limiter: logging.limiter.get().map(|set| Arc::clone(&set.limiter)),
            rule,
            caller: caller.clone(),
            max_recurse_depth: state.auth_model_patterns.max_recurse_depth,
            billing: Arc::clone(&state.virtual_key_auth.clock),
            clock,
            router,
        })
    }
}

// the request context the hook holds: the complexity router's tiers, the caller's team scope, the router's health probe and the routed call's compaction handle
#[derive(Clone, Copy)]
pub struct CallContext<'call> {
    pub routing: CacheRoutingConfig<'call>,
    pub authority: Authority<'call>,
    pub eligibility: &'call dyn GroupEligibility,
    pub compaction: Option<&'call dyn CallCompaction>,
}

// the production CacheRoutingHost: CacheAlternatives { host } is the chooser B337's CacheCostRoutingService takes
pub struct ProxyCacheHost<'frame> {
    sources: &'frame CacheRoutingSources,
    resolution: ResolutionContext<'frame>,
    cost: CatalogCacheCostService<'frame>,
    minimum: PromptCacheMinimum<'frame>,
    request: CallContext<'frame>,
}

impl<'frame> ProxyCacheHost<'frame> {
    #[must_use]
    pub fn new(sources: &'frame CacheRoutingSources, request: CallContext<'frame>) -> Self {
        Self {
            sources,
            resolution: sources.cost.lookup.resolution(&sources.snapshot),
            cost: CatalogCacheCostService {
                environment: PriceEnvironment {
                    lookup: &sources.cost.lookup,
                    database: &sources.cost.database,
                },
            },
            minimum: PromptCacheMinimum {
                settings: sources.minimum,
                catalog: &sources.snapshot.catalog,
            },
            request,
        }
    }
}

#[async_trait]
impl CacheRoutingHost for ProxyCacheHost<'_> {
    type Transport = ProxiedClient;

    fn routing_config(&self) -> CacheRoutingConfig<'_> {
        self.request.routing
    }

    fn prediction_services(&self) -> PredictionServices<'_> {
        PredictionServices {
            settings: &self.sources.settings,
            resolution: &self.resolution,
            cache: &self.sources.cache,
            cost: &self.cost,
            minimum: &self.minimum,
            billing_time: self.sources.billing.now(),
        }
    }

    fn price_lookup(&self) -> &dyn PriceLookup {
        &self.sources.cost.lookup
    }

    fn count_tokens_handler(&self) -> &AnthropicCountTokensHandler<ProxiedClient> {
        &self.sources.counter
    }

    fn capacity_limiter(&self) -> Option<&dyn CapacityLimiter> {
        let limiter = self.sources.limiter.as_deref()?;
        Some(limiter)
    }

    fn clock_seconds(&self) -> f64 {
        (self.sources.clock)()
    }

    fn proxy_uses_this_router(&self) -> bool {
        self.sources.shared_router
    }

    fn has_routing_plugins(&self) -> bool {
        !self.sources.router.routing_plugins.is_empty()
    }

    fn has_request_transforms(&self) -> bool {
        self.sources.request_transforms
    }

    fn compaction_pending(&self, request_kwargs: &JsonMap) -> bool {
        self.request
            .compaction
            .is_some_and(|handle| handle.pending(request_kwargs))
    }

    // Router.deployments_for_request: the alias target, team-first then global, then across teams for an admin
    fn deployments_for_request(
        &self,
        model: &str,
        _request_kwargs: &JsonMap,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        let catalog = self.sources.router.catalog_snapshot();
        let indexes = self.sources.router.indexes_snapshot();
        let target = indexes.aliases.get(model).and_then(AliasTarget::resolved);
        let name = target.unwrap_or(model);
        let authority = self.request.authority;
        let team_id = authority.team_id.filter(|team| !team.is_empty());
        let found = all_deployments(&catalog, name, team_id);
        if !found.is_empty() || team_id.is_some() || !authority.proxy_admin {
            return Ok(found);
        }
        across_teams(&catalog, name)
    }

    // async_get_healthy_deployments for a single-deployment candidate: the group's deployments when the router can serve it
    async fn healthy_deployments(
        &self,
        model: &str,
        messages: Option<&[Message]>,
        request_kwargs: &JsonMap,
    ) -> Result<Vec<DeploymentSpec>, RoutingError> {
        let mut bookkeeping = request_kwargs.clone();
        let probe = EligibilityProbe {
            model_group: model,
            messages,
            input: None,
            request_kwargs: &mut bookkeeping,
            health_check_probe: false,
        };
        // _available catches the router's refusal, so a failed probe leaves the candidate without a healthy deployment
        let serves = self.request.eligibility.can_serve(probe).await;
        if !serves.unwrap_or(false) {
            return Ok(Vec::new());
        }
        self.deployments_for_request(model, request_kwargs)
            .map_err(RoutingError::from)
    }

    async fn can_key_call_model(
        &self,
        _caller: &UserAPIKeyAuth,
        model: &str,
    ) -> Result<(), EntityModelAccessError> {
        let rule = &self.sources.rule;
        let context = ModelAccessContext {
            view: rule.view.as_deref(),
            global_model_aliases: &rule.global_model_aliases,
            compaction: None,
            provider: rule
                .provider
                .as_deref()
                .unwrap_or(&UnresolvedProviderInference),
            max_recurse_depth: self.sources.max_recurse_depth,
        };
        let admission = rule.member_checks.admission(&context);
        let deps = ResolvedDeps {
            teams: rule.teams.as_deref(),
            projects: rule.projects.as_deref(),
            admission: Some(&admission),
            now: (rule.now)(),
        };
        let requested = RequestedModels::One(model.to_owned());
        can_key_call_resolved_model(&requested, &self.sources.caller, &context, &deps).await
    }
}
