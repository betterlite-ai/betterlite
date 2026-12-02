pub(crate) mod callback;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_key_validation::ports::EndUserModelBudgetLimiter;
use betterlite_auth::auth_model_budgets::limits::{
    KeyModelBudgetLimiter, TeamModelBudgetLimiter, UserModelBudgetLimiter,
};
use betterlite_auth::model_budget_limiter::ModelBudgetLimiter;
use betterlite_auth::model_budget_limiter::cache::ModelBudgetCache;
use betterlite_auth::model_budget_limiter::enforcement::{
    BudgetSubject, subject_within_model_budget,
};
use betterlite_auth::model_budget_limiter::fallbacks::{
    FallbackQuery, fallback_model_within_budget,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::summary_model_limits::fields::LimitFields;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::error::{ErrorClass, ErrorContext};
use secrecy::ExposeSecret as _;
use serde::Deserialize;

// the UserAPIKeyAuth fields LiteLLM's limiter reads off user_api_key_dict, budget_fallbacks included
#[derive(Deserialize)]
struct KeyBudgetFields {
    #[serde(flatten)]
    limits: LimitFields,
    #[serde(default)]
    budget_fallbacks: BTreeMap<String, Vec<String>>,
}

// one object behind the key, fallback, user, team and end-user protocols, as LiteLLM registers one limiter
pub(crate) struct ModelBudgetPorts<C: ModelBudgetCache + 'static> {
    pub(crate) limiter: Arc<ModelBudgetLimiter<C>>,
}

#[async_trait]
impl<C: ModelBudgetCache + 'static> KeyModelBudgetLimiter for ModelBudgetPorts<C> {
    async fn is_key_within_model_budget(
        &self,
        token: &UserAPIKeyAuth,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        let fields = key_budget_fields(token)?;
        let Some(key_token) = fields.limits.token.as_ref() else {
            return Ok(true);
        };
        let subject = BudgetSubject::Key {
            entity_id: key_token.expose_secret(),
            key_alias: fields.limits.key_alias.as_deref(),
        };
        admit(
            self.limiter.as_ref(),
            &subject,
            fields.limits.model_max_budget.as_ref(),
            model,
        )
        .await
    }

    async fn fallback_model_within_budget(
        &self,
        token: &UserAPIKeyAuth,
        model: &str,
    ) -> Result<Option<String>, ErrorClass> {
        key_fallback(self.limiter.as_ref(), token, model).await
    }
}

async fn key_fallback<C>(
    limiter: &ModelBudgetLimiter<C>,
    token: &UserAPIKeyAuth,
    model: &str,
) -> Result<Option<String>, ErrorClass>
where
    C: ModelBudgetCache,
{
    let fields = key_budget_fields(token)?;
    let Some(key_token) = fields.limits.token.as_ref() else {
        return Ok(None);
    };
    let entity_id = key_token.expose_secret();
    let key_alias = fields.limits.key_alias.as_deref();
    let query = FallbackQuery {
        entity_id,
        key_alias,
        model_max_budget: fields.limits.model_max_budget.as_ref(),
        budget_fallbacks: Some(&fields.budget_fallbacks),
        model,
    };
    Ok(fallback_model_within_budget(limiter, query).await)
}

#[async_trait]
impl<C: ModelBudgetCache + 'static> UserModelBudgetLimiter for ModelBudgetPorts<C> {
    async fn is_user_within_model_budget(
        &self,
        user_id: &str,
        user_model_max_budget: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        admit(
            self.limiter.as_ref(),
            &BudgetSubject::User { user_id },
            Some(user_model_max_budget),
            model,
        )
        .await
    }
}

#[async_trait]
impl<C: ModelBudgetCache + 'static> TeamModelBudgetLimiter for ModelBudgetPorts<C> {
    async fn is_team_within_model_budget(
        &self,
        team_id: &str,
        team_model_max_budget: &BTreeMap<String, JsonData>,
        key_model_max_budget: Option<&BTreeMap<String, JsonData>>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        let subject = BudgetSubject::Team {
            team_id,
            key_model_max_budget,
        };
        let budget = Some(team_model_max_budget);
        admit(self.limiter.as_ref(), &subject, budget, model).await
    }
}

#[async_trait]
impl<C: ModelBudgetCache + 'static> EndUserModelBudgetLimiter for ModelBudgetPorts<C> {
    // ast-grep-ignore: no-long-names
    async fn is_end_user_within_model_budget(
        &self,
        end_user_id: &str,
        end_user_model_max_budget: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        let limiter = self.limiter.as_ref();
        let subject = BudgetSubject::EndUser { end_user_id };
        let budget = Some(end_user_model_max_budget);
        admit(limiter, &subject, budget, model).await
    }
}

fn key_budget_fields(token: &UserAPIKeyAuth) -> Result<KeyBudgetFields, ErrorClass> {
    let text = serde_json::to_string(token).map_err(|source| unreadable(&source))?;
    let fields = serde_json::from_str(&text).map_err(|source| unreadable(&source))?;
    Ok(fields)
}

fn unreadable(source: &serde_json::Error) -> ErrorClass {
    ErrorClass::InternalServer(Box::new(ErrorContext {
        message: format!("the virtual key budgets could not be read: {source}"),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }))
}

async fn admit<C>(
    limiter: &ModelBudgetLimiter<C>,
    subject: &BudgetSubject<'_>,
    model_max_budget: Option<&BTreeMap<String, JsonData>>,
    model: &str,
) -> Result<bool, ErrorClass>
where
    C: ModelBudgetCache,
{
    subject_within_model_budget(limiter, subject, model_max_budget, model)
        .await
        .map(|()| true)
}
