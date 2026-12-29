use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::complete_list::{ListingRequest, get_complete_model_list};
use betterlite_auth::auth_model_lists::wildcard::{DeploymentLookup, ExpansionContext};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::model_management::public_model_groups;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_deprecation::clock::SystemClock;
use betterlite_server_management::model_deprecation::report::collect_model_deprecations;
use betterlite_server_management::model_deprecation::resolve::Deployment;
use betterlite_server_management::model_deprecation::types::ModelDeprecationResponse;
use betterlite_server_management::model_listing::ModelListingError;
use betterlite_server_management::model_listing::access::{ListingRouter, ListingSources};
use betterlite_server_management::model_listing::available::{
    AvailableModelsRequest, available_models_for_user,
};
use betterlite_server_management::model_listing::listing_view::authorized_names;
use betterlite_server_management::model_listing::team_names::internal_to_public;
use betterlite_server_management::model_management::deprecation::DeprecationSource;
use betterlite_server_management::model_management::error::DependencyError;
use betterlite_server_management::model_management::ports::{CatalogRequest, GroupInfoPorts};
use betterlite_server_management::model_visibility::discoverable::undiscoverable_model_names;

use super::access::RouteAccess;
use super::state::RouteState;
use crate::model_list::Grants;
use crate::model_list::access::Snapshot;
use crate::model_list::discovery::{Execution, Listing};
use crate::proxy_router::source::model_group_info as router_model_group_info;
use crate::state::auth_model_lists::deployments::RouterListing;

// The Router, listing, visibility and callback facts the group route reads, over the router one request read from the handle.
pub(crate) struct RoutePorts<'state> {
    pub(crate) state: &'state RouteState,
    pub(crate) router: Option<Arc<ProxyRouter>>,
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
        self.router
            .as_deref()
            .map(|router| {
                internal_to_public(
                    &router.catalog_snapshot().models,
                    self.state.use_team_public_model_name,
                )
            })
            .unwrap_or_default()
    }

    fn router_model_names(&self) -> Result<Vec<String>, DependencyError> {
        let Some(router) = self.router.as_ref() else {
            return Ok(Vec::new());
        };
        let snapshot = router.catalog_snapshot();
        router
            .catalog_queries(&snapshot, &router.indexes_snapshot())
            .lookup
            .get_model_names(None)
            .map_err(DependencyError::from)
    }

    async fn complete_catalog(
        &self,
        request: &CatalogRequest<'_>,
    ) -> Result<Vec<String>, DependencyError> {
        let Some(router) = self.router.as_ref() else {
            return Ok(Vec::new());
        };
        let listing = RouterListing::groups(router);
        let deployments: Option<&dyn DeploymentLookup> = Some(&listing);
        let providers = Listing::from(&self.state.providers);
        let context = ExpansionContext {
            providers: &providers,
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
        let expand =
            || get_complete_model_list(request.proxy_model_list, &listing_request, &context);
        let names = expand()?;
        if providers.resolve(Execution::Worker).await? {
            return expand().map_err(DependencyError::from);
        }
        Ok(names)
    }

    async fn available_models(
        &self,
        auth: &UserAPIKeyAuth,
        request: &AvailableModelsRequest<'_>,
    ) -> Result<Vec<String>, DependencyError> {
        let listing = self.router.as_ref().map(RouterListing::groups);
        let access = Snapshot::from(RouteAccess { state: self.state });
        let providers = Listing::from(&self.state.providers);
        let sources = ListingSources {
            router: listing
                .as_ref()
                .map(|found| -> &dyn ListingRouter { found }),
            access: &access,
            providers: &providers,
            credentials: &self.state.credentials,
        };
        let names = available_models_for_user(auth, request, &sources).await?;
        if providers.resolve(Execution::Worker).await? {
            return available_models_for_user(auth, request, &sources)
                .await
                .map_err(DependencyError::from);
        }
        Ok(names)
    }

    async fn undiscoverable(
        &self,
        names: &[String],
        auth: &UserAPIKeyAuth,
        team_id: Option<&str>,
    ) -> Result<BTreeSet<String>, DependencyError> {
        let Some(router) = self.router.as_ref() else {
            return Ok(BTreeSet::new());
        };
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let queries = router.catalog_queries(&snapshot, &indexes);
        let lookup: &CatalogLookup<'_> = &queries.lookup;
        undiscoverable_model_names(names, Some(lookup), auth, team_id)
            .map_err(DependencyError::from)
    }

    async fn model_group_metadata(
        &self,
        model_group: &str,
    ) -> Result<Option<ModelGroupInfo>, DependencyError> {
        let Some(router) = self.router.as_ref() else {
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
        let Some(router) = self.router.as_ref() else {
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

// Both endpoints use the group route's team, membership, access group and agent lookups.
impl Grants<'_> {
    pub(crate) async fn names(&self) -> Result<Vec<String>, ModelListingError> {
        let state = RouteState::from_state(self.state);
        let access = Snapshot::from(RouteAccess { state: &state });
        let providers = Listing::from(&state.providers);
        let sources = ListingSources {
            router: self.router,
            access: &access,
            providers: &providers,
            credentials: &state.credentials,
        };
        let expand = || authorized_names(self.auth, &self.request, &sources, self.expanded);
        let names = expand().await?;
        if providers.resolve(Execution::Worker).await? {
            return expand().await;
        }
        Ok(names)
    }
}
