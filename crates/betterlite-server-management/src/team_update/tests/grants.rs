use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::team_access::access::TeamRole;
use rust_decimal::Decimal;

use super::support::{Recorded, Scenario, team};
use crate::team_limits::guard::MaxBudgetGuard;
use crate::team_update::error::TeamUpdateError;

fn org_admin() -> Scenario {
    let mut scenario = Scenario::member("alice");
    scenario.fake.role = Some(TeamRole::OrgAdmin);
    scenario
}

async fn status_text(scenario: &Scenario, text: &str) -> (u16, String) {
    let error = scenario
        .run(text)
        .call()
        .await
        .expect_err("the update fails");
    (error.status_code(), error.message().to_owned())
}

#[tokio::test]
async fn estimates_admin_only() {
    let scenario = org_admin();
    let (status, message) = status_text(
        &scenario,
        r#"{"team_id":"team-1","metadata":{"default_estimated_output_tokens":100}}"#,
    )
    .await;
    assert_eq!(status, 403);
    assert!(
        message.contains("Only proxy admins can set default_estimated_output_tokens"),
        "{message}"
    );
    let proxy = Scenario::new();
    proxy
        .run(r#"{"team_id":"team-1","metadata":{"default_estimated_output_tokens":100}}"#)
        .call()
        .await
        .expect("a proxy admin sets the estimate");
}

#[tokio::test]
async fn batch_limit_admin_only() {
    let scenario = org_admin();
    let (status, message) = status_text(
        &scenario,
        r#"{"team_id":"team-1","metadata":{"batch_enqueued_token_limit":5}}"#,
    )
    .await;
    assert_eq!(status, 403);
    assert!(
        message.contains("Only proxy admins can set batch_enqueued_token_limit"),
        "{message}"
    );
}

#[tokio::test]
async fn passthrough_admin_only() {
    let scenario = org_admin();
    let (status, message) = status_text(
        &scenario,
        r#"{"team_id":"team-1","allowed_passthrough_routes":["/v1/chat/completions"]}"#,
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(
        message,
        "Only proxy admins can set `allowed_passthrough_routes` on a team."
    );
    let proxy = Scenario::new();
    proxy
        .run(r#"{"team_id":"team-1","allowed_passthrough_routes":["/v1/chat/completions"]}"#)
        .call()
        .await
        .expect("a proxy admin sets the route grant");
}

#[tokio::test]
async fn global_guardrail_admin_only() {
    let scenario = org_admin();
    let (status, message) = status_text(
        &scenario,
        r#"{"team_id":"team-1","disable_global_guardrails":true}"#,
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(
        message,
        "Only proxy admins can set `disable_global_guardrails` on a team."
    );
}

#[tokio::test]
async fn soft_budget_ceiling() {
    let scenario = Scenario::new();
    let (status, message) =
        status_text(&scenario, r#"{"team_id":"team-1","soft_budget":100}"#).await;
    assert_eq!(status, 400);
    assert_eq!(
        message,
        "soft_budget (100) must be strictly lower than max_budget (100)"
    );
    scenario
        .run(r#"{"team_id":"team-1","soft_budget":99}"#)
        .call()
        .await
        .expect("a soft budget below the cap passes");
}

#[tokio::test]
async fn max_budget_floor() {
    let scenario = Scenario::new();
    let (status, message) = status_text(&scenario, r#"{"team_id":"team-1","max_budget":50}"#).await;
    assert_eq!(status, 400);
    assert_eq!(
        message,
        "max_budget (50) must be strictly greater than soft_budget (50)"
    );
    scenario
        .run(r#"{"team_id":"team-1","max_budget":51}"#)
        .call()
        .await
        .expect("a max budget above the soft budget passes");
}

#[tokio::test]
async fn explicit_null_counterpart() {
    let scenario = Scenario::new();
    let (status, message) = status_text(
        &scenario,
        r#"{"team_id":"team-1","soft_budget":100,"max_budget":null}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        message,
        "soft_budget (100) must be strictly lower than max_budget (100)"
    );
}

#[tokio::test]
async fn destination_scope_403() {
    let scenario = org_admin();
    let (status, message) = status_text(
        &scenario,
        r#"{"team_id":"team-1","organization_id":"org-2"}"#,
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(
        message,
        "Relocating a team to a different organization requires PROXY_ADMIN or org-admin of the destination org."
    );
    assert!(
        !scenario
            .fake
            .records()
            .calls
            .iter()
            .any(|call| call == "validate_organization_move")
    );
}

#[tokio::test]
async fn unset_org_checks_old_limits() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","organization_id":""}"#)
        .call()
        .await
        .expect("the organization is unset");
    let records = scenario.fake.records();
    assert_eq!(records.org_limits.as_deref(), Some("org-1"));
    assert_eq!(
        records
            .written
            .as_ref()
            .and_then(|kv| kv.get("organization_id")),
        Some(&JsonData::Null)
    );
}

#[tokio::test]
async fn org_admin_budget_growth() {
    let scenario = org_admin();
    scenario
        .run(r#"{"team_id":"team-1","max_budget":200}"#)
        .call()
        .await
        .expect("an org admin raises the budget without the pinned guard");
    let records = scenario.fake.records();
    assert_eq!(records.guard, Recorded::Captured(None));
    assert_eq!(
        records.written.as_ref().and_then(|kv| kv.get("max_budget")),
        Some(&JsonData::Number(
            serde_json::Number::from_f64(200.0).expect("a finite number")
        ))
    );
}

#[tokio::test]
async fn team_admin_budget_guard() {
    let scenario = Scenario::team_admin(&["max_budget"]);
    scenario
        .run(r#"{"team_id":"team-1","max_budget":90}"#)
        .call()
        .await
        .expect("a team admin lowers the budget under a guard");
    let records = scenario.fake.records();
    assert_eq!(
        records.guard,
        Recorded::Captured(Some(MaxBudgetGuard {
            expected: Some(Amount(Decimal::from(100_i32))),
        }))
    );
    let error = scenario
        .run(r#"{"team_id":"team-1","max_budget":110}"#)
        .call()
        .await
        .expect_err("a team admin cannot raise the budget");
    assert_eq!(error.status_code(), 403);
    assert!(
        error
            .message()
            .contains("Only a proxy admin can raise a team's max_budget"),
        "{}",
        error.message()
    );
}

#[tokio::test]
async fn model_budget_null_map() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","model_max_budget":null}"#)
        .call()
        .await
        .expect("a null model budget map is stored empty");
    let records = scenario.fake.records();
    assert_eq!(
        records
            .written
            .as_ref()
            .and_then(|kv| kv.get("model_max_budget")),
        Some(&JsonData::String("{}".to_owned()))
    );
}

#[tokio::test]
async fn http_exception_mapping() {
    let error = TeamUpdateError::http(403, "You do not have access to this team");
    assert_eq!(error.status_code(), 403);
    assert_eq!(error.message(), "You do not have access to this team");
}

#[test]
fn proxy_exception_mapping() {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: "provider failed".to_owned(),
        error_type: "provider_error".to_owned(),
        param: Some("model".to_owned()),
        code: ExceptionCode::Status(422),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let error = TeamUpdateError::Proxy(Box::new(exception));
    assert_eq!(error.status_code(), 422);
    assert_eq!(error.message(), "provider failed");
}

#[test]
fn unknown_failure_500() {
    let error = TeamUpdateError::plain("a serializer refused the metadata");
    assert_eq!(error.status_code(), 500);
}

#[tokio::test]
async fn estimate_per_model_admin_only() {
    let scenario = org_admin();
    let (status, message) = status_text(
        &scenario,
        r#"{"team_id":"team-1","default_estimated_output_tokens_per_model":{"gpt-4":10}}"#,
    )
    .await;
    assert_eq!(status, 403);
    assert!(
        message.contains("default_estimated_output_tokens_per_model"),
        "{message}"
    );
}

#[tokio::test]
async fn team_admin_keeps_stored_estimates() {
    let mut scenario = Scenario::team_admin(&["tpm_limit"]);
    scenario.fake.team = Some(team(
        r#"{"team_id":"team-1","team_alias":"Team One","organization_id":"org-1","metadata":{"owner":"alice","default_estimated_output_tokens":100}}"#,
    ));
    scenario
        .run(r#"{"team_id":"team-1","tpm_limit":42}"#)
        .call()
        .await
        .expect("an omitted metadata keeps the stored estimate");
    let records = scenario.fake.records();
    let written = records.written.as_ref().expect("the team write");
    assert!(
        !written.contains_key("metadata"),
        "the omitted metadata is not rewritten"
    );
    assert!(
        !records.calls.iter().any(|call| call == "validate_metadata"),
        "the stored estimate is not validated against the admin-only rule"
    );
}

#[tokio::test]
async fn model_budget_ceiling_always_checked() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","team_alias":"Renamed"}"#)
        .call()
        .await
        .expect("the update lands");
    let records = scenario.fake.records();
    assert!(
        records
            .calls
            .iter()
            .any(|call| call == "model_budget_ceiling")
    );
    let Recorded::Captured(authority) = records.model_authority else {
        panic!("the ceiling authority ran");
    };
    assert!(
        authority.is_some(),
        "the stored model budgets reach the authority check"
    );
}
