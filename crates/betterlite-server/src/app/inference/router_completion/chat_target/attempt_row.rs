use betterlite_config::types::ModelDeployment;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;

use super::super::identity::r#override;
use super::{ChatTarget, EntrySections, RowError, row_error};
use crate::app::inference::default_keys::AttemptContext;

// Only the original row distinguishes configured credentials from the environment defaults filled at startup.
pub(super) fn startup_attempt(
    target: &ChatTarget,
    found: &ChatDeployment,
    request: &RequestMap,
    original: Option<&(ModelDeployment, EntrySections)>,
    context: Option<&AttemptContext<'_>>,
) -> Result<ChatDeployment, CallError> {
    let mut picked = r#override::for_attempt(found, request)?;
    let (Some(inputs), Some(resolution)) = (original, context) else {
        return Ok(picked);
    };
    let (mut row, mut sections) = inputs.clone();
    let provider = if azure_override(request) {
        Some("azure")
    } else {
        text(request, "custom_llm_provider")
    };
    if let Some(name) = provider {
        name.clone_into(sections.custom_llm_provider.get_or_insert_default());
    }
    if let Some(Json::Bool(given)) = request.get("use_xai_oauth") {
        sections.use_xai_oauth = *given;
    }
    row.litellm_params.model = Some(picked.litellm_model.clone());
    if let Some(Json::Text(_)) = request.get("api_key") {
        row.litellm_params.api_key = picked.api_key.take();
    }
    let fresh = target
        .rows
        .resolve_sections(&row, sections, resolution)
        .map_err(|error| row_error(&target.client, &row.model_name, error, true))?;
    picked.provider = fresh.provider;
    picked.use_xai_oauth = fresh.use_xai_oauth;
    picked.api_key = fresh.api_key;
    picked.organization = fresh.organization;
    // The validated base has already lost its query and userinfo. Keep both with their new endpoint.
    picked.api_base = fresh.api_base;
    picked.endpoint = fresh.endpoint;
    picked.authorization = fresh.authorization;
    Ok(picked)
}

pub(in crate::app::inference) fn azure_override(request: &RequestMap) -> bool {
    matches!(request.get("azure"), Some(Json::Bool(true)))
        || text(request, "deployment_id").is_some()
}

pub(super) fn resolve_row(
    target: &ChatTarget,
    row: &ModelDeployment,
    params: &RequestMap,
    context: Option<&AttemptContext<'_>>,
) -> Result<ChatDeployment, RowError> {
    let rows = &target.rows;
    context.map_or_else(
        || rows.resolve(row, params),
        |resolution| {
            let sections = EntrySections::of_row(params, &rows.environment)?;
            rows.resolve_sections(row, sections, resolution)
        },
    )
}
