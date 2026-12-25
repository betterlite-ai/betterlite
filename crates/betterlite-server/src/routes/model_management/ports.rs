use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::complete_list::{ListingRequest, get_complete_model_list};
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_auth::auth_model_lists::wildcard::{
    DeploymentLookup, ExpansionContext, WildcardError,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::model_management::public_model_groups;
use betterlite_router::deployment_model_info::configured::get_configured_strings;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::listing::get_model_listing_info;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_deprecation::clock::SystemClock;
use betterlite_server_management::model_deprecation::report::collect_model_deprecations;
use betterlite_server_management::model_deprecation::resolve::Deployment;
use betterlite_server_management::model_deprecation::types::ModelDeprecationResponse;
use betterlite_server_management::model_listing::access::{
    DeploymentListingInfo, ListingRouter, ListingSources,
};
use betterlite_server_management::model_listing::available::{
    AvailableModelsRequest, available_models_for_user,
};
use betterlite_server_management::model_management::deprecation::DeprecationSource;
use betterlite_server_management::model_management::error::DependencyError;
use betterlite_server_management::model_management::ports::{CatalogRequest, GroupInfoPorts};
use betterlite_server_management::model_visibility::discoverable::undiscoverable_model_names;
use indexmap::IndexMap;

use super::access::RouteAccess;
use super::state::RouteState;
use crate::proxy_router::source::model_group_info as router_model_group_info;

// The Router, listing, visibility and callback facts the group route reads.
pub(crate) struct RoutePorts<'state> {
    pub(crate) state: &'state RouteState,
}

#[async_trait]
impl GroupInfoPorts for RoutePorts<'_> {
    // _get_model_group_info reads litellm.public_model_groups per request
    fn public_model_groups(&self) -> Option<Vec<String>> {
        self.state.overrides.current(
            "public_model_groups",
            &self.state.public_model_groups,
            |value| public_model_groups(Some(value)),
        )
    }

    fn internal_to_public(&self) -> BTreeMap<String, String> {
        self.state.internal_to_public.clone()
    }

    fn router_model_names(&self) -> Result<Vec<String>, DependencyError> {
        let Some(router) = self.state.router.as_ref() else {
            return Ok(Vec::new());
        };
        let snapshot = router.catalog_snapshot();
        router
            .catalog_queries(&snapshot)
            .lookup
            .get_model_names(None)
            .map_err(DependencyError::from)
    }

    async fn complete_catalog(
        &self,
        request: &CatalogRequest<'_>,
    ) -> Result<Vec<String>, DependencyError> {
        let Some(router) = self.state.router.as_ref() else {
            return Ok(Vec::new());
        };
        let listing = RouterListing {
            router: router.as_ref(),
        };
        let deployments: Option<&dyn DeploymentLookup> = Some(&listing);
        let context = ExpansionContext {
            providers: &NO_PROVIDERS,
            credentials: &self.state.credentials,
            deployments,
        };
        let listing_request = ListingRequest {
            key_models: request.key_models,
            team_models: request.team_models,
            user_model: request.user_model,
            team_id: None,
            model_access_groups: request.model_access_groups,
            flags: request.flags,
        };
        get_complete_model_list(request.proxy_model_list, &listing_request, &context)
            .map_err(DependencyError::from)
    }

    async fn available_models(
        &self,
        auth: &UserAPIKeyAuth,
        request: &AvailableModelsRequest<'_>,
    ) -> Result<Vec<String>, DependencyError> {
        let listing = self.state.router.as_ref().map(|router| RouterListing {
            router: router.as_ref(),
        });
        let access = RouteAccess {
            stores: self.state.stores.as_ref(),
        };
        let sources = ListingSources {
            router: listing
                .as_ref()
                .map(|found| -> &dyn ListingRouter { found }),
            access: &access,
            providers: &NO_PROVIDERS,
            credentials: &self.state.credentials,
        };
        available_models_for_user(auth, request, &sources)
            .await
            .map_err(DependencyError::from)
    }

    async fn undiscoverable(
        &self,
        names: &[String],
        auth: &UserAPIKeyAuth,
        team_id: Option<&str>,
    ) -> Result<BTreeSet<String>, DependencyError> {
        let Some(router) = self.state.router.as_ref() else {
            return Ok(BTreeSet::new());
        };
        let snapshot = router.catalog_snapshot();
        let queries = router.catalog_queries(&snapshot);
        let lookup: &CatalogLookup<'_> = &queries.lookup;
        undiscoverable_model_names(names, Some(lookup), auth, team_id)
            .map_err(DependencyError::from)
    }

    async fn model_group_metadata(
        &self,
        model_group: &str,
    ) -> Result<Option<ModelGroupInfo>, DependencyError> {
        let Some(router) = self.state.router.as_ref() else {
            return Ok(None);
        };
        router_model_group_info(router, model_group).map_err(DependencyError::from)
    }

    async fn hidden_names(
        &self,
        auth: &UserAPIKeyAuth,
        public_names: &[String],
    ) -> Result<BTreeSet<String>, DependencyError> {
        self.state
            .filters
            .hidden_listing_names(auth, public_names)
            .await
            .map_err(DependencyError::from)
    }
}

