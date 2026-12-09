use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::discovery::{
    CatalogSnapshot, get_discovered_model_info,
};
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_info_scope::compose::{
    ScopeCaller, non_admin_all_models, read_caller_rows, read_user_models,
};
use betterlite_server_management::model_info_scope::error::ScopeDetail as ManagementScopeDetail;
use betterlite_server_management::model_info_scope::error::ScopeError as ManagementScopeError;
use betterlite_server_management::model_info_scope::postgres::PostgresScopeReads as ManagementScopeReads;
use betterlite_server_management::model_info_v2::error::ModelInfoV2Error;
use betterlite_server_management::model_info_v2::pipeline::{
    Effects, InfoFilters, Page, PageCall, SearchCall,
};
use betterlite_server_mcp::agent_endpoints::agent_models::{agent_model_infos, json_row};
use futures_util::FutureExt as _;

use super::world::RequestWorld;
use crate::health_access_and_connections::visibility::HealthRouter;
use crate::model_info_search::enrich::{
    EnrichContext, ModelInfoCatalog, RouterSource, enrich_model_info,
};
use crate::model_info_search::filters::matches_model_info_filters;
use crate::model_info_search::paginate::paginate_models;
use crate::model_info_search::postgres::PostgresSearchDatabase;
use crate::model_info_search::search::{SearchOptions, SearchSources, apply_search_filter};
use crate::model_info_search::sort::sort_models;
use crate::model_team_scope::error::ScopeDetail as TeamScopeDetail;
use crate::model_team_scope::error::ScopeError as TeamScopeError;
use crate::model_team_scope::filter::filter_models_by_team_id;
use crate::model_team_scope::lookup::find_model_by_id;
use crate::routes::model_info_shared::spec_of_row;
use crate::team_access::caller::TeamCaller;

#[async_trait]
impl ModelInfoCatalog for RequestWorld {
    async fn model_info(&self, model: &str, provider: Option<&str>) -> Option<JsonObject> {
        let router = self.world.router.as_ref()?;
        router.model_info(model, provider)
    }
}

impl RouterSource for RequestWorld {
    fn async_client_name(&self, _model_id: Option<&str>) -> Option<String> {
        // LiteLLM writes str() of a cached Python client here, an object repr docs/compatibility.md leaves out
        None
    }

    fn discovered_model_info(&self, model_id: Option<&str>) -> JsonObject {
        let Some(router) = &self.world.router else {
            return JsonObject::new();
        };
        let catalog = router.catalog_snapshot();
        let snapshot = CatalogSnapshot { catalog: &catalog };
        get_discovered_model_info(&snapshot, &router.discovery, model_id)
    }
}

fn management_scope_error(error: &ManagementScopeError) -> ModelInfoV2Error {
    let status = error.status_code();
    match error.detail() {
        ManagementScopeDetail::Error { error: message } => ModelInfoV2Error::error(status, message),
        ManagementScopeDetail::Message(message) => ModelInfoV2Error::message(status, message),
    }
}

fn team_scope_error(error: &TeamScopeError) -> ModelInfoV2Error {
    let status = error.status_code();
    match error.detail() {
        TeamScopeDetail::Error { error: message } => ModelInfoV2Error::error(status, message),
        TeamScopeDetail::Message(message) => ModelInfoV2Error::message(status, message),
    }
}

// Which stored-row read a scope pass runs, and the access rule it keeps the rows with.
enum ScopePass {
    UserModels,
    CallerRows,
}

// The rows a scope pass keeps, converted back to the handler's JSON.
type ScopeRows = Result<Vec<JsonObject>, ModelInfoV2Error>;

// The caller's scope inputs over the proxy's store, answered as a missing database before any read.
fn scope_inputs<'view>(
    view: &'view RequestWorld,
    caller: &UserAPIKeyAuth,
) -> Result<(ManagementScopeReads<'view>, ScopeCaller), ModelInfoV2Error> {
    let Some(client) = view.world.client() else {
        return Err(ModelInfoV2Error::database_not_connected());
    };
    let scope_caller =
        ScopeCaller::from_auth(caller).map_err(|error| management_scope_error(&error))?;
    Ok((ManagementScopeReads { client }, scope_caller))
}

fn loaded_router(view: &RequestWorld) -> Result<&ProxyRouter, ModelInfoV2Error> {
    let router = view.world.router.as_deref().ok_or_else(|| {
        ModelInfoV2Error::Internal("the model info router is not loaded".to_owned())
    })?;
    Ok(router)
}

