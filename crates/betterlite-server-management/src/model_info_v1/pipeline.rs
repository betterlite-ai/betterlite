use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;

use crate::model_info_v1::error::ModelInfoError;
use crate::model_info_v1::error::{MODEL_LIST_MISSING, ROUTER_MISSING};
use crate::model_info_v1::public_name::{filter_allowed_rows, translate_for_response};

mod listing;
pub mod rows;

use listing::{servable_rows, translated_models, visible_models};

// llm_model_list and llm_router are module globals that are None until the config or database fills them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loaded {
    pub model_list: bool,
    pub router: bool,
}

// The FastAPI query parameters after the handler's non-bool normalization.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub include_team_models: bool,
    pub team_id: Option<String>,
    pub healthy_only: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub infer_model_from_keys: bool,
}

// What every branch reads about the caller and the request, bundled to keep the entry points inside the argument budget.
pub struct Request<'caller> {
    pub caller: &'caller UserAPIKeyAuth,
    pub query: &'caller Query,
    pub settings: Settings,
    // litellm.models_by_provider as the server keeps it for its auth model lists, grown over every cost map it loaded
    pub provider_models: &'caller BTreeMap<ProviderId, Vec<String>>,
}

// The collaborators outside the pipeline's own selection order; each is its owner's behavior, injected so tests and the helper can stand in.
#[async_trait]
pub trait Effects: Send + Sync {
    async fn enrich(&self, model: JsonObject) -> Result<JsonObject, ModelInfoError>;
    async fn scope(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
        visible_only: bool,
    ) -> Result<Vec<JsonObject>, ModelInfoError>;
    async fn without_foreign_byok(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoError>;
    async fn filter_by_team(
        &self,
        models: Vec<JsonObject>,
        team_id: &str,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoError>;
    async fn hidden_unhealthy(
        &self,
        healthy_only: bool,
    ) -> Result<BTreeSet<String>, ModelInfoError>;
    async fn hidden_by_callbacks(
        &self,
        caller: &UserAPIKeyAuth,
        names: &[String],
    ) -> Result<BTreeSet<String>, ModelInfoError>;
    async fn row_hidden_by_callbacks(
        &self,
        caller: &UserAPIKeyAuth,
        row: &JsonObject,
    ) -> Result<bool, ModelInfoError>;
    async fn redact(&self, deployment: JsonObject) -> Result<JsonObject, ModelInfoError>;
    fn database_connected(&self) -> bool;
}

fn require_loaded(loaded: Loaded) -> Result<(), ModelInfoError> {
    if !loaded.model_list {
        return Err(ModelInfoError::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            MODEL_LIST_MISSING,
        ));
    }
    if !loaded.router {
        return Err(ModelInfoError::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            ROUTER_MISSING,
        ));
    }
    Ok(())
}

fn trimmed_team_id(query: &Query) -> Option<String> {
    query
        .team_id
        .as_deref()
        .map(str::trim)
        .filter(|team| !team.is_empty())
        .map(str::to_owned)
}

fn require_database(query: &Query, effects: &dyn Effects) -> Result<(), ModelInfoError> {
    if (query.include_team_models || trimmed_team_id(query).is_some())
        && !effects.database_connected()
    {
        return Err(ModelInfoError::database_not_connected());
    }
    Ok(())
}

fn response(data: Json) -> JsonObject {
    let mut body = JsonObject::new();
    body.insert("data".to_owned(), data);
    body
}

// model_info_v1's listing branch, in LiteLLM's order.
pub async fn list(
    loaded: Loaded,
    rows: Vec<JsonObject>,
    aliases: Vec<JsonObject>,
    request: &Request<'_>,
    effects: &dyn Effects,
) -> Result<JsonObject, ModelInfoError> {
    require_loaded(loaded)?;
    require_database(request.query, effects)?;
    let mut all_models = rows;
    all_models.extend(aliases);
    let (allowed, expanded) = visible_models(&all_models, request)?;
    let mut models = filter_allowed_rows(expanded, allowed.as_ref());
    models = effects.without_foreign_byok(models, request.caller).await?;
    if effects.database_connected() {
        models = effects
            .scope(models, request.caller, request.query.include_team_models)
            .await?;
    }
    let mut translated = translated_models(models, effects).await?;
    if let Some(team_id) = trimmed_team_id(request.query)
        && effects.database_connected()
    {
        translated = effects
            .filter_by_team(translated, &team_id, request.caller)
            .await?;
    }
    let servable = servable_rows(translated, request.caller, request.query, effects).await?;
    Ok(response(Json::List(
        servable.into_iter().map(Json::Object).collect(),
    )))
}

// model_info_v1's litellm_model_id branch: one router row, still subject to the listing callbacks and the database options.
pub async fn by_id(
    loaded: Loaded,
    row: Option<JsonObject>,
    model_id: &str,
    request: &Request<'_>,
    effects: &dyn Effects,
) -> Result<JsonObject, ModelInfoError> {
    require_loaded(loaded)?;
    require_database(request.query, effects)?;
    let Some(found) = row else {
        return Err(ModelInfoError::model_not_found(model_id));
    };
    if effects
        .row_hidden_by_callbacks(request.caller, &found)
        .await?
    {
        return Err(ModelInfoError::model_not_found(model_id));
    }
    let enriched = effects.enrich(found).await?;
    let mut models = vec![translate_for_response(&enriched)];
    if effects.database_connected() {
        models = effects
            .scope(models, request.caller, request.query.include_team_models)
            .await?;
        if let Some(team_id) = trimmed_team_id(request.query) {
            models = effects
                .filter_by_team(models, &team_id, request.caller)
                .await?;
        }
    }
    Ok(response(Json::List(
        models.into_iter().map(Json::Object).collect(),
    )))
}

// model_info_v1's user_model branch, which answers before the router and database checks run.
pub async fn user_model(
    model: &str,
    metadata: JsonObject,
    new_id: fn() -> String,
    effects: &dyn Effects,
) -> Result<JsonObject, ModelInfoError> {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    let deployment =
        DeploymentSpec::new("*".to_owned(), params, metadata, JsonObject::new(), new_id).map_err(
            |error| ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
        )?;
    let redacted = effects.redact(deployment.to_json()).await?;
    Ok(response(Json::Object(redacted)))
}
