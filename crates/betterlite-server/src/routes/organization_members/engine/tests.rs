#![cfg(test)]

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_server_management::organization_members::error::MemberError;
use betterlite_server_management::organization_members::service::{
    BudgetWriteMode, MemberAccess as _, MemberAccessError, MemberBudgetWrite as _, MemberCaller,
};
use betterlite_server_spend::budget_api::caller::Caller;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::auth::route_match::admit;
use crate::routes::organization_members::{MEMBER_ADD, MEMBER_DELETE, MEMBER_UPDATE};

use super::{RouteAccess, RouteBudget, budget_request, facts};

#[test]
fn organization_member_paths_pass_the_route_gate() {
    admit(MEMBER_ADD, "POST").unwrap();
    admit(MEMBER_UPDATE, "PATCH").unwrap();
    admit(MEMBER_DELETE, "DELETE").unwrap();
}

fn budget_caller() -> Caller {
    Caller {
        user_id: Some(String::from("caller")),
        user_role: Some(String::from("proxy_admin")),
        admin_view: true,
    }
}

#[tokio::test]
async fn route_ports_answer_without_a_store() {
    let access = RouteAccess { store: None };
    let caller = MemberCaller {
        user_id: Some(String::from("caller")),
        user_role: None,
        admin_view: false,
    };
    let denied = access.verify("org-1", &caller).await;
    assert!(matches!(
        denied,
        Err(MemberAccessError::DatabaseNotConnected)
    ));

    let reset = BudgetResetSettings::default();
    let database = TimeZoneDatabase::from_env();
    let budget = RouteBudget {
        store: None,
        caller: budget_caller(),
        reset: &reset,
        database: &database,
    };
    let written = budget
        .write(BudgetWriteMode::Create, "budget-1", Decimal::new(5, 0))
        .await;
    assert!(matches!(written, Err(MemberError::Budget(_))));
}

#[test]
fn facts_carry_the_exception_class_and_status() {
    let denied = facts(&MemberError::AccessDenied);
    assert_eq!(denied.class_name, "HTTPException");
    assert_eq!(denied.status_code, Some(403));
    let missing = facts(&MemberError::DatabaseNotConnected);
    assert_eq!(missing.class_name, "HTTPException");
    assert_eq!(missing.status_code, Some(500));
}

#[test]
fn budget_requests_carry_the_id_and_supplied_fields() {
    let request = budget_request("budget-1", Decimal::new(5, 0));
    assert_eq!(request.budget_id.as_deref(), Some("budget-1"));
    assert!(request.supplied.contains("budget_id"));
    assert!(request.supplied.contains("max_budget"));
}
