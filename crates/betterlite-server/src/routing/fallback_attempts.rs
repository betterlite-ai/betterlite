use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::spend::SpendReader;
use betterlite_auth::auth_model_grants::fallback::RouterFallbackAccessCheck;
use betterlite_auth::auth_model_grants::source_adapter::user_api_key_auth_from_request;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_pricing::catalog::PricingCatalog;
use betterlite_auth::entity_model_access::resolved::ResolvedDeps;
use betterlite_auth::fallback_budget::{FallbackBudgetSettings, RouterFallbackBudgetCheck};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::router_predicates::JsonMap;

// B748's RouterFallbackAccessCheck, with the token read back out of the hop's own kwargs
pub struct FallbackAccess<'check> {
    pub is_enforced: bool,
    pub context: &'check ModelAccessContext<'check>,
    pub deps: &'check ResolvedDeps<'check>,
}

#[async_trait]
impl FallbackAccessCheck for FallbackAccess<'_> {
    async fn authorized(&self, model_group: &str, request: &JsonMap) -> bool {
        let request = request_data(request);
        let token = user_api_key_auth_from_request(&request);
        RouterFallbackAccessCheck {
            is_enforced: self.is_enforced,
            token: token.as_ref(),
            context: self.context,
            deps: self.deps,
        }
        .call(model_group)
        .await
    }
}

// B3008's RouterFallbackBudgetCheck over the same kwargs, which carry the caller's key
pub struct FallbackBudget<'check> {
    pub is_enforced: fn(&dyn FallbackBudgetSettings) -> bool,
    pub settings: &'check dyn FallbackBudgetSettings,
    pub spend: &'check dyn SpendReader,
    pub catalog: Option<&'check dyn PricingCatalog>,
}

#[async_trait]
impl FallbackBudgetCheck for FallbackBudget<'_> {
    async fn within_budget(&self, model_group: &str, request: &JsonMap) -> bool {
        let request = request_data(request);
        RouterFallbackBudgetCheck {
            is_enforced: self.is_enforced,
            settings: self.settings,
            spend: self.spend,
            catalog: self.catalog,
        }
        .call(model_group, &request)
        .await
    }
}

// the auth services' request map keys objects lexicographically, and the hop's own map keeps insertion order
fn request_data(request: &JsonMap) -> BTreeMap<String, JsonData> {
    request
        .iter()
        .map(|(key, value)| (key.clone(), data(value)))
        .collect()
}

// JsonData mirrors the passthrough JSON exactly, so the walk never rewrites a field on the way in
fn data(value: &Json) -> JsonData {
    match value {
        Json::Null => JsonData::Null,
        Json::Bool(flag) => JsonData::Bool(*flag),
        Json::Number(number) => JsonData::Number(number.clone()),
        Json::Text(text) => JsonData::String(text.clone()),
        Json::List(items) => JsonData::Array(items.iter().map(data).collect()),
        Json::Object(fields) => JsonData::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), data(value)))
                .collect(),
        ),
    }
}
