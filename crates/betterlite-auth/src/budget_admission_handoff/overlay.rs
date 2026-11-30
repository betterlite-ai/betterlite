use async_trait::async_trait;
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;

use crate::auth_cache::payload::PayloadError;
use crate::auth_end_users::cache::EndUserCache;
use crate::auth_end_users::defaults::{DefaultBudgetLookup, key_end_user_budget_id};
use crate::auth_end_users::rows::BudgetRows;
use crate::resolved_key::auth::UserAPIKeyAuth;

// B739's resolve_default_end_user_budget, behind the port the overlay reads when no end-user row exists
#[async_trait]
pub trait KeyDefaultBudgetSource: Send + Sync {
    async fn key_default_budget(
        &self,
        key_end_user_budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, PayloadError>;
}

// the key's default budget first and the proxy-wide default second, exactly as resolve_default_budget reads them
#[async_trait]
impl<Rows, Cache> KeyDefaultBudgetSource for DefaultBudgetLookup<'_, Rows, Cache>
where
    Rows: BudgetRows + ?Sized,
    Cache: EndUserCache + Send + Sync + ?Sized,
{
    async fn key_default_budget(
        &self,
        key_end_user_budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, PayloadError> {
        self.resolve_default_budget(Some(key_end_user_budget_id))
            .await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OverlayError {
    #[error("the default end-user budget could not be read")]
    Budget(#[from] PayloadError),
}

// the builder's condition: `if end_user_id and key_end_user_budget_id is not None`, and the custom-auth caps flag
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyDefaultBudgetGate {
    pub budget_id: String,
    pub keep_token_limits: bool,
}

#[must_use]
pub fn key_default_budget_gate(token: &UserAPIKeyAuth) -> Option<KeyDefaultBudgetGate> {
    if token.view.end_user_id.is_none() {
        return None;
    }
    let budget_id = key_end_user_budget_id(Some(&token.view.token.metadata))?;
    Some(KeyDefaultBudgetGate {
        budget_id: budget_id.to_owned(),
        keep_token_limits: token.extra.provenance.authenticated_by_custom_auth,
    })
}

// _apply_key_end_user_default_budget_to_token: the end-user row wins even with no budget relation,
// only an absent row asks the key's default-budget lookup, and the token's own caps survive keep_token_limits.
pub async fn apply_key_end_user_default_budget_to_token(
    token: &mut UserAPIKeyAuth,
    end_user: Option<&LiteLLMEndUserTable>,
    key_end_user_budget_id: &str,
    source: &dyn KeyDefaultBudgetSource,
    keep_token_limits: bool,
) -> Result<(), OverlayError> {
    let default_budget = match end_user {
        Some(found) => found.litellm_budget_table.clone(),
        None => source.key_default_budget(key_end_user_budget_id).await?,
    };
    let Some(budget) = default_budget else {
        return Ok(());
    };
    if !keep_token_limits || token.view.end_user_max_budget.is_none() {
        token.view.end_user_max_budget = budget.max_budget;
    }
    if !keep_token_limits || token.view.end_user_tpm_limit.is_none() {
        token.view.end_user_tpm_limit = budget.tpm_limit;
    }
    if !keep_token_limits || token.view.end_user_rpm_limit.is_none() {
        token.view.end_user_rpm_limit = budget.rpm_limit;
    }
    if !keep_token_limits || token.view.end_user_tpd_limit.is_none() {
        token.view.end_user_tpd_limit = budget.tpd_limit;
    }
    if !keep_token_limits || token.view.end_user_model_max_budget.is_none() {
        token.view.end_user_model_max_budget = budget.model_max_budget.map(Payload);
    }
    Ok(())
}
