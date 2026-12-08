#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use serde_json::Number;

use super::caller::MemberRouterCaller;
use super::dependencies::{MemberCatalog, MemberRouterServices, authorize_router_dependencies};
use super::fixtures::wiring::{admission, keyless_cipher, model_context};
use super::fixtures::{TeamSpec, caller, catalog, team};

mod refusals;
mod scenarios;
mod support;
mod unit;
mod validation;

fn blocked_table() -> LiteLLMTeamTable {
    team(&TeamSpec {
        team_id: "team-1",
        models: &[],
        members: &["user-1"],
        permissions: Some(&["/auto_router/manage"]),
        blocked: true,
        organization_id: None,
        aliases: &[],
    })
    .unwrap()
}

// authorize_router_dependencies checks the team before any row, so the entry reaches it only unblocked
async fn blocked_team_error(
    auth: &UserAPIKeyAuth,
    table: &LiteLLMTeamTable,
) -> super::error::MemberRouterError {
    let profile = MemberRouterCaller::read(auth).unwrap();
    let deployments = catalog(Vec::new());
    let aliases = AliasMap::default();
    let groups = RoutingGroupIndex::default();
    let provider = |_model: &str| -> Option<String> { None };
    let model_catalog = MemberCatalog {
        catalog: &deployments,
        model_group_alias: &aliases,
        routing_groups: &groups,
        inferred_provider: &provider,
    };
    let global_aliases = BTreeMap::new();
    let model_view = model_context(&global_aliases);
    let team_admission = admission(&model_view);
    let cipher = keyless_cipher();
    let services = MemberRouterServices {
        objects: None,
        admission: &team_admission,
        catalog: model_catalog,
        lookup: None,
        cipher: &cipher,
    };
    authorize_router_dependencies(&JsonObject::new(), None, &profile, table, &services)
        .await
        .unwrap_err()
}

#[tokio::test]
async fn a_blocked_team_refuses_the_dependency_check() {
    let caller_json = serde_json::from_str::<JsonObject>(
        r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1"}"#,
    )
    .unwrap();
    let auth = caller(&caller_json).unwrap();
    let table = blocked_table();
    let error = blocked_team_error(&auth, &table).await;
    assert_eq!(error.to_string(), "This auto router's team is blocked.");
}

// a router tier holding a value that is not a model name is refused at the tier's key
#[test]
fn a_tier_number_names_its_tier() {
    let mut tiers = JsonObject::new();
    tiers.insert("SIMPLE".to_owned(), Json::Number(Number::from(1_u8)));
    let mut config = JsonObject::new();
    config.insert("tiers".to_owned(), Json::Object(tiers));
    let error = super::config::validate_member_config(&config).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Invalid member auto-router configuration at tiers."
    );
}
