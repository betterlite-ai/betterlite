use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use secrecy::ExposeSecret as _;

use crate::auth_end_users::object::EndUserRequest;
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_model_budgets::end_user::{EndUserParams, apply_end_user_limits};
use crate::auth_prefetch::fill::identity_cache_keys;

use super::errors;
use super::ports::EndUserSourceError;
use super::request::{CachedSessionDependencies, CachedSessionRequest};

pub(super) async fn resolved_id(
    deps: &CachedSessionDependencies<'_>,
    request: &CachedSessionRequest<'_>,
) -> Result<Option<String>, Box<AuthFailure>> {
    // resolve_and_validate_end_user_id sits outside the enrichment try, so its failure reaches the handler
    deps.end_user_ids
        .resolve_end_user_id(request.raw_end_user_id)
        .await
        .map_err(|error| Box::new(errors::other(error.to_string())))
}

// _identity_cache_keys with valid_token's value at this point, before the cache or blob resolution
pub(super) async fn prefetch(
    deps: &CachedSessionDependencies<'_>,
    request: &CachedSessionRequest<'_>,
    end_user_id: Option<&str>,
) {
    if !deps.has_database {
        return;
    }
    let keys = identity_cache_keys(
        request.api_key.expose_secret(),
        end_user_id,
        request.resolved_token.is_some(),
    );
    if let Err(error) = deps.prefetch.prefetch(&keys).await {
        tracing::debug!(error = %error, "the identity prefetch failed");
    }
}

pub(super) async fn enrich(
    deps: &CachedSessionDependencies<'_>,
    end_user_id: Option<&str>,
) -> Result<(EndUserParams, Option<LiteLLMEndUserTable>), Box<AuthFailure>> {
    let mut params = EndUserParams::default();
    let Some(id) = end_user_id.filter(|id| !id.is_empty()) else {
        return Ok((params, None));
    };
    params.end_user_id = Some(id.to_owned());
    let object = load(deps, id, &mut params).await?;
    Ok((params, object))
}

async fn load(
    deps: &CachedSessionDependencies<'_>,
    id: &str,
    params: &mut EndUserParams,
) -> Result<Option<LiteLLMEndUserTable>, Box<AuthFailure>> {
    let request = EndUserRequest {
        end_user_id: Some(id),
        key_end_user_budget_id: None,
        token_end_user_max_budget: None,
    };
    match deps.end_users.end_user_object(&request).await {
        Ok(Some(object)) => {
            apply_object(params, id, &object);
            return Ok(Some(object));
        }
        Ok(None) => {}
        Err(error) => return swallow(error),
    }
    if deps.max_end_user_budget_id.is_none() {
        return Ok(None);
    }
    match deps.end_users.default_end_user_budget().await {
        Ok(Some(budget)) => {
            apply_end_user_limits(params, &budget, Some(id));
            Ok(None)
        }
        Ok(None) => Ok(None),
        Err(error) => swallow(error),
    }
}

fn apply_object(params: &mut EndUserParams, id: &str, object: &LiteLLMEndUserTable) {
    params
        .allowed_model_region
        .clone_from(&object.allowed_model_region);
    if let Some(budget) = object.litellm_budget_table.as_ref() {
        apply_end_user_limits(params, budget, Some(id));
    }
}

fn swallow(error: EndUserSourceError) -> Result<Option<LiteLLMEndUserTable>, Box<AuthFailure>> {
    match error {
        EndUserSourceError::BudgetExceeded {
            message,
            status_code,
            llm_provider,
        } => Err(Box::new(AuthFailure::BudgetExceeded {
            message,
            status_code,
            llm_provider,
        })),
        EndUserSourceError::Lookup(source) => {
            tracing::debug!(error = %source, "the end user lookup failed");
            Ok(None)
        }
    }
}
