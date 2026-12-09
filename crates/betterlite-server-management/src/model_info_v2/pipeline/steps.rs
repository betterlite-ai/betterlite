use std::collections::BTreeSet;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use crate::model_info_v1::public_name::filter_allowed_rows;
use crate::model_info_v2::error::ModelInfoV2Error;
use crate::model_info_v2::overlay::{ConfigOverlayPort, ConfigOverlayPortError};
use crate::model_info_v2::pipeline::{Effects, Page, Query, Request, SearchCall};

// The body the empty-router branch answers before the database, the config reload and the sort validation run.
pub(super) const fn empty_page(query: &Query) -> Page {
    Page {
        data: Vec::new(),
        total_count: 0,
        current_page: query.page,
        total_pages: 0,
        size: query.size,
    }
}

// proxy_config.get_config: a failed reload is a 503, and a reload that answers no config is a 500.
pub(super) async fn reload_config(overlay: &dyn ConfigOverlayPort) -> Result<(), ModelInfoV2Error> {
    overlay.reload_config().await.map_err(|error| match error {
        ConfigOverlayPortError::DatabaseUnavailable => ModelInfoV2Error::DatabaseUnavailable,
        ConfigOverlayPortError::Reload | ConfigOverlayPortError::PassThrough => {
            ModelInfoV2Error::Internal(error.to_string())
        }
    })
}

// The modelId branch bypasses the model-name filter; every other call filters by name and then searches.
pub(super) async fn initial_models(
    router_models: Vec<JsonObject>,
    request: &Request<'_>,
    effects: &dyn Effects,
) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
    let query = request.query;
    if let Some(model_id) = query.model_id.as_deref() {
        return effects.by_id(model_id, query.search.as_deref()).await;
    }
    let mut models = router_models;
    if let Some(name) = &query.model {
        let allowed = BTreeSet::from([name.clone()]);
        models = filter_allowed_rows(models, Some(&allowed));
    }
    effects
        .search(
            models,
            request.caller,
            &SearchCall {
                search: query.search.as_deref().unwrap_or(""),
                page: query.page,
                size: query.size,
                sort_by: query.sort_by.as_deref(),
                model_name: query.model.as_deref(),
            },
        )
        .await
}

// _enrich_model_info_with_litellm_data on every row, before the teamId filter reads what it added.
pub(super) async fn enrich_all(
    models: Vec<JsonObject>,
    debug: bool,
    effects: &dyn Effects,
) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
    let mut enriched = Vec::with_capacity(models.len());
    for model in models {
        enriched.push(effects.enrich(model, debug).await?);
    }
    Ok(enriched)
}

// sortBy is validated only when it is truthy, and an empty sortOrder sorts ascending.
pub(super) fn sorted(
    models: Vec<JsonObject>,
    query: &Query,
    effects: &dyn Effects,
) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
    let Some(sort_by) = query.sort_by.as_deref().filter(|text| !text.is_empty()) else {
        return Ok(models);
    };
    let order = validated_order(query.sort_order.as_deref())?;
    Ok(effects.sort(models, sort_by, order))
}

fn validated_order(sort_order: Option<&str>) -> Result<Option<&str>, ModelInfoV2Error> {
    let Some(value) = sort_order.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    if value.eq_ignore_ascii_case("asc") || value.eq_ignore_ascii_case("desc") {
        return Ok(Some(value));
    }
    Err(ModelInfoV2Error::sort_order_invalid(value))
}

pub(super) fn trimmed_team_id(query: &Query) -> Option<String> {
    query
        .team_id
        .as_deref()
        .map(str::trim)
        .filter(|team| !team.is_empty())
        .map(str::to_owned)
}

pub(super) fn page_body(page: Page) -> JsonObject {
    let mut body = JsonObject::new();
    let rows = page.data.into_iter().map(Json::Object).collect();
    body.insert("data".to_owned(), Json::List(rows));
    let counts = [
        ("total_count", page.total_count),
        ("current_page", page.current_page),
        ("total_pages", page.total_pages),
        ("size", page.size),
    ];
    for (key, value) in counts {
        body.insert(key.to_owned(), Json::Number(Number::from(value)));
    }
    body
}