// model_deprecations: collect_model_deprecations over the router's deployments and the map loaded for this request.
impl DeprecationSource for RoutePorts<'_> {
    fn collect(&self, warn_within_days: i32) -> ModelDeprecationResponse {
        let model_cost = self.state.model_cost.load();
        let Some(router) = self.state.router.as_ref() else {
            return collect_model_deprecations(
                &[],
                model_cost.catalog.as_ref(),
                &SystemClock,
                warn_within_days,
                None,
            );
        };
        let snapshot = router.catalog_snapshot();
        let deployments: Vec<Deployment<'_>> =
            snapshot.models.iter().map(Deployment::from_spec).collect();
        collect_model_deprecations(
            &deployments,
            model_cost.catalog.as_ref(),
            &SystemClock,
            warn_within_days,
            None,
        )
    }
}

// B302's router facts over the catalog snapshot, as get_complete_model_list and the listings read them.
pub(crate) struct RouterListing<'router> {
    pub(crate) router: &'router ProxyRouter,
}

impl DeploymentLookup for RouterListing<'_> {
    fn model_rows(
        &self,
        model: &str,
        team_id: Option<&str>,
    ) -> Result<Vec<ModelParameters>, WildcardError> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
        let specs = queries
            .lookup
            .get_model_list(Some(model), team_id)
            .map_err(|_error| WildcardError::Lookup)?;
        let mut rows = Vec::with_capacity(specs.len());
        for spec in &specs {
            rows.push(ModelParameters::parse(&spec.litellm_params)?);
        }
        Ok(rows)
    }
}

impl ListingRouter for RouterListing<'_> {
    // Router.get_model_names with no team: a team-scoped deployment lists through its internal name in a grant only
    fn model_names(&self) -> Vec<String> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
        match queries.lookup.get_model_names(None) {
            Ok(names) => names,
            Err(error) => {
                tracing::debug!(%error, "the router's model names could not be read");
                Vec::new()
            }
        }
    }

    fn model_access_groups(&self) -> IndexMap<String, Vec<String>> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
        match queries
            .access_groups
            .get_model_access_groups(&queries.lookup, None, None, None)
        {
            Ok(groups) => groups,
            Err(error) => {
                tracing::debug!(%error, "the router's model access groups could not be read");
                IndexMap::new()
            }
        }
    }

    fn model_group_alias(&self, model: &str) -> Option<String> {
        self.router
            .model_group_aliases()
            .into_iter()
            .find(|(alias, _target)| alias == model)
            .map(|(_alias, target)| target)
    }

    // Router.get_model_listing_info: the cost map keys and the widest limits behind one listed name
    fn listing_info(&self, model: &str) -> Option<DeploymentListingInfo> {
        let catalog = self.router.catalog_snapshot();
        let snapshot = CatalogSnapshot { catalog: &catalog };
        match get_model_listing_info(&snapshot, &self.router.discovery, model) {
            Ok(info) => info.map(|found| DeploymentListingInfo {
                cost_map_keys: found.cost_map_keys,
                max_input_tokens: found.max_input_tokens,
                max_output_tokens: found.max_output_tokens,
            }),
            Err(error) => {
                tracing::debug!(%error, "the router's listing info could not be read");
                None
            }
        }
    }

    // Router.get_configured_mode: the first deployment's own non-blank mode
    fn configured_mode(&self, model: &str) -> Option<String> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
        match get_configured_strings(&queries.lookup, model) {
            Ok(configured) => configured.mode,
            Err(error) => {
                tracing::debug!(%error, "the router's configured mode could not be read");
                None
            }
        }
    }
}

// No provider enumeration: wildcard names stay unexpanded, as they were before this route.
struct NoProviders;

impl ProviderModels for NoProviders {
    fn valid_models(
        &self,
        _provider: Option<&str>,
        _parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        None
    }
}

static NO_PROVIDERS: NoProviders = NoProviders;
