mod catalog;
mod picker;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::model_grant_intersection::enforced::{
    EnforcedRequest, enforced_model_allowlists,
};
use betterlite_auth::model_grant_intersection::sources::GrantSources;
use betterlite_auth::model_grant_intersection::token::GrantToken;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::deployment_construction::LITELLM_ENVIRONMENT_ENV_VAR;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::passthrough_selection::error::PassthroughSelectionError;
use betterlite_router::passthrough_selection::types::SelectionServices;
use betterlite_router::router_core::route::{
    PromptInputs, RouteContext, RouteKind, RoutePolicy, RouteRequest,
};
use betterlite_router::static_eligibility::filter::EligibilityServices;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router_ports::proxy_router::pre_call_inputs::{RouterParams, RouterTokenLimits};
use betterlite_router_ports::router_source::RouterSource;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    AllowlistError, ModelAllowlistPort,
};
use betterlite_server_passthrough::vertex_passthrough_auth::router_model::{
    Deployment, LookupError, VertexDeploymentLookup,
};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError};
use tokio_util::task::TaskTracker;

use self::catalog::Catalog;
use self::picker::Picker;
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

// _proxy_model_allowlists: B885's walk over the grant reads common_checks uses, and only the key and team lists without a database
pub struct AllowlistAdapter {
    pub state: Arc<ServerState>,
    pub tasks: TaskTracker,
}

#[async_trait]
impl ModelAllowlistPort for AllowlistAdapter {
    async fn model_allowlists(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<Vec<String>>, AllowlistError> {
        let state = &self.state;
        let ports = if state.model_grant_intersection.database {
            let installed = state.virtual_key_auth.central_ports.install(
                state,
                || routed_stores(state),
                &self.tasks,
            );
            Some(installed.ok_or(AllowlistError::SourcesUnavailable)?)
        } else {
            None
        };
        let sources: Option<&dyn GrantSources> = ports
            .as_ref()
            .map(|installed| installed.collaborators.grants.as_ref());
        let now = SystemTime::from(state.virtual_key_auth.clock.now())
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let token = GrantToken::of(auth);
        let request = EnforcedRequest {
            token: &token,
            sources,
            now,
        };
        enforced_model_allowlists(request)
            .await
            .map_err(AllowlistError::Intersection)
    }
}

pub struct PassthroughLookup {
    pub state: Arc<ServerState>,
    pub random: fn() -> Result<StdRng, SysError>,
}

impl VertexDeploymentLookup for PassthroughLookup {
    fn deployment_for_pass_through(&self, model: &str) -> Result<Option<Deployment>, LookupError> {
        let shared = &self.state.shared;
        let Some(view) = shared.router_views.current() else {
            return Ok(None);
        };
        let snapshot = view.router.catalog_snapshot();
        let catalog = Catalog {
            indexes: &view.router.indexes_snapshot(),
            router: &view.router,
            snapshot: &snapshot,
        };
        // Eligibility and selector reads stay on the same router even if the handle changes.
        let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&view.router));
        let sections = &self.state.config.sections;
        let facts = RequestFacts::default();
        let request = self.request(model, &facts);
        let route = RouteContext {
            request: &request,
            services: &self.state.routing.services(),
            limits: &RouterTokenLimits {
                source: Arc::clone(&source),
            },
            params: &RouterParams { source },
            policy: RoutePolicy {
                tags: None,
                enable_pre_call_checks: sections.static_eligibility.enable_pre_call_checks,
                drop_params: sections.drop_params.policy.global_drop_params,
                prompt: PromptInputs::default(),
                kind: RouteKind::Selection,
            },
            clients: None,
            catalog: Some(&snapshot),
        };
        Ok(Some(self.lookup(&catalog, &route)?))
    }
}

impl PassthroughLookup {
    fn request<'call>(
        &'call self,
        model: &'call str,
        facts: &'call RequestFacts,
    ) -> RouteRequest<'call> {
        RouteRequest {
            model,
            facts,
            authority: Authority::default(),
            environment: self
                .state
                .shared
                .environment
                .get(LITELLM_ENVIRONMENT_ENV_VAR)
                .map(String::as_str),
            specific_deployment: false,
            affinity: None,
            excluded_deployment_ids: &[],
            retry_skipped_deployment_ids: &[],
            scoped_weights: None,
        }
    }

    fn lookup(
        &self,
        catalog: &Catalog<'_>,
        route: &RouteContext<'_>,
    ) -> Result<Deployment, PassthroughSelectionError> {
        let router = catalog.router;
        let aliases = catalog.indexes.alias_targets();
        let resolver = CatalogResolver {
            catalog: catalog.snapshot,
            model_group_alias: &aliases,
            model_alias_map: &self.state.config.sections.pre_call.model_alias_map,
            view: catalog,
        };
        let strategy = strategy_from_config(router.settings.routing_strategy);
        let mut dispatch = StrategyDispatch::new(strategy, None)?;
        let groups = catalog.groups(&mut dispatch, route.request.model)?;
        let shadowing = aliases
            .keys()
            .chain(catalog.snapshot.name_index.keys())
            .cloned()
            .collect();
        let services = SelectionServices {
            catalog: &resolver,
            eligibility: &EligibilityServices {
                limits: route.limits,
                params: route.params,
            },
            groups: &groups,
            shadowing: &shadowing,
            environment: route.request.environment,
            enable_pre_call_checks: route.policy.enable_pre_call_checks,
            drop_params: route.policy.drop_params,
        };
        let mut random = (self.random)().map_err(|error| {
            tracing::warn!(%error, "could not seed pass-through selection");
            PassthroughSelectionError::NoDeployment {
                model: route.request.model.to_owned(),
            }
        })?;
        let mut picker = Picker {
            route,
            catalog: &resolver,
            random: StdRng::from_rng(&mut random),
        };
        picker.deployment(&mut dispatch, &services, &mut random)
    }
}
