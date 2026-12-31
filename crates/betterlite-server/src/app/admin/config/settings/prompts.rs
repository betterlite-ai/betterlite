mod live;
mod pricing;
mod tests;

use arc_swap::ArcSwapOption;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};

use crate::state::sdk_callbacks::Slot as SdkCallbacks;
use crate::virtual_key_auth::ports::Clock as BillingClock;
use axum::{
    Router,
    http::StatusCode,
    routing::{get, post},
};
use betterlite_anthropic::{
    cache_aware_routing::{deployment::PredictionDeployment, services::PredictionServices},
    count_tokens::handler::AnthropicCountTokensHandler,
    credentials::AnthropicSettings,
};
use betterlite_auth::{
    auth_model_patterns::{decision::ModelAccessContext, view::DeploymentView},
    auth_request_models::catalog::{CatalogError, DeploymentRecord, ModelCatalog},
    entity_model_access::resolved::ResolvedDeps,
};
use betterlite_core::cost::prompt_cache_scenarios::prompt_cache_prediction::{
    CallbackKind, LoggerTransforms, RequestHook,
};
use betterlite_core::message_utilities::prompt_cache_checks::PromptCacheSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::{decisions::Json, resolution::ResolutionContext, source::CatalogSnapshot};
use betterlite_router::{
    catalog_updates::catalog::DeploymentCatalog, deployment_catalog::scope::litellm_model,
    deployment_identity::spec::DeploymentSpec, routing_value_store::Clock,
};
use betterlite_server_ops::prompt_cache_routes::{
    PREDICT_PATH, REQUESTS_PATH,
    predict::host::{Capacity, PredictionHost},
    requests::{RawRows, RequestsState},
};

use self::pricing::{Prices, Rows};
use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::proxy_logging::state::{ProxyLogging, listed_callbacks};
use crate::routing::automatic_router_pipeline::cache_host::RequestTransforms;
use crate::routing::routing_value_store::wall_clock;
use crate::state::{
    ServerState,
    central_auth_checks::CentralPorts,
    entity_model_access::content::view::{ProviderCatalog, access_view},
    shared::routed_stores,
};

pub(super) fn routes(state: &Arc<ServerState>) -> Router {
    let view = access_view::<ConfigCatalog>(None, &state.config);
    let (Ok(cost), Ok(access)) = (&state.cost_service.service, view) else {
        tracing::error!("prompt cache pricing or access data is unavailable");
        let unavailable = || async { StatusCode::SERVICE_UNAVAILABLE };
        return Router::new()
            .route(PREDICT_PATH, post(unavailable))
            .route(REQUESTS_PATH, get(unavailable));
    };
    let pricing = Prices(Arc::clone(cost));
    let writer = state.shared.db.as_ref();
    let database = writer.map(|store| -> Arc<dyn RawRows> { Arc::new(Rows(Arc::clone(store))) });
    let listing = RequestsState {
        database,
        pricing: pricing.clone(),
        timezones: cost.database.clone(),
    };
    let live = live::Predictions {
        routers: Arc::clone(&state.shared.router_views),
        resources: Arc::new(Resources::new(state, pricing)),
        aliases: access,
        listing: Arc::new(listing),
        mounted: ArcSwapOption::empty(),
    };
    Router::new()
        .route(PREDICT_PATH, post(live::dispatch))
        .route(REQUESTS_PATH, get(live::dispatch))
        .with_state(Arc::new(live))
}

struct Host {
    snapshot: Arc<CatalogSnapshot>,
    resources: Arc<Resources>,
    catalog: Option<Catalog>,
    access: DeploymentView,
}

struct Resources {
    sdk: SdkCallbacks,
    billing: BillingClock,
    minimum: PromptCacheSettings,
    aliases: BTreeMap<String, String>,
    provider: ProviderCatalog,
    depth: i64,
    ports: Option<Arc<CentralPorts>>,
    clock: Clock,
    logging: Arc<ProxyLogging>,
    prices: Prices,
    settings: AnthropicSettings,
    counter: AnthropicCountTokensHandler<ProxiedClient>,
}

impl Resources {
    fn new(state: &Arc<ServerState>, prices: Prices) -> Self {
        let shared = &state.shared;
        let auth = &state.virtual_key_auth;
        let tasks = &state.auth_key_lookup.tasks;
        let ports = auth
            .central_ports
            .install(state, || routed_stores(state), tasks);
        let sections = &state.config.sections;
        Self {
            billing: Arc::clone(&auth.clock),
            sdk: state.sdk_callbacks.clone(),
            minimum: PromptCacheSettings {
                minimum_token_override: sections.gemini_cache_create.minimum_token_override,
            },
            aliases: sections.pre_call.model_alias_map.clone(),
            provider: ProviderCatalog(Arc::clone(&shared.model_cost)),
            depth: state.auth_model_patterns.max_recurse_depth,
            ports,
            clock: wall_clock(),
            logging: Arc::clone(&shared.proxy_logging),
            prices,
            settings: AnthropicSettings::from(&sections.anthropic_credentials),
            counter: AnthropicCountTokensHandler {
                transport: shared.client.clone(),
                request_timeout: shared.client.limits.read_timeout,
                beta_version: sections.anthropic_count_tokens.beta_version.clone(),
            },
        }
    }
}

