use crate::startup_checks::stores::tests::support::{Case, admin_token, memory_caches};
use crate::startup_checks::stores::tests::team::{
    SEED_TEAM_SQL, budget_text, team_budget_id, team_budgets,
};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater as _;
use betterlite_auth::user_roles::UserRole;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::team_access::caller::TeamCaller;
use rust_decimal::Decimal;
use std::sync::Arc;
fn proxy_admin_caller(user_id: Option<String>) -> TeamCaller {
    TeamCaller {
        user_id,
        user_role: Some(UserRole::ProxyAdmin),
        team_id: None,
        team_service_account: false,
    }
}

#[tokio::test]
async fn named_caller_is_recorded_as_budget_actor() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.caller = proxy_admin_caller(Some("operator-1".to_owned()));
    budgets
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    assert_eq!(
        budget_text(&case, &budget_id, "created_by")
            .await
            .as_deref(),
        Some("operator-1")
    );
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some("operator-1")
    );
    budgets
        .update_member_budget("team-1", Some(Decimal::new(35, 0)), &admin_token())
        .await
        .unwrap();
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some("operator-1")
    );
    case.close().await;
}

#[tokio::test]
async fn caller_without_user_id_is_recorded_as_proxy_admin() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.caller = proxy_admin_caller(None);
    budgets
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    assert_eq!(
        budget_text(&case, &budget_id, "created_by")
            .await
            .as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
    budgets.caller = proxy_admin_caller(Some(String::new()));
    budgets
        .update_member_budget("team-1", Some(Decimal::new(35, 0)), &admin_token())
        .await
        .unwrap();
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
    case.close().await;
}
