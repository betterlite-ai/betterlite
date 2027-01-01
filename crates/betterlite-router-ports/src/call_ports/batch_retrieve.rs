mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::scope::all_deployments;
use betterlite_router::deployment_catalog::types::{
    Authority, CandidateView, Candidates, CatalogMatch,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::{healthy_deployments, resolve_catalog};
use betterlite_router::router_core::route::{RouteContext, RoutePolicy, RouteRequest};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::routing_groups::priority::prioritized;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_retrieve::{
    HealthyAnswer, HealthyDeploymentList, HealthyListError, ModelDeploymentList, ModelListError,
};
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use betterlite_sdk::router_generic::ports::GenericProviders;

use super::providers::GenericProvidersAdapter;
use crate::completion_ports::affinity_parts::AffinityParts;
use crate::completion_ports::error_classes::routing_error;
use crate::completion_ports::errors::{integer, list, sdk_deployment, text};
use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::pre_call_inputs::{RouterParams, RouterTokenLimits};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

pub struct ModelListAdapter {
    pub source: Arc<dyn RouterSource>,
}

impl GenericProviders for ModelListAdapter {
    fn provider(&self, litellm_params: &RequestMap) -> Option<String> {
        GenericProvidersAdapter {
            source: Arc::clone(&self.source),
        }
        .provider(litellm_params)
    }
}

impl ModelDeploymentList for ModelListAdapter {
    fn model_list(&self, model_name: Option<&str>) -> Result<Vec<Deployment>, ModelListError> {
        let router = self.source.current().map_err(RouterError::from)?;
        let snapshot = router.catalog_snapshot();
        let rows = router
            .catalog_queries(&snapshot, &router.indexes_snapshot())
            .lookup
            .get_model_list(model_name, None)
            .map_err(catalog_error)?;
        Ok(rows.iter().map(sdk_deployment).collect())
    }
}

fn catalog_error(error: LookupError) -> RouterError {
    match error {
        LookupError::Route(cause) => routing_error(RoutingError::Catalog(cause)),
        LookupError::InvalidRow { .. }
        | LookupError::InvalidId { .. }
        | LookupError::MalformedAlias { .. } => RouterError::from(error.to_string()),
    }
}

pub struct HealthyListAdapter {
    pub source: Arc<dyn RouterSource>,
    pub services: Arc<dyn RouteServices>,
}

#[async_trait]
impl HealthyDeploymentList for HealthyListAdapter {
    async fn healthy_deployments(
        &self,
        model: Option<&str>,
        messages: &[Json],
        specific_deployment: Option<bool>,
        request: &RequestMap,
    ) -> Result<HealthyAnswer, HealthyListError> {
        let router = self.source.current().map_err(RouterError::from)?;
        let snapshot = router.catalog_snapshot();
        let facts = request_facts(messages, request);
        // the trait lends the request immutably, and the retrieve call reads none of the parts the check rewrites
        let listed = Json::List(messages.to_vec());
        let parts = AffinityParts::lend(self.services.as_ref(), request, &listed);
        let route = RouteRequest {
            model: model.unwrap_or_default(),
            facts: &facts,
            authority: Authority::default(),
            environment: None,
            specific_deployment: specific_deployment.unwrap_or_default(),
            affinity: parts.as_ref().map(|held| &held.lent),
            excluded_deployment_ids: &[],
            retry_skipped_deployment_ids: &[],
            scoped_weights: None,
        };
        let matched = candidates(&router, &snapshot, &route, model)?;
        let context = RouteContext {
            request: &route,
            services: self.services.as_ref(),
            limits: &RouterTokenLimits {
                source: Arc::clone(&self.source),
            },
            params: &RouterParams {
                source: Arc::clone(&self.source),
            },
            policy: RoutePolicy::default(),
            clients: None,
            catalog: Some(&snapshot),
        };
        let result = healthy_deployments(&context, matched)
            .await
            .map_err(routing_error)?;
        Ok(match result.healthy {
            Candidates::Single(row) => HealthyAnswer::One(Box::new(sdk_deployment(&row))),
            Candidates::Pool(rows) => {
                HealthyAnswer::Many(rows.iter().map(sdk_deployment).collect())
            }
        })
    }
}

fn request_facts(messages: &[Json], request: &RequestMap) -> RequestFacts {
    RequestFacts {
        messages: Some(messages.to_vec()),
        input: request.get("input").cloned(),
        instructions: text(request, "instructions").map(str::to_owned),
        system: request.get("system").cloned(),
        tools: list(request, "tools"),
        response_format: request.contains_key("response_format"),
        allowed_model_region: text(request, "allowed_model_region").map(str::to_owned),
        target_order: request.get("_target_order").and_then(integer),
        input_token_count: None,
        compaction_pending: false,
    }
}

fn candidates(
    router: &ProxyRouter,
    snapshot: &DeploymentCatalog,
    request: &RouteRequest<'_>,
    model: Option<&str>,
) -> Result<CatalogMatch, RouterError> {
    if model.is_none() {
        let rows = router
            .catalog_queries(snapshot, &router.indexes_snapshot())
            .lookup
            .get_model_list(None, None)
            .map_err(catalog_error)?;
        return Ok(CatalogMatch {
            group: String::new(),
            candidates: Candidates::Pool(rows),
            aliases: Vec::new(),
        });
    }
    let indexes = router.indexes_snapshot();
    let resolver = CatalogResolver {
        catalog: snapshot,
        model_group_alias: &indexes.alias_targets(),
        model_alias_map: &BTreeMap::new(),
        view: &BatchCatalog {
            router,
            snapshot,
            indexes: &indexes,
        },
    };
    resolve_catalog(&resolver, request).map_err(routing_error)
}

struct BatchCatalog<'catalog> {
    indexes: &'catalog RouterIndexes,
    router: &'catalog ProxyRouter,
    snapshot: &'catalog DeploymentCatalog,
}

impl CandidateView for BatchCatalog<'_> {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        let group = self.indexes.routing_groups.callable_group(model)?;
        let mut deployments = Vec::new();
        for name in &group.models {
            for member in all_deployments(self.snapshot, name, team_id) {
                deployments.push(prioritized(group, &member));
            }
        }
        Some(deployments)
    }

    fn default_fallback(&self) -> Option<String> {
        first_default_fallback(&self.router.settings.fallbacks)
            .map(|target| target_model_group(target).to_owned())
    }

    fn filter_access_groups(
        &self,
        _: &str,
        deployments: Vec<DeploymentSpec>,
        _: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        deployments
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.router.inferred)(model)
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        _: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        Ok(deployments)
    }
}