async fn scope(
    view: &RequestWorld,
    pass: ScopePass,
    models: Vec<JsonObject>,
    caller: &UserAPIKeyAuth,
) -> ScopeRows {
    let router = loaded_router(view)?;
    let (reads, scope_caller) = scope_inputs(view, caller)?;
    let specs = models
        .iter()
        .map(spec_of_row)
        .collect::<Result<Vec<_>, _>>()?;
    // the catalog lookup borrows a snapshot and its provider closure is not Send, so each arm reads it after its await
    let scoped = match pass {
        ScopePass::UserModels => {
            let stored = read_user_models(specs, &scope_caller, Some(&reads))
                .await
                .map_err(|error| management_scope_error(&error))?;
            let snapshot = router.catalog_snapshot();
            let queries = router.catalog_queries(&snapshot);
            non_admin_all_models(stored, &queries.lookup)
                .map_err(|error| management_scope_error(&error))?
        }
        ScopePass::CallerRows => {
            let rows = read_caller_rows(&scope_caller, &reads)
                .await
                .map_err(|error| management_scope_error(&error))?;
            let snapshot = router.catalog_snapshot();
            let queries = router.catalog_queries(&snapshot);
            scope_caller
                .accessible_models(specs, true, rows, (&queries.lookup, queries.access_groups))
                .map_err(|error| management_scope_error(&error))?
        }
    };
    Ok(scoped.iter().map(DeploymentSpec::to_json).collect())
}

#[async_trait]
impl Effects for RequestWorld {
    fn database_connected(&self) -> bool {
        self.world.store.is_some()
    }

    async fn by_id(
        &self,
        model_id: &str,
        search: Option<&str>,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        let reads = self.world.team_reads();
        let router = self
            .world
            .router
            .as_deref()
            .map(|router| -> &dyn HealthRouter { router });
        let decryption = self.world.decryption(&self.tasks);
        let (models, _count) = find_model_by_id(model_id, search, router, &reads, &decryption)
            .await
            .map_err(|error| team_scope_error(&error))?;
        Ok(models)
    }

    async fn search(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
        call: &SearchCall<'_>,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        let database = PostgresSearchDatabase {
            client: self.world.client(),
        };
        let reads = self.world.team_reads();
        let decrypt = self.world.decryption(&self.tasks);
        let team_caller = TeamCaller::try_from(caller).ok();
        let sources = SearchSources {
            database: &database,
            decrypt: &decrypt,
            reads: Some(&reads),
            caller: team_caller.as_ref(),
        };
        let options = SearchOptions {
            page: call.page,
            size: call.size,
            sort_by: call.sort_by,
            model_name: call.model_name,
        };
        let outcome = apply_search_filter(&models, call.search, Some(&sources), &options).await;
        // the search count is dropped: the handler overwrites it with the materialized length after the filters
        Ok(outcome.models)
    }

    async fn user_models_only(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        scope(self, ScopePass::UserModels, models, caller).await
    }

    async fn team_and_direct(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        scope(self, ScopePass::CallerRows, models, caller).await
    }

    async fn enrich(&self, model: JsonObject, debug: bool) -> Result<JsonObject, ModelInfoV2Error> {
        let router = loaded_router(self)?;
        let enriched = {
            let registry = router
                .registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let context = EnrichContext {
                registry: &registry,
                catalog: self,
                router: Some(self),
            };
            let answer = enrich_model_info(&model, debug, &context).now_or_never();
            // significant_drop_tightening cannot see that the context borrows the guard through the call
            drop(registry);
            answer
        };
        let Some(result) = enriched else {
            return Err(ModelInfoV2Error::Internal(
                "the model info enrichment did not finish synchronously".to_owned(),
            ));
        };
        result.map_err(|error| ModelInfoV2Error::Internal(error.to_string()))
    }

    async fn filter_by_team(
        &self,
        models: Vec<JsonObject>,
        team_id: &str,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        let reads = self.world.team_reads();
        let team_caller = TeamCaller::try_from(caller).ok();
        let router = self
            .world
            .router
            .as_deref()
            .map(|router| -> &dyn HealthRouter { router });
        filter_models_by_team_id(&models, team_id, &reads, router, team_caller.as_ref())
            .await
            .map_err(|error| team_scope_error(&error))
    }

    fn sort(
        &self,
        models: Vec<JsonObject>,
        sort_by: &str,
        sort_order: Option<&str>,
    ) -> Vec<JsonObject> {
        sort_models(&models, Some(sort_by), sort_order)
    }

    async fn agent_rows(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
    ) -> Vec<JsonObject> {
        let Some(agents) = self.agents.as_ref() else {
            return models;
        };
        let infos =
            agent_model_infos(agents.access.as_ref(), agents.registry.as_ref(), caller).await;
        models
            .into_iter()
            .chain(infos.into_iter().map(json_row))
            .collect()
    }

    fn info_filters(&self, models: Vec<JsonObject>, filters: &InfoFilters<'_>) -> Vec<JsonObject> {
        models
            .into_iter()
            .filter(|model| {
                matches_model_info_filters(
                    model,
                    Some(filters.exclude_auto_routers),
                    filters.access_group,
                    Some(filters.wildcard_only),
                )
            })
            .collect()
    }

    fn paginate(&self, models: Vec<JsonObject>, call: &PageCall<'_>) -> Page {
        let paginated = paginate_models(
            &models,
            call.page,
            call.size,
            Some(call.total_count),
            call.search,
        );
        Page {
            data: paginated.data,
            total_count: paginated.total_count,
            current_page: paginated.current_page,
            total_pages: paginated.total_pages,
            size: paginated.size,
        }
    }
}
