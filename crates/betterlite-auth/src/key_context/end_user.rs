use async_trait::async_trait;
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::identity_rows::end_user::{LiteLLMEndUserTable, Region};
use betterlite_error::error::details::BudgetExceededDetails;

use crate::auth_end_users::check::EndUserBudgetExceeded;
use crate::auth_end_users::defaults::KeyEndUserDefaults;
use crate::auth_end_users::object::EndUserRequest;
use crate::auth_model_budgets::end_user::{
    EndUserParams, apply_end_user_limits, update_end_user_token,
};
use crate::resolved_key::auth::UserAPIKeyAuth;

// The exceptions get_end_user_object and resolve_default_end_user_budget can raise, split the way the caller catches them.
#[derive(Debug, thiserror::Error)]
pub enum EnrichmentError {
    #[error("{}", .details.message.as_deref().unwrap_or("end-user budget exceeded"))]
    BudgetExceeded { details: Box<BudgetExceededDetails> },
    #[error("{message}")]
    Other { message: String },
}

// B739's two reads, behind a port so the database, cache and registry stay outside this algorithm.
#[async_trait]
pub trait EndUserSource: Send + Sync {
    async fn end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EnrichmentError>;

    async fn default_budget(
        &self,
        key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<LiteLLMBudgetTable>, EnrichmentError>;
}

pub struct EndUserEnrichment<'request> {
    pub token: &'request mut UserAPIKeyAuth,
    pub source: &'request dyn EndUserSource,
    pub max_end_user_budget_id: Option<&'request str>,
}

pub async fn lookup_end_user_and_budget(
    input: EndUserEnrichment<'_>,
) -> Result<Option<LiteLLMEndUserTable>, EndUserBudgetExceeded> {
    let EndUserEnrichment {
        token,
        source,
        max_end_user_budget_id,
    } = input;
    let key_budget_id = KeyEndUserDefaults::of_key(token).key_end_user_budget_id;
    let request = EndUserRequest {
        end_user_id: token.view.end_user_id.as_deref(),
        key_end_user_budget_id: key_budget_id.as_deref(),
        token_end_user_max_budget: token.view.end_user_max_budget,
    };
    let found = match source.end_user_object(&request).await {
        Ok(found) => found,
        Err(error) => return swallowed(error),
    };
    if let Some(end_user) = found {
        apply_limits(
            token,
            end_user.allowed_model_region.clone(),
            end_user.litellm_budget_table.as_ref(),
        );
        return Ok(Some(end_user));
    }
    if key_budget_id.is_none() && max_end_user_budget_id.is_none() {
        return Ok(None);
    }
    match source.default_budget(key_budget_id.as_deref()).await {
        Ok(Some(budget)) => {
            apply_limits(token, None, Some(&budget));
            // a ceiling the token already carries, even zero, is not replaced by the default budget's
            if token.view.end_user_max_budget.is_none() {
                token.view.end_user_max_budget = budget.max_budget;
            }
            Ok(None)
        }
        Ok(None) => Ok(None),
        Err(error) => swallowed(error),
    }
}

fn apply_limits(
    token: &mut UserAPIKeyAuth,
    region: Option<Region>,
    budget: Option<&LiteLLMBudgetTable>,
) {
    let mut params = EndUserParams {
        end_user_id: token.view.end_user_id.clone(),
        end_user_tpm_limit: None,
        end_user_rpm_limit: None,
        end_user_tpd_limit: None,
        end_user_max_budget: None,
        end_user_model_max_budget: None,
        allowed_model_region: region,
    };
    if let Some(budget_row) = budget {
        // LiteLLM logs an absent id as "", never as a missing field
        let logged = params.end_user_id.clone().unwrap_or_default();
        apply_end_user_limits(&mut params, budget_row, Some(&logged));
    }
    update_end_user_token(token, &params);
}

fn swallowed(error: EnrichmentError) -> Result<Option<LiteLLMEndUserTable>, EndUserBudgetExceeded> {
    match error {
        EnrichmentError::BudgetExceeded { details } => Err(EndUserBudgetExceeded { details }),
        EnrichmentError::Other { message } => {
            tracing::debug!("Unable to find user in db. Error - {message}");
            Ok(None)
        }
    }
}
