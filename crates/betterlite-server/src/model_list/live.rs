use std::collections::BTreeSet;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::cooldown_state::filter::fully_blocked_model_names;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::access::{
    KeyModelFields, ListingRouter, ListingSources,
};
use betterlite_server_management::model_listing::available::{
    AvailableModelsRequest, available_models_for_user,
};
use betterlite_server_management::model_listing::info::{ModelInfoResponse, ModelInfoSources};
use betterlite_server_management::model_listing::listing_view::{
    RowOptions, TeamNames, admin_models, listing_rows,
};
use betterlite_server_management::model_visibility::discoverable::undiscoverable_model_names;
use betterlite_server_management::model_visibility::healthy::hidden_unhealthy_model_names;

use super::failure::ListingFailure;
use super::ports::{RouterCostMap, RouterFallbacks};
use crate::app::management::invitations::admin_scope;
use crate::error_body::ModelError;
use crate::management_admins::privileges::user_has_admin_privileges;
use crate::management_admins::scope::AdminCaller;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::routes::model_management::access::RouteAccess;
use crate::routing::cooldown_state::listing_health::{HealthStates, RouterHealthCache};
use crate::state::ServerState;
use crate::state::auth_model_lists::deployments::RouterListing;
use crate::state::shared::routed_stores;
use crate::utility_routes::listing::ListingFilters;

// One request's view of the proxy: the router the handle holds now, its deployments of this moment and the caller's key fields.
pub(super) struct LiveListing<'request> {
    pub(super) state: &'request Arc<ServerState>,
    pub(super) auth: &'request UserAPIKeyAuth,
    pub(super) fields: KeyModelFields,
    pub(super) router: Option<Arc<ProxyRouter>>,
    catalog: Option<Arc<DeploymentCatalog>>,
}

impl<'request> LiveListing<'request> {
    pub(super) fn new(
        state: &'request Arc<ServerState>,
        auth: &'request UserAPIKeyAuth,
    ) -> Result<Self, ListingFailure> {
        let router = state.shared.router.get();
        let catalog = router.as_deref().map(ProxyRouter::catalog_snapshot);
        Ok(Self {
            state,
            auth,
            fields: KeyModelFields::from_key(auth)?,
            router,
            catalog,
        })
    }

    // _user_has_admin_view, then _user_has_admin_privileges over the database's user and team reads
    pub(super) async fn admin_view(&self) -> bool {
        if user_api_key_has_admin_view(self.auth) {
            return true;
        }
        let Some(scope) = admin_scope(self.state) else {
            return false;
        };
        // the admin view already covers a proxy admin, so only the team and org admin reads remain
        let caller = AdminCaller {
            user_id: self.fields.user_id.as_deref(),
            proxy_admin: false,
        };
        let teams = Some(scope.teams.as_ref());
        Box::pin(user_has_admin_privileges(
            &caller,
            scope.users.as_ref(),
            teams,
            None,
        ))
        .await
    }

    // get_fully_blocked_model_names united with get_hidden_unhealthy_model_names, both over the live router
    pub(super) async fn hidden_names(
        &self,
        healthy_only: bool,
    ) -> Result<BTreeSet<String>, ListingFailure> {
        let health = HealthStates::new(self.state);
        let reader = health
            .as_ref()
            .zip(self.router.as_deref())
            .map(|(states, router)| RouterHealthCache { states, router });
        let settings = self.state.config.sections.model_visibility;
        let Ok(mut hidden) =
            hidden_unhealthy_model_names(Some(healthy_only), settings, reader.as_ref()).await;
        if let Some(queries) = self.queries() {
            let deployments = queries.lookup.get_model_list(None, None)?;
            hidden.extend(fully_blocked_model_names(&deployments));
        }
        Ok(hidden)
    }

