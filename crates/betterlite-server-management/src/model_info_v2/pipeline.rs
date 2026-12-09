use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;

use crate::model_info_v1::public_name::translate_for_response;
use crate::model_info_v2::error::ModelInfoV2Error;
use crate::model_info_v2::overlay::ConfigOverlayPort;

use self::steps::{
    empty_page, enrich_all, initial_models, page_body, reload_config, sorted, trimmed_team_id,
};

mod steps;

// clippy's max-struct-bools counts plain bools, so the wire flags share the alias the other crates use
pub type QueryFlag = bool;

// The FastAPI query parameters of GET /v2/model/info.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub model: Option<String>,
    pub user_models_only: QueryFlag,
    pub include_team_models: QueryFlag,
    pub debug: QueryFlag,
    pub page: i64,
    pub size: i64,
    pub search: Option<String>,
    pub model_id: Option<String>,
    pub team_id: Option<String>,
    pub sort_by: Option<String>,
    pub sort_order: String,
    pub exclude_auto_routers: QueryFlag,
    pub access_group: Option<String>,
    pub wildcard_only: QueryFlag,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            model: None,
            user_models_only: false,
            include_team_models: false,
            debug: false,
            page: 1,
            size: 50,
            search: None,
            model_id: None,
            team_id: None,
            sort_by: None,
            sort_order: "asc".to_owned(),
            exclude_auto_routers: false,
            access_group: None,
            wildcard_only: false,
        }
    }
}

// What every branch reads about the caller and the request, bundled to keep the entry point inside the argument budget.
pub struct Request<'caller> {
    pub caller: &'caller UserAPIKeyAuth,
    pub query: &'caller Query,
}

// _apply_search_filter_to_models' inputs besides the rows and the caller.
pub struct SearchCall<'query> {
    pub search: &'query str,
    pub page: i64,
    pub size: i64,
    pub sort_by: Option<&'query str>,
    pub model_name: Option<&'query str>,
}

// _matches_model_info_filters' flags.
pub struct InfoFilters<'query> {
    pub exclude_auto_routers: bool,
    pub access_group: Option<&'query str>,
    pub wildcard_only: bool,
}

// _paginate_models_response's inputs.
pub struct PageCall<'query> {
    pub page: i64,
    pub size: i64,
    pub total_count: i64,
    pub search: Option<&'query str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub data: Vec<JsonObject>,
    pub total_count: i64,
    pub current_page: i64,
    pub total_pages: i64,
    pub size: i64,
}

// The collaborators outside the pipeline's own order; each is its owner's behavior, injected so tests and the route can stand in.
#[async_trait]
pub trait Effects: Send + Sync {
    fn database_connected(&self) -> bool;

    async fn by_id(
        &self,
        model_id: &str,
        search: Option<&str>,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error>;

    async fn search(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
        call: &SearchCall<'_>,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error>;

    async fn user_models_only(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error>;

    async fn team_and_direct(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error>;

    async fn enrich(&self, model: JsonObject, debug: bool) -> Result<JsonObject, ModelInfoV2Error>;

    async fn filter_by_team(
        &self,
        models: Vec<JsonObject>,
        team_id: &str,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error>;

    fn sort(
        &self,
        models: Vec<JsonObject>,
        sort_by: &str,
        sort_order: Option<&str>,
    ) -> Vec<JsonObject>;

    // append_agents_to_model_info, called after the sort and before the filters
    async fn agent_rows(&self, models: Vec<JsonObject>, caller: &UserAPIKeyAuth)
    -> Vec<JsonObject>;

    fn info_filters(&self, models: Vec<JsonObject>, filters: &InfoFilters<'_>) -> Vec<JsonObject>;

    fn paginate(&self, models: Vec<JsonObject>, call: &PageCall<'_>) -> Page;
}

// model_info_v2's handler, in LiteLLM's order.
pub async fn list(
    router_models: Vec<JsonObject>,
    request: &Request<'_>,
    effects: &dyn Effects,
    overlay: &dyn ConfigOverlayPort,
) -> Result<JsonObject, ModelInfoV2Error> {
    if router_models.is_empty() {
        return Ok(page_body(empty_page(request.query)));
    }
    if !effects.database_connected() {
        return Err(ModelInfoV2Error::database_not_connected());
    }
    reload_config(overlay).await?;
    let mut models = initial_models(router_models, request, effects).await?;
    if request.query.user_models_only {
        models = effects.user_models_only(models, request.caller).await?;
    }
    if request.query.include_team_models {
        models = effects.team_and_direct(models, request.caller).await?;
    }
    models = enrich_all(models, request.query.debug, effects).await?;
    if let Some(team_id) = trimmed_team_id(request.query) {
        models = effects
            .filter_by_team(models, &team_id, request.caller)
            .await?;
    }
    models = sorted(models, request.query, effects)?;
    models = effects.agent_rows(models, request.caller).await;
    models = effects.info_filters(
        models,
        &InfoFilters {
            exclude_auto_routers: request.query.exclude_auto_routers,
            access_group: request.query.access_group.as_deref(),
            wildcard_only: request.query.wildcard_only,
        },
    );
    // Every earlier count is overwritten by the materialized length after the filters, as LiteLLM does after the agent rows.
    let translated = models.iter().map(translate_for_response).collect();
    let call = PageCall {
        page: request.query.page,
        size: request.query.size,
        total_count: i64::try_from(models.len()).unwrap_or(i64::MAX),
        search: request.query.search.as_deref(),
    };
    Ok(page_body(effects.paginate(translated, &call)))
}
