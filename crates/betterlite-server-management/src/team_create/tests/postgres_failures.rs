use crate::member_row_write::fixtures::budgets::FakeBudget;

use super::postgres::{
    COUNT_ALIASES, COUNT_PERMISSIONS, FailingCacheBackend, Fakes, Fixture, INSERT_ACCESS_GROUP,
    NO_PARAMETERS, SELECT_ACCESS_GROUP, case,
};
use super::support::{FakeBudgetWrites, admin, cipher, request};

// the task's postgres-tests check selects team_create::tests::postgres_failure_effects; the wrapper lives in tests.rs
pub(super) async fn failure_effects() {
    Box::pin(failure_after_alias()).await;
    Box::pin(after_permission()).await;
    Box::pin(after_member_budget()).await;
    Box::pin(access_group_rollback()).await;
    Box::pin(cache_failure_after_commit()).await;
    Box::pin(member_failure_after_commit()).await;
    Box::pin(audit_async_failure()).await;
}

async fn failure_after_alias() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"alias-failure","model_aliases":{"gpt-4":"deployment-a"},"object_permission":{"mcp_servers":["srv-a"]}}"#,
    );
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture.database.fail_at("team").await;
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect_err("the insert fails");
    let alias_count: i64 = fixture.database.one(COUNT_ALIASES, NO_PARAMETERS).await;
    assert_eq!(alias_count, 1, "the alias row is left behind");
    assert!(fixture.database.team_text("alias-failure").await.is_none());
    fixture.close().await;
}

async fn after_permission() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"permission-failure","object_permission":{"mcp_servers":["srv-a"]},"team_member_budget":5}"#,
    );
    let caller = admin();
    let fakes =
        Fakes::new().with_writes(FakeBudgetWrites::rejecting("the budget write was rejected"));
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect_err("the budget write fails");
    let permissions: i64 = fixture.database.one(COUNT_PERMISSIONS, NO_PARAMETERS).await;
    assert_eq!(permissions, 1, "the permission row is left behind");
    assert!(
        fixture
            .database
            .team_text("permission-failure")
            .await
            .is_none()
    );
    fixture.close().await;
}

async fn after_member_budget() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"budget-failure","team_member_budget":5}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture.database.fail_at("team").await;
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect_err("the team insert fails");
    {
        let writes = fakes.writes.requests.lock().unwrap();
        assert_eq!(
            writes.len(),
            1,
            "the budget row write happened before the team insert"
        );
    }
    assert!(fixture.database.team_text("budget-failure").await.is_none());
    fixture.close().await;
}

async fn access_group_rollback() {
    let fixture = Fixture::open().await;
    fixture
        .database
        .exec(
            INSERT_ACCESS_GROUP,
            &[&"ag-rollback", &"group-rollback", &"rollback-team"],
        )
        .await;
    let team = request(r#"{"team_id":"rollback-team"}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture.database.fail_at("access_group").await;
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect_err("the reconcile fails");
    assert!(fixture.database.team_text("rollback-team").await.is_none());
    let groups: Vec<String> = fixture
        .database
        .one(SELECT_ACCESS_GROUP, &[&"ag-rollback"])
        .await;
    assert_eq!(groups, vec![String::from("rollback-team")]);
    fixture.close().await;
}

async fn cache_failure_after_commit() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"cache-team"}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    let case = case(&team, &caller, &crypto, &fakes);
    let backend = FailingCacheBackend(fixture.backend(&fakes));
    let error = fixture
        .run_backend(&backend, &case)
        .await
        .expect_err("the cache eviction fails");
    assert_eq!(error.status(), 500);
    assert!(
        fixture.database.team_text("cache-team").await.is_some(),
        "the committed team stays"
    );
    fixture.close().await;
}

async fn member_failure_after_commit() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"member-failure","members_with_roles":[{"user_id":"u1","role":"user"}]}"#,
    );
    let caller = admin();
    let fakes = Fakes::new().with_budget(FakeBudget::failing("injected member budget failure"));
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect_err("the member add fails");
    assert!(
        fixture.database.team_text("member-failure").await.is_some(),
        "the committed team stays"
    );
    fixture.close().await;
}

async fn audit_async_failure() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"audit-failure"}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create does not wait for the audit delivery");
    assert!(fixture.database.team_text("audit-failure").await.is_some());
    fixture.close().await;
}
