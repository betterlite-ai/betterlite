use crate::budget_api::service::BudgetContext;
use crate::budget_api::values::ValuesMode;

use super::support::{FakeStore, INTERNAL_USER_ROLE, TestClock, caller, request, row};

// LiteLLM's create and update run no role check of their own; the route middleware owns the policy.
#[tokio::test]
async fn create_and_update_have_no_handler_role_check() {
    let store = FakeStore::default().returning(row("b1"));
    let user = caller(INTERNAL_USER_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &user,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"b1"}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    context
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"b1","max_budget":1}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(store.created().len(), 1);
    assert_eq!(store.updated().len(), 1);
}
