use axum::body::Bytes;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::database_reencryption::DEFAULT_RECURSE_DEPTH;
use betterlite_core::api::cursor_responses_compat::CursorResponsesCompatInput;
use betterlite_prompts::arguments::json::Json;
use std::sync::{Arc, PoisonError};

use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_model_budgets::{
    ModelBudgetRule, ModelBudgetStageInput, SharedViews, prefetch,
};
use crate::error_body::denial_response;
use crate::state::ServerState;

// The generic stage only runs a supplied rule. The resolved key is available here after auth.
pub(super) async fn admit(
    state: &ServerState,
    parts: &Parts,
    bytes: &Bytes,
    input: &mut CursorResponsesCompatInput,
) -> Result<(), Box<Response>> {
    let (Some(context), Some(key), Some(Json::Text(model))) = (
        parts.extensions.get::<AuthContext>(),
        parts.extensions.get::<UserAPIKeyAuth>(),
        input.body.get("model"),
    ) else {
        return Ok(());
    };
    let slot = &state.auth_model_budgets;
    let rule = ModelBudgetRule {
        auth: Some(key.clone()),
        model_name: Some(model.clone()),
        models: vec![model.clone()],
        user_limiter: slot.user_limiter.clone(),
        team_limiter: slot.team_limiter.clone(),
        key_limiter: slot.key_limiter.clone(),
        global_model_aliases: state.config.sections.pre_call.model_alias_map.clone(),
        max_recurse_depth: DEFAULT_RECURSE_DEPTH,
        path_params: None,
    };
    let budget = ModelBudgetStageInput {
        context: context.clone(),
        rule: Arc::new(rule),
        settings: Arc::clone(&slot.settings),
        body: Some(bytes.clone()),
        views: SharedViews::default(),
    };
    if let Err(mut error) = Box::pin(prefetch(&budget)).await {
        if error.error_type == "budget_exceeded" {
            error.message = format!("exceeded budget for model={model}");
        }
        return Err(Box::new(denial_response(&error)));
    }
    apply_fallback(&budget.views, input);
    Ok(())
}

fn apply_fallback(shared: &SharedViews, input: &mut CursorResponsesCompatInput) {
    let views = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
    let fallback = views.as_ref().and_then(|view| view.parsed_body.clone());
    drop(views);
    if let Some(body) = fallback
        && let Some(name) = body.visible().get("model").and_then(|value| value.as_str())
    {
        input
            .body
            .insert("model".to_owned(), Json::Text(name.to_owned()));
    }
}
