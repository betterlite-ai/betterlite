use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::MemberRole;
use rust_decimal::Decimal;

use super::ADMIN;
use super::support::{Call, FakeStore, OrgRolesFake, access, auth, data, run, settings};

#[tokio::test]
async fn decodes_json_text_stored_by_team_writes() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data(
        r#"{"team_id":"t1","metadata":"{\"cost_center\":\"Ops\"}","model_spend":"{\"gpt-4\":1.5}","model_max_budget":"{\"gpt-4\":{\"budget_limit\":2.5,\"time_period\":\"7d\"}}","router_settings":"{\"num_retries\":2}","budget_limits":"[{\"budget_duration\":\"7d\",\"max_budget\":10}]","members_with_roles":"[{\"user_id\":\"u1\",\"role\":\"admin\"}]"}"#,
    )));
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the JSON text team writes store decodes");
    assert_eq!(
        response
            .team_info
            .base
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("cost_center")),
        Some(&JsonData::String(String::from("Ops")))
    );
    assert_eq!(
        response
            .team_info
            .extra
            .model_spend
            .0
            .as_ref()
            .and_then(|spend| spend.get("gpt-4")),
        Some(&data("1.5"))
    );
    assert!(
        response
            .team_info
            .extra
            .model_max_budget
            .0
            .as_ref()
            .is_some_and(|budget| budget.contains_key("gpt-4"))
    );
    assert_eq!(
        response
            .team_info
            .base
            .router_settings
            .as_ref()
            .and_then(|router| router.get("num_retries")),
        Some(&data("2"))
    );
    assert_eq!(
        response
            .team_info
            .base
            .budget_limits
            .as_ref()
            .and_then(|limits| limits.first())
            .map(|limit| limit.max_budget),
        Some(Decimal::from(10_i32))
    );
    assert_eq!(response.team_info.base.members_with_roles.len(), 1);
    assert_eq!(
        response.team_info.base.members_with_roles[0]
            .user_id
            .as_deref(),
        Some("u1")
    );
    assert_eq!(
        response.team_info.base.members_with_roles[0].role,
        MemberRole::Admin
    );
}

#[tokio::test]
async fn undecodable_encoded_team_field_is_400() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data(r#"{"team_id":"t1","metadata":"not json"}"#)));
    let error = run(Some(&store), Some("t1"), None, call)
        .await
        .expect_err("stored text that is not JSON cannot name a team");
    assert_eq!(error.failure().status, 400);
    assert_eq!(
        error.failure().message,
        "Authentication Error, the stored team row cannot be decoded"
    );
}
