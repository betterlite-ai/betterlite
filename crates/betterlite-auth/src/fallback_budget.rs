use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;

use crate::auth_key_budgets::key_budget::token_text;
use crate::auth_key_budgets::spend::{SpendReadError, SpendReader};
use crate::auth_model_grants::source_adapter::user_api_key_auth_from_request;
use crate::auth_pricing::catalog::PricingCatalog;
use crate::auth_pricing::zero_cost::is_model_cost_zero;
use crate::auth_request_models::RequestedModels;
use crate::current_spend::{CurrentSpendError, SpendQuery, WindowDescriptors};
use crate::resolved_key::auth::UserAPIKeyAuth;

mod tests;

const ENFORCE_FALLBACK_BUDGET: &str = "enforce_fallback_budget";
const APPLY_USER_BUDGET_TO_TEAM_KEYS: &str = "apply_user_budget_to_team_keys";

// the live general_settings the proxy hands the predicate: every read happens at check time, so a reload needs no new router
pub trait FallbackBudgetSettings: Send + Sync {
    fn get(&self, key: &str) -> Option<&JsonValue>;
}

impl FallbackBudgetSettings for SettingsStore {
    fn get(&self, key: &str) -> Option<&JsonValue> {
        Self::get(self, key)
    }
}

// _enforced_by_general_settings: absent or null takes _FallbackBudgetSettings' True default, and a value that is not a bool keeps enforcement on
#[must_use]
pub fn enforced_by_general_settings(settings: &dyn FallbackBudgetSettings) -> bool {
    match settings.get(ENFORCE_FALLBACK_BUDGET) {
        None | Some(JsonValue::Null) => true,
        Some(JsonValue::Bool(enforced)) => *enforced,
        Some(
            JsonValue::String(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => {
            tracing::warn!(
                "general_settings.{ENFORCE_FALLBACK_BUDGET} is not a boolean; fallback budget enforcement stays on"
            );
            true
        }
    }
}

// _applies_user_budget_to_team_keys: `is True`, so only a literal true opts a team key into its owner's personal budget
fn user_budget_applies_to_teams(settings: &dyn FallbackBudgetSettings) -> bool {
    match settings.get(APPLY_USER_BUDGET_TO_TEAM_KEYS) {
        Some(JsonValue::Bool(applies)) => *applies,
        None
        | Some(
            JsonValue::Null
            | JsonValue::String(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => false,
    }
}

// _counter_spend: max_budget rides along so get_current_spend re-checks a stale-low counter against the recorded spend
async fn read_counter(
    reader: &dyn SpendReader,
    counter_key: &str,
    fallback_spend: Decimal,
    max_budget: Decimal,
) -> Result<Decimal, SpendReadError> {
    reader
        .read_spend(&SpendQuery {
            counter_key,
            fallback_spend,
            max_budget: Some(max_budget),
            window: WindowDescriptors {
                entity_type: None,
                entity_id: None,
                duration: None,
                start: None,
            },
            fallback_authoritative: false,
        })
        .await
}

// RouterFallbackBudgetCheck: the router's fallback_budget_check, holding the is_enforced callable and the views it reads
pub struct RouterFallbackBudgetCheck<'settings> {
    pub is_enforced: fn(&dyn FallbackBudgetSettings) -> bool,
    pub settings: &'settings dyn FallbackBudgetSettings,
    pub spend: &'settings dyn SpendReader,
    pub catalog: Option<&'settings dyn PricingCatalog>,
}

impl RouterFallbackBudgetCheck<'_> {
    // __call__: enforcement off and requests without a key are unrestricted
    pub async fn call(&self, model: &str, request_kwargs: &BTreeMap<String, JsonData>) -> bool {
        if !(self.is_enforced)(self.settings) {
            return true;
        }
        let Some(valid_token) = user_api_key_auth_from_request(request_kwargs) else {
            return true;
        };
        self.caller_within_budget(model, &valid_token).await
    }

    // the check for a caller authentication resolved: a spend lookup failure denies the paid target
    pub async fn caller_within_budget(&self, model: &str, valid_token: &UserAPIKeyAuth) -> bool {
        match self.within_budget_for_model(model, valid_token).await {
            Ok(within_budget) => within_budget,
            Err(error) => {
                tracing::warn!("Skipping fallback to model={model}: budget lookup failed: {error}");
                false
            }
        }
    }

    // is_token_within_budget_for_model: a zero-cost target is always allowed, then the key and the user must be under their caps
    pub async fn within_budget_for_model(
        &self,
        model: &str,
        valid_token: &UserAPIKeyAuth,
    ) -> Result<bool, SpendReadError> {
        if is_model_cost_zero(&RequestedModels::One(model.to_owned()), self.catalog) {
            return Ok(true);
        }
        let token = &valid_token.view.token;
        let extra = &valid_token.extra;
        if let Some(key_budget) = token.max_budget
            && token.token.is_some()
        {
            let counter_key = format!("spend:key:{}", token_text(valid_token));
            let spend = read_counter(self.spend, &counter_key, token.spend, key_budget).await?;
            if spend >= key_budget {
                return Ok(false);
            }
        }
        if let Some(user_budget) = extra.user_max_budget
            && let Some(user_id) = token.user_id.as_deref()
            && (token.team_id.is_none() || user_budget_applies_to_teams(self.settings))
        {
            let counter_key = format!("spend:user:{user_id}");
            let fallback_spend = extra.user_spend.unwrap_or_default();
            let spend = read_counter(self.spend, &counter_key, fallback_spend, user_budget).await?;
            if spend >= user_budget {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

// the pinned defaults an empty general_settings section resolves to, so the module-level predicate reads a real settings view
struct PinnedSettings;

impl FallbackBudgetSettings for PinnedSettings {
    fn get(&self, _key: &str) -> Option<&JsonValue> {
        None
    }
}

// a router that gave the predicate no spend reader cannot verify a paid target, so the module-level predicate fails closed
struct UnconfiguredSpend;

#[async_trait]
impl SpendReader for UnconfiguredSpend {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        Err(CurrentSpendError::Unverifiable {
            counter_key: query.counter_key.to_owned(),
        })
    }
}

static PINNED_SETTINGS: PinnedSettings = PinnedSettings;
static UNCONFIGURED_SPEND: UnconfiguredSpend = UnconfiguredSpend;

// router_fallback_budget_check: the proxy builds its own over the live general_settings store and the request's catalog
pub static ROUTER_FALLBACK_BUDGET_CHECK: RouterFallbackBudgetCheck<'static> =
    RouterFallbackBudgetCheck {
        is_enforced: enforced_by_general_settings,
        settings: &PINNED_SETTINGS,
        spend: &UNCONFIGURED_SPEND,
        catalog: None,
    };