    // model_list's scope=expand names for an admin, else get_available_models_for_user for the caller
    pub(super) async fn models(
        &self,
        expand: bool,
        team_id: Option<&str>,
        flags: ListingFlags,
    ) -> Result<Vec<String>, ListingFailure> {
        let stores = routed_stores(self.state);
        let access = RouteAccess {
            stores: stores.as_ref(),
        };
        let listing = self
            .router
            .as_deref()
            .map(|router| RouterListing { router });
        let credentials = CredentialSnapshot::default();
        let sources = ListingSources {
            router: listing
                .as_ref()
                .map(|found| -> &dyn ListingRouter { found }),
            access: &access,
            providers: &*self.state.auth_model_lists.providers,
            credentials: &credentials,
        };
        if expand {
            return Ok(admin_models(&sources, flags)?);
        }
        let request = AvailableModelsRequest {
            // the proxy CLI's --model, listed after the proxy's models when neither the key nor its team names any
            user_model: self.state.shared.cli.user_model.as_deref(),
            team_id,
            flags,
        };
        Ok(Box::pin(available_models_for_user(self.auth, &request, &sources)).await?)
    }

    // undiscoverable_model_names over the router's deployments for the team the request lists
    pub(super) fn undiscoverable(
        &self,
        names: &[String],
        team_id: Option<&str>,
    ) -> Result<BTreeSet<String>, ListingFailure> {
        let queries = self.queries();
        let lookup = queries.as_ref().map(|found| &found.lookup);
        Ok(undiscoverable_model_names(
            names, lookup, self.auth, team_id,
        )?)
    }

    // TeamModelNameTranslator's inputs: this moment's deployment rows and use_team_public_model_name
    pub(super) fn team_names(&self) -> TeamNames<'_> {
        let visibility = self.state.config.sections.model_visibility;
        TeamNames {
            deployments: self
                .catalog
                .as_deref()
                .map(|catalog| catalog.models.as_slice())
                .unwrap_or_default(),
            enabled: visibility.use_team_public_model_name,
        }
    }

    // create_model_info_response per entry over the live router's cost map and fallback plan
    pub(super) fn rows(
        &self,
        entries: &[(String, String)],
        options: RowOptions<'_>,
    ) -> Result<Vec<ModelInfoResponse>, ListingFailure> {
        let router = self.router.as_deref();
        let listing = router.map(|found| RouterListing { router: found });
        let cost_map = RouterCostMap { router };
        let fallback_groups = RouterFallbacks { router };
        let sections = &self.state.config.sections;
        let sources = ModelInfoSources {
            router: listing
                .as_ref()
                .map(|found| -> &dyn ListingRouter { found }),
            cost_map: &cost_map,
            // get_all_fallbacks lists nothing without a router
            fallback_settings: router.map(|_built| &sections.fallback_plans),
            fallback_groups: &fallback_groups,
            created_at: sections.anthropic_headers.default_model_created_at_time,
        };
        Ok(listing_rows(entries, options, &sources)?)
    }

    // get_deployment_by_model_group_name, then get_llm_provider on the deployment's model
    pub(super) fn deployment_provider(
        &self,
        model_id: &str,
        resolved: &str,
    ) -> Result<String, ListingFailure> {
        let (Some(router), Some(queries)) = (self.router.as_deref(), self.queries()) else {
            let detail = String::from("Router not initialized");
            return Err(ListingFailure::Detail(ModelError::Detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                detail,
            )));
        };
        let Some(deployment) = queries.lookup.deployment_by_group_name(resolved)? else {
            let detail = format!("Model '{model_id}' not found in router configuration");
            return Err(ListingFailure::Detail(ModelError::Detail(
                StatusCode::NOT_FOUND,
                detail,
            )));
        };
        let Some(Json::Text(model)) = deployment.litellm_params.get("model") else {
            tracing::error!(model_id, "the deployment has no litellm_params.model");
            return Err(ListingFailure::Internal);
        };
        let request = ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        let found = resolve(&request, &router.lookup.resolution())?;
        Ok(found.provider.slug().to_owned())
    }

    pub(super) fn queries(&self) -> Option<CatalogQueries<'_>> {
        let (Some(router), Some(catalog)) = (self.router.as_deref(), self.catalog.as_deref())
        else {
            return None;
        };
        Some(router.catalog_queries(catalog))
    }

    // the three listing callbacks over this moment's callback capabilities and the configured group aliases
    pub(super) async fn filters(&self) -> ListingFilters {
        let logging = &self.state.shared.proxy_logging;
        let active = callbacks(logging).await;
        ListingFilters::new(
            logging.core.capability_cache.capabilities(&active),
            &self
                .state
                .config
                .sections
                .deployment_catalog
                .model_group_alias,
        )
    }
}
