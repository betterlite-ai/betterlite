use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use betterlite_auth::auth_model_budgets::limits::KeyModelBudgetLimiter;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::ErrorClass;

use crate::auth::auth_model_budgets::rule_for_request;

struct CursorBudget(Arc<dyn KeyModelBudgetLimiter>);

// B753 checks the resolved key before calling the route and owns fallback authorization and body rewriting.
pub(super) fn install(request: &mut Request) {
    let mut rule = rule_for_request(request);
    let Some(limiter) = rule.key_limiter.as_ref() else {
        return;
    };
    let cursor = CursorBudget(Arc::clone(limiter));
    Arc::make_mut(&mut rule).key_limiter = Some(Arc::new(cursor));
    request.extensions_mut().insert(rule);
}

#[async_trait]
impl KeyModelBudgetLimiter for CursorBudget {
    async fn is_key_within_model_budget(
        &self,
        token: &UserAPIKeyAuth,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        let mut result = self.0.is_key_within_model_budget(token, model).await;
        if let Err(ErrorClass::BudgetExceeded(details)) = &mut result {
            details.message = Some(format!("exceeded budget for model={model}"));
        }
        result
    }

    async fn fallback_model_within_budget(
        &self,
        token: &UserAPIKeyAuth,
        model: &str,
    ) -> Result<Option<String>, ErrorClass> {
        self.0.fallback_model_within_budget(token, model).await
    }
}