impl PredictionHost for Host {
    type Transport = ProxiedClient;

    fn catalog(&self) -> Option<&dyn ModelCatalog> {
        self.catalog
            .as_ref()
            .map(|catalog| -> &dyn ModelCatalog { catalog })
    }

    fn deployment(&self, record: &DeploymentRecord) -> Option<PredictionDeployment<'_>> {
        let catalog = &self.catalog.as_ref()?.0;
        let index = catalog.id_index.get(record.deployment_id.as_ref()?)?;
        let spec = catalog.models.get(*index)?;
        Some(PredictionDeployment::read(
            &spec.litellm_params,
            &spec.model_info,
        ))
    }

    fn access_context(&self) -> ModelAccessContext<'_> {
        ModelAccessContext {
            view: Some(&self.access),
            global_model_aliases: &self.resources.aliases,
            compaction: None,
            provider: &self.resources.provider,
            max_recurse_depth: self.resources.depth,
        }
    }

    fn access_dependencies(&self) -> ResolvedDeps<'_> {
        let ports = self.resources.ports.as_ref();
        let (teams, projects) = ports
            .map(|central| (central.team_lookup.as_ref(), central.org.as_ref()))
            .unzip();
        ResolvedDeps {
            teams,
            projects,
            admission: None,
            now: (self.resources.clock)(),
        }
    }

    fn transforms(&self) -> Vec<LoggerTransforms<'_>> {
        self.resources
            .logging
            .request_transforms(&self.resources.sdk)
    }

    fn resolution(&self) -> ResolutionContext<'_> {
        self.resources.prices.0.lookup.resolution(&self.snapshot)
    }

    fn services<'services>(
        &'services self,
        resolution: &'services ResolutionContext<'services>,
    ) -> PredictionServices<'services> {
        PredictionServices {
            settings: &self.resources.settings,
            resolution,
            cache: self.resources.as_ref(),
            cost: &self.resources.prices,
            minimum: self.resources.as_ref(),
            billing_time: self.resources.billing.now(),
        }
    }

    fn counter(&self) -> &AnthropicCountTokensHandler<ProxiedClient> {
        &self.resources.counter
    }

    fn limiter(&self) -> Option<&dyn Capacity> {
        let limiter = self.resources.logging.limiter.get()?;
        Some(limiter.limiter.as_ref())
    }
}

#[derive(Debug)]
struct Catalog(Arc<DeploymentCatalog>);

fn record(spec: &DeploymentSpec) -> DeploymentRecord {
    let text = |value: &Json| {
        if let Json::Text(string) = value {
            Some(string.clone())
        } else {
            None
        }
    };
    DeploymentRecord {
        model_name: spec.model_name.clone(),
        model: Some(litellm_model(spec).to_owned()),
        deployment_id: spec.id().map(str::to_owned),
        team_id: spec.model_info.get("team_id").and_then(text),
        custom_llm_provider: spec
            .litellm_params
            .get("custom_llm_provider")
            .and_then(text),
    }
}

impl ModelCatalog for Catalog {
    fn resolve_model_name(&self, model_id: &str) -> Result<Option<String>, CatalogError> {
        Ok(self.deployment(model_id)?.map(|row| row.model_name))
    }
    fn deployment(&self, deployment_id: &str) -> Result<Option<DeploymentRecord>, CatalogError> {
        let index = self.0.id_index.get(deployment_id);
        Ok(index.and_then(|row| self.0.models.get(*row)).map(record))
    }
    fn model_names(&self) -> Result<BTreeSet<String>, CatalogError> {
        Ok(self.0.model_names.clone())
    }
    fn model_list(&self) -> Result<Vec<DeploymentRecord>, CatalogError> {
        Ok(self.0.models.iter().map(record).collect())
    }
}

impl RequestTransforms for ProxyLogging {
    fn request_transforms(&self, sdk: &SdkCallbacks) -> Vec<LoggerTransforms<'static>> {
        let builtin = self
            .proxy_hook_mapping
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let limiter = self.limiter.get().map(|set| &set.callbacks.proxy_hook);
        let custom = |hooks: &'static [RequestHook]| LoggerTransforms {
            kind: CallbackKind::Custom,
            overridden_hooks: hooks,
        };
        let mut transforms = Vec::new();
        if listed_callbacks(self).iter().any(|callback| {
            callback.overrides().request.pre_call
                && !builtin
                    .values()
                    .chain(limiter)
                    .any(|hook| Arc::ptr_eq(callback, hook))
        }) {
            transforms.push(custom(&[RequestHook::Call]));
        }
        drop(builtin);
        if let Ok(callbacks) = sdk.snapshot() {
            if !callbacks.pre_request_hooks().is_empty() {
                transforms.push(custom(&[RequestHook::Request]));
            }
            if !callbacks.deployment_hooks().is_empty() {
                transforms.push(custom(&[RequestHook::DeploymentCall]));
            }
        }
        transforms
    }
}
