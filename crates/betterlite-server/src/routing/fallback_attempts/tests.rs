#![cfg(test)]

use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::entity_model_access::resolved::ResolvedDeps;
use betterlite_auth::fallback_budget::enforced_by_general_settings;
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_router::fallback_attempts::hops::{
    FallbackAccessCheck as _, FallbackBudgetCheck as _,
};
use betterlite_router::router_predicates::JsonMap;
use rust_decimal::Decimal;

use super::{FallbackAccess, FallbackBudget, request_data};

static UNRESOLVED: UnresolvedProviderInference = UnresolvedProviderInference;
static EMPTY_ALIASES: BTreeMap<String, String> = BTreeMap::new();

fn request_of(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the hop request parses")
}

// the reader answers the token's own spend, so a budget case scripts one number per key
struct RecordedSpend;

#[async_trait]
impl SpendReader for RecordedSpend {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        Ok(query.fallback_spend)
    }
}

fn context() -> ModelAccessContext<'static> {
    ModelAccessContext {
        view: None,
        global_model_aliases: &EMPTY_ALIASES,
        compaction: None,
        provider: &UNRESOLVED,
        max_recurse_depth: 100_i64,
    }
}

fn deps() -> ResolvedDeps<'static> {
    ResolvedDeps {
        teams: None,
        projects: None,
        admission: None,
        now: 0.0_f64,
    }
}

// the access check reads the caller's key back out of the hop's metadata and asks B748 about the target
#[tokio::test]
async fn access_adapter_decides_from_the_hop_token() {
    let context = context();
    let deps = deps();
    let access = FallbackAccess {
        is_enforced: true,
        context: &context,
        deps: &deps,
    };
    let request =
        request_of(r#"{"metadata":{"user_api_key_auth":{"token":"sk","models":["gpt-4o"]}}}"#);
    assert!(access.authorized("gpt-4o", &request).await);
    assert!(!access.authorized("other-model", &request).await);
}

// the budget check reads the same key and denies a paid target whose recorded spend reached its cap
#[tokio::test]
async fn budget_adapter_decides_from_the_hop_token() {
    let settings = SettingsStore::from(Section::GeneralSettings);
    let spend = RecordedSpend;
    let budget = FallbackBudget {
        is_enforced: enforced_by_general_settings,
        settings: &settings,
        spend: &spend,
        catalog: None,
    };
    let over = request_of(
        r#"{"metadata":{"user_api_key_auth":{"token":"hashed","spend":100.0,"max_budget":50.0}}}"#,
    );
    let under = request_of(
        r#"{"metadata":{"user_api_key_auth":{"token":"hashed","spend":10.0,"max_budget":50.0}}}"#,
    );
    assert!(!budget.within_budget("paid-model", &over).await);
    assert!(budget.within_budget("paid-model", &under).await);
}

// every JSON shape survives the hop's insertion-ordered map into the auth services' sorted one
#[test]
fn request_data_mirrors_the_hop_fields() {
    let text = r#"{"metadata":{"user_api_key_auth":{"token":"sk"}},"stream":true,"n":2,"stop":null,"tags":["a",1]}"#;
    let request = request_of(text);
    let expected: BTreeMap<String, JsonData> =
        serde_json::from_str(text).expect("the mirror parses");
    assert_eq!(request_data(&request), expected);
}
