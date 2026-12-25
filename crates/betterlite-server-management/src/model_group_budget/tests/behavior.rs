use axum::http::StatusCode;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;

use crate::model_group_budget::budget::{BudgetPlan, plan_budget};
use crate::model_group_budget::errors::{
    BudgetFailureBody, BudgetRouteError, INTERNAL_KIND, INTERNAL_MESSAGE,
};
use crate::model_group_budget::handlers::{
    BUDGET_FIELDS_REQUIRED, BudgetActor, BudgetWriteDeps, clear_budget, read_budget, set_budget,
};
use crate::model_group_budget::request::{AccessGroupBudgetRequest, decode_access_group_budget};
use crate::model_group_budget::testing::cache::{FailingCache, lock};
use crate::model_group_budget::testing::database::{FailingCall, Failures, ScriptedDatabase};
use crate::model_group_budget::testing::effects::{Effect, ScriptedState};
use crate::model_group_budget::types::DeleteBudgetResponse;
use crate::model_group_data::ports::{BudgetInclude, GroupDatabase as _, ModelAccessGroupCache};
use crate::model_group_data::types::AccessGroupBudgetResponse;

use super::support::{GROUP, budget_row, decimal, deployments, fields, link, reset_timestamp};

fn actor() -> BudgetActor<'static> {
    BudgetActor {
        user_id: Some("user-1"),
        admin_name: LITELLM_PROXY_ADMIN_NAME,
    }
}

fn request(
    budget_id: Option<&str>,
    max_budget: Option<i64>,
    soft_budget: Option<i64>,
    budget_duration: Option<&str>,
) -> AccessGroupBudgetRequest {
    AccessGroupBudgetRequest {
        budget_id: budget_id.map(str::to_owned),
        max_budget: max_budget.map(decimal),
        soft_budget: soft_budget.map(decimal),
        budget_duration: budget_duration.map(str::to_owned),
    }
}

fn detail_message(error: BudgetRouteError) -> String {
    match error.into_body() {
        BudgetFailureBody::Detail(body) => body.detail.error,
        BudgetFailureBody::Validation(_) | BudgetFailureBody::Internal(_) => {
            panic!("expected a detail body")
        }
    }
}

fn assert_internal(error: BudgetRouteError) {
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    match error.into_body() {
        BudgetFailureBody::Internal(internal) => {
            assert_eq!(internal.error.message, INTERNAL_MESSAGE);
            assert_eq!(internal.error.kind, INTERNAL_KIND);
        }
        BudgetFailureBody::Validation(_) | BudgetFailureBody::Detail(_) => {
            panic!("expected the generic JSON 500")
        }
    }
}

fn deps<'fixture, Cache>(
    fixture: &'fixture super::support::Fixture,
    cache: &'fixture Cache,
) -> BudgetWriteDeps<'fixture, ScriptedDatabase, Cache> {
    BudgetWriteDeps {
        writes: &fixture.database,
        cache,
        clock: fixture.clock(),
    }
}

async fn set_with<Cache>(
    fixture: &super::support::Fixture,
    cache: &Cache,
    request: &AccessGroupBudgetRequest,
    caller: &BudgetActor<'_>,
) -> Result<AccessGroupBudgetResponse, BudgetRouteError>
where
    Cache: ModelAccessGroupCache,
{
    set_budget(
        &fixture.database,
        deps(fixture, cache),
        GROUP,
        request,
        caller,
    )
    .await
}

#[tokio::test]
async fn read_without_a_row_reports_zero_spend_and_no_budget() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    let response = read_budget(&fixture.database, GROUP)
        .await
        .expect("the group exists");
    assert_eq!(response.access_group, GROUP);
    assert_eq!(response.spend, decimal(0));
    assert!(response.budget.is_none());
}

#[tokio::test]
async fn read_dangling_budget_keeps_spend_with_null_budget() {
    let fixture = super::support::Fixture::new(
        deployments(),
        Vec::new(),
        vec![link(GROUP, Some("gone"), 4)],
        Failures::default(),
    );
    let response = read_budget(&fixture.database, GROUP)
        .await
        .expect("the group exists");
    assert_eq!(response.spend, decimal(4));
    assert!(response.budget.is_none());
}

#[tokio::test]
async fn read_joined_budget_projects_every_field() {
    let mut row = budget_row("budget-1", Some(decimal(25)));
    row.soft_budget = Some(decimal(20));
    row.budget_duration = Some("30d".to_owned());
    row.budget_reset_at = Some(reset_timestamp("2026-05-02T00:00:00Z"));
    let fixture = super::support::Fixture::new(
        deployments(),
        vec![row],
        vec![link(GROUP, Some("budget-1"), 3)],
        Failures::default(),
    );
    let response = read_budget(&fixture.database, GROUP)
        .await
        .expect("the group exists");
    let joined = response.budget.expect("the joined budget");
    assert_eq!(joined.budget_id, "budget-1");
    assert_eq!(joined.max_budget, Some(decimal(25)));
    assert_eq!(joined.soft_budget, Some(decimal(20)));
    assert_eq!(joined.budget_duration.as_deref(), Some("30d"));
    assert_eq!(
        joined.budget_reset_at,
        Some(reset_timestamp("2026-05-02T00:00:00Z"))
    );
}

#[tokio::test]
async fn read_unknown_group_is_404_before_any_budget_read() {
    let fixture = super::support::Fixture::new(
        Vec::new(),
        Vec::new(),
        vec![link(GROUP, Some("budget-1"), 3)],
        Failures::default(),
    );
    let error = read_budget(&fixture.database, GROUP)
        .await
        .expect_err("no deployment carries the group");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        detail_message(error),
        "Access group 'production-models' not found"
    );
}

#[tokio::test]
async fn set_empty_patch_is_the_presence_400() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    let error = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, None, None, None),
        &actor(),
    )
    .await
    .expect_err("no field is supplied");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(detail_message(error), BUDGET_FIELDS_REQUIRED);
}

#[tokio::test]
async fn set_all_null_fields_is_the_presence_400() {
    let decoded = decode_access_group_budget(
        br#"{"budget_id": null, "max_budget": null, "soft_budget": null, "budget_duration": null}"#,
    )
    .expect("all nulls are a valid request");
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    let error = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &decoded,
        &actor(),
    )
    .await
    .expect_err("all null is an empty patch");
    assert_eq!(detail_message(error), BUDGET_FIELDS_REQUIRED);
}

#[tokio::test]
async fn set_zero_budget_creates_a_budget() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    let response = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, Some(0), None, None),
        &actor(),
    )
    .await
    .expect("zero is a supplied budget");
    let written = response.budget.expect("the created budget");
    assert_eq!(written.max_budget, Some(decimal(0)));
    let effects = lock(&fixture.database.tables).effects.clone();
    assert!(matches!(effects.first(), Some(Effect::BudgetCreate { .. })));
}

#[tokio::test]
async fn set_invalid_duration_is_400_before_the_group_lookup() {
    let fixture =
        super::support::Fixture::new(Vec::new(), Vec::new(), Vec::new(), Failures::default());
    let error = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, None, None, Some("0h")),
        &actor(),
    )
    .await
    .expect_err("a zero-hour duration cannot be persisted");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        detail_message(error),
        "Invalid budget_duration '0h'. Use a format like '1h', '24h', '7d', or '30d'."
    );
    assert!(lock(&fixture.database.tables).effects.is_empty());
}

#[tokio::test]
async fn set_unknown_group_is_404_after_the_duration_check() {
    let fixture =
        super::support::Fixture::new(Vec::new(), Vec::new(), Vec::new(), Failures::default());
    let error = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, Some(5), None, None),
        &actor(),
    )
    .await
    .expect_err("no deployment carries the group");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        detail_message(error),
        "Access group 'production-models' not found"
    );
}

#[tokio::test]
async fn set_supplied_budget_id_wins_over_the_fields() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    let response = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(Some("budget-ext"), Some(7), None, None),
        &actor(),
    )
    .await
    .expect("the group exists");
    assert!(response.budget.is_none());
    let effects = lock(&fixture.database.tables).effects.clone();
    assert_eq!(effects.len(), 1);
    assert!(matches!(effects[0], Effect::LinkUpsert { .. }));
    let stored = lock(&fixture.database.tables)
        .links
        .get(GROUP)
        .cloned()
        .expect("the link row");
    assert_eq!(stored.budget_id.as_deref(), Some("budget-ext"));
}

#[tokio::test]
async fn set_creates_the_budget_before_linking_it() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, Some(10), Some(8), Some("30d")),
        &actor(),
    )
    .await
    .expect("the group exists");
    let effects = lock(&fixture.database.tables).effects.clone();
    match &effects[0] {
        Effect::BudgetCreate {
            created_by,
            updated_by,
            fields: written,
            ..
        } => {
            assert_eq!(created_by, "user-1");
            assert_eq!(updated_by, "user-1");
            assert_eq!(written.max_budget, Some(decimal(10)));
            assert_eq!(written.soft_budget, Some(decimal(8)));
            assert_eq!(written.budget_duration.as_deref(), Some("30d"));
        }
        Effect::BudgetUpdate { .. } | Effect::LinkUpsert { .. } | Effect::LinkDelete { .. } => {
            panic!("the budget is created first")
        }
    }
    assert!(matches!(effects[1], Effect::LinkUpsert { .. }));
}

#[tokio::test]
async fn set_updates_the_linked_budget_and_recomputes_its_reset() {
    let mut row = budget_row("budget-1", Some(decimal(5)));
    row.budget_duration = Some("7d".to_owned());
    let fixture = super::support::Fixture::new(
        deployments(),
        vec![row],
        vec![link(GROUP, Some("budget-1"), 2)],
        Failures::default(),
    );
    let supplied = request(None, Some(15), None, Some("30d"));
    let response = set_with(&fixture, &fixture.cache, &supplied, &actor())
        .await
        .expect("the group exists");
    let written = response.budget.expect("the updated budget");
    assert_eq!(written.max_budget, Some(decimal(15)));
    assert_eq!(written.budget_duration.as_deref(), Some("30d"));
    assert!(written.budget_reset_at.is_some());
    let effects = lock(&fixture.database.tables).effects.clone();
    match &effects[0] {
        Effect::BudgetUpdate {
            budget_id,
            budget_reset_at,
            fields: update_fields,
            ..
        } => {
            assert_eq!(budget_id, "budget-1");
            assert_eq!(update_fields.max_budget, Some(decimal(15)));
            assert!(budget_reset_at.is_some());
        }
        Effect::BudgetCreate { .. } | Effect::LinkUpsert { .. } | Effect::LinkDelete { .. } => {
            panic!("the linked budget is updated first")
        }
    }
}

#[tokio::test]
async fn set_explicit_budget_id_on_a_linked_group_is_internal_error() {
    let fixture = super::support::Fixture::new(
        deployments(),
        vec![budget_row("budget-1", Some(decimal(5)))],
        vec![link(GROUP, Some("budget-1"), 2)],
        Failures::default(),
    );
    let error = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(Some("budget-1"), None, None, None),
        &actor(),
    )
    .await
    .expect_err("the duplicate budget_id keyword fails before any write");
    assert_internal(error);
    assert!(lock(&fixture.database.tables).effects.is_empty());
}

#[tokio::test]
async fn set_actor_falls_back_to_the_proxy_admin_name() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    let actor = BudgetActor {
        user_id: None,
        admin_name: LITELLM_PROXY_ADMIN_NAME,
    };
    let supplied = request(None, Some(1), None, None);
    set_with(&fixture, &fixture.cache, &supplied, &actor)
        .await
        .expect("the group exists");
    let effects = lock(&fixture.database.tables).effects.clone();
    match &effects[0] {
        Effect::BudgetCreate {
            created_by,
            updated_by,
            ..
        } => {
            assert_eq!(created_by, LITELLM_PROXY_ADMIN_NAME);
            assert_eq!(updated_by, LITELLM_PROXY_ADMIN_NAME);
        }
        Effect::BudgetUpdate { .. } | Effect::LinkUpsert { .. } | Effect::LinkDelete { .. } => {
            panic!("the budget is created first")
        }
    }
    let created = lock(&fixture.database.tables)
        .links
        .get(GROUP)
        .cloned()
        .expect("the created link row");
    assert_eq!(
        created.created_by.as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
}

#[tokio::test]
async fn set_upsert_preserves_spend_and_created_by() {
    let fixture = super::support::Fixture::new(
        deployments(),
        vec![budget_row("budget-1", Some(decimal(5)))],
        vec![link(GROUP, Some("budget-1"), 3)],
        Failures::default(),
    );
    set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, None, Some(2), None),
        &actor(),
    )
    .await
    .expect("the group exists");
    let stored = lock(&fixture.database.tables)
        .links
        .get(GROUP)
        .cloned()
        .expect("the link row stays");
    assert_eq!(stored.spend, decimal(3));
    assert_eq!(stored.created_by.as_deref(), Some("seed"));
    assert_eq!(stored.updated_by.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn row_then_registry_eviction() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, Some(2), None, None),
        &actor(),
    )
    .await
    .expect("the group exists");
    let evictions = lock(&fixture.cache.evictions).clone();
    assert_eq!(evictions.len(), 1);
    assert_eq!(
        evictions[0],
        vec![
            super::support::BUDGET_KEY.to_owned(),
            super::support::REGISTRY_KEY.to_owned()
        ]
    );
    let effects = lock(&fixture.database.tables).effects.clone();
    assert!(matches!(effects.last(), Some(Effect::LinkUpsert { .. })));
}

#[tokio::test]
async fn cache_failure_keeps_link() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    let response = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &FailingCache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, Some(2), None, None),
        &actor(),
    )
    .await
    .expect("a failed eviction is best effort");
    let written = response.budget.expect("the linked budget");
    assert_eq!(written.max_budget, Some(decimal(2)));
    let stored = lock(&fixture.database.tables)
        .links
        .get(GROUP)
        .cloned()
        .expect("the link row stays");
    assert_eq!(stored.budget_id, Some(written.budget_id));
}

#[tokio::test]
async fn budget_write_survives_link_failure() {
    let failures = Failures::at(&[FailingCall::BudgetUpsert]);
    let fixture = super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), failures);
    let error = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, Some(9), None, None),
        &actor(),
    )
    .await
    .expect_err("the link write fails");
    assert_internal(error);
    let state = {
        let tables = lock(&fixture.database.tables);
        ScriptedState::from_tables(&tables.budgets, &tables.links)
    };
    assert_eq!(state.budgets.len(), 1);
    assert_eq!(state.budgets[0].max_budget, Some(decimal(9)));
    assert!(state.links.is_empty());
    assert!(lock(&fixture.cache.evictions).is_empty());
}

#[tokio::test]
async fn set_budget_write_failure_leaves_no_link() {
    let failures = Failures::at(&[FailingCall::BudgetCreate]);
    let fixture = super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), failures);
    let error = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, Some(9), None, None),
        &actor(),
    )
    .await
    .expect_err("the budget write fails");
    assert_internal(error);
    assert!(lock(&fixture.database.tables).links.is_empty());
    assert!(lock(&fixture.database.tables).effects.is_empty());
}

#[tokio::test]
async fn delete_removes_the_link_and_keeps_the_budget_rows() {
    let fixture = super::support::Fixture::new(
        deployments(),
        vec![budget_row("budget-1", Some(decimal(5)))],
        vec![link(GROUP, Some("budget-1"), 3)],
        Failures::default(),
    );
    let response = clear_budget(&fixture.database, &fixture.cache, GROUP)
        .await
        .expect("the group exists");
    let expected = DeleteBudgetResponse {
        access_group: GROUP.to_owned(),
        budget_deleted: true,
        message: "Budget for access group 'production-models' deleted successfully".to_owned(),
    };
    assert_eq!(response, expected);
    let state = {
        let tables = lock(&fixture.database.tables);
        ScriptedState::from_tables(&tables.budgets, &tables.links)
    };
    assert!(state.links.is_empty());
    assert_eq!(state.budgets.len(), 1);
    assert_eq!(state.budgets[0].budget_id, "budget-1");
    assert_eq!(
        lock(&fixture.cache.evictions)[0],
        vec![
            super::support::BUDGET_KEY.to_owned(),
            super::support::REGISTRY_KEY.to_owned()
        ]
    );
}

#[tokio::test]
async fn delete_false_response() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    let response = clear_budget(&fixture.database, &fixture.cache, GROUP)
        .await
        .expect("the group exists");
    assert!(!response.budget_deleted);
    assert_eq!(
        response.message,
        "Access group 'production-models' has no budget to delete"
    );
    assert_eq!(lock(&fixture.cache.evictions).len(), 1);
}

#[tokio::test]
async fn repository_error_not_swallowed() {
    let failures = Failures::at(&[FailingCall::BudgetDelete]);
    let fixture = super::support::Fixture::new(
        deployments(),
        Vec::new(),
        vec![link(GROUP, Some("budget-1"), 3)],
        failures,
    );
    let error = clear_budget(&fixture.database, &fixture.cache, GROUP)
        .await
        .expect_err("the delete fails");
    assert_internal(error);
    let stored = lock(&fixture.database.tables)
        .links
        .get(GROUP)
        .cloned()
        .expect("the link stays");
    assert_eq!(stored.spend, decimal(3));
}

#[tokio::test]
async fn delete_unknown_group_is_404() {
    let fixture =
        super::support::Fixture::new(Vec::new(), Vec::new(), Vec::new(), Failures::default());
    let error = clear_budget(&fixture.database, &fixture.cache, GROUP)
        .await
        .expect_err("no deployment carries the group");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
}

#[test]
fn decode_reports_forbidden_fields_after_the_field_errors() {
    let error =
        decode_access_group_budget(br#"{"tpm_limit": 5, "max_budget": -1, "rpm_limit": 6}"#)
            .expect_err("negative budgets and extra keys are rejected");
    assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let BudgetFailureBody::Validation(body) = error.into_body() else {
        panic!("expected the 422 list")
    };
    let kinds: Vec<&str> = body.detail.iter().map(|issue| issue.kind).collect();
    assert_eq!(
        kinds,
        vec!["greater_than_equal", "extra_forbidden", "extra_forbidden"]
    );
    assert_eq!(body.detail[0].loc, vec!["body", "max_budget"]);
    assert_eq!(body.detail[1].loc, vec!["body", "tpm_limit"]);
}

#[test]
fn decode_reports_wrong_types_in_field_order() {
    let error = decode_access_group_budget(
        br#"{"budget_duration": 7, "soft_budget": [], "max_budget": "x", "budget_id": 5}"#,
    )
    .expect_err("every field has the wrong type");
    let BudgetFailureBody::Validation(body) = error.into_body() else {
        panic!("expected the 422 list")
    };
    let reported: Vec<&str> = body
        .detail
        .iter()
        .map(|issue| issue.loc[1].as_str())
        .collect();
    assert_eq!(
        reported,
        vec!["budget_id", "max_budget", "soft_budget", "budget_duration"]
    );
}

#[test]
fn decode_missing_body_is_missing_at_body() {
    let error = decode_access_group_budget(b"").expect_err("no body");
    let BudgetFailureBody::Validation(body) = error.into_body() else {
        panic!("expected the 422 list")
    };
    assert_eq!(body.detail[0].kind, "missing");
    assert_eq!(body.detail[0].loc, vec!["body"]);
}

#[test]
fn decode_null_body_is_model_attributes_type() {
    let error = decode_access_group_budget(b"null").expect_err("a null body");
    let BudgetFailureBody::Validation(body) = error.into_body() else {
        panic!("expected the 422 list")
    };
    assert_eq!(body.detail[0].kind, "model_attributes_type");
    assert_eq!(body.detail[0].loc, vec!["body"]);
}

#[test]
fn decode_non_object_body_is_model_attributes_type() {
    let error = decode_access_group_budget(b"[1, 2]").expect_err("a list is not a model");
    let BudgetFailureBody::Validation(body) = error.into_body() else {
        panic!("expected the 422 list")
    };
    assert_eq!(body.detail[0].kind, "model_attributes_type");
    assert_eq!(body.detail[0].loc, vec!["body"]);
}

#[test]
fn decode_invalid_json_is_json_invalid() {
    let error = decode_access_group_budget(b"{not json").expect_err("invalid JSON");
    let BudgetFailureBody::Validation(body) = error.into_body() else {
        panic!("expected the 422 list")
    };
    assert_eq!(body.detail[0].kind, "json_invalid");
}

#[test]
fn decode_whitespace_only_body_is_json_invalid() {
    let error = decode_access_group_budget(b"  \n").expect_err("whitespace is not a body");
    let BudgetFailureBody::Validation(body) = error.into_body() else {
        panic!("expected the 422 list")
    };
    assert_eq!(body.detail[0].kind, "json_invalid");
}

#[test]
fn decode_keeps_zero_and_empty_text_as_supplied() {
    let decoded =
        decode_access_group_budget(br#"{"max_budget": 0, "budget_duration": "", "budget_id": ""}"#)
            .expect("declared types parse");
    assert_eq!(decoded.max_budget, Some(decimal(0)));
    assert_eq!(decoded.budget_duration.as_deref(), Some(""));
    assert_eq!(decoded.budget_id.as_deref(), Some(""));
}

#[test]
fn decode_all_null_fields_is_an_empty_request() {
    let decoded = decode_access_group_budget(
        br#"{"budget_id": null, "max_budget": null, "soft_budget": null, "budget_duration": null}"#,
    )
    .expect("declared nulls parse");
    assert!(decoded.is_empty());
    assert_eq!(decoded, AccessGroupBudgetRequest::default());
}

#[tokio::test]
async fn scripted_database_answers_each_seeded_table() {
    let fixture = super::support::Fixture::new(
        deployments(),
        vec![budget_row("budget-1", Some(decimal(5)))],
        vec![link(GROUP, Some("budget-1"), 3)],
        Failures::default(),
    );
    let found = fixture
        .database
        .deployment_find_unique("d1")
        .await
        .expect("the scripted deployment read")
        .expect("the seeded deployment");
    assert_eq!(found.model_name, "gpt-4o");
    let many = fixture
        .database
        .budget_find_many(BudgetInclude {
            litellm_budget_table: true,
        })
        .await
        .expect("the scripted budget read");
    assert_eq!(many.len(), 1);
    assert_eq!(many[0].access_group_name, GROUP);
}

#[tokio::test]
async fn set_empty_duration_is_rejected_before_the_lookup() {
    let fixture =
        super::support::Fixture::new(Vec::new(), Vec::new(), Vec::new(), Failures::default());
    let error = set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(None, None, None, Some("")),
        &actor(),
    )
    .await
    .expect_err("an empty duration is invalid");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        detail_message(error),
        "Invalid budget_duration ''. Use a format like '1h', '24h', '7d', or '30d'."
    );
}

#[tokio::test]
async fn set_standalone_budget_id_links_without_creating_a_budget() {
    let fixture =
        super::support::Fixture::new(deployments(), Vec::new(), Vec::new(), Failures::default());
    set_budget(
        &fixture.database,
        BudgetWriteDeps {
            writes: &fixture.database,
            cache: &fixture.cache,
            clock: fixture.clock(),
        },
        GROUP,
        &request(Some("budget-ext"), None, None, None),
        &actor(),
    )
    .await
    .expect("the group exists");
    let state = {
        let tables = lock(&fixture.database.tables);
        ScriptedState::from_tables(&tables.budgets, &tables.links)
    };
    assert!(state.budgets.is_empty());
    let linked = lock(&fixture.database.tables)
        .links
        .get(GROUP)
        .cloned()
        .expect("the link row");
    assert_eq!(linked.budget_id.as_deref(), Some("budget-ext"));
}

#[tokio::test]
async fn read_response_matches_the_shared_budget_projection() {
    let row = budget_row("budget-1", Some(decimal(12)));
    let fixture = super::support::Fixture::new(
        deployments(),
        vec![row.clone()],
        vec![link(GROUP, Some("budget-1"), 6)],
        Failures::default(),
    );
    let response: AccessGroupBudgetResponse = read_budget(&fixture.database, GROUP)
        .await
        .expect("the group exists");
    assert_eq!(response.spend, decimal(6));
    let projected = response.budget.expect("the budget");
    assert_eq!(projected.budget_id, row.budget_id);
    assert_eq!(projected.max_budget, row.max_budget);
}

#[test]
fn plan_rejects_a_supplied_id_only_when_the_group_is_linked() {
    let supplied = request(Some("budget-2"), None, None, None);
    let refused =
        plan_budget(&supplied, Some("budget-1")).expect_err("the duplicate keyword fails");
    assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let unlinked = plan_budget(&supplied, None).expect("an unlinked group links the supplied id");
    assert!(matches!(unlinked, BudgetPlan::Link(Some(id)) if id == "budget-2"));
}

#[test]
fn unlinked_group_links_nothing_only_when_no_budget_field_is_supplied() {
    let nothing = plan_budget(&request(None, None, None, None), None).expect("nothing to write");
    assert!(matches!(nothing, BudgetPlan::Link(None)));
    let zero = plan_budget(&request(None, Some(0), None, None), None).expect("zero is supplied");
    assert!(matches!(zero, BudgetPlan::Create(_)));
    let empty_text =
        plan_budget(&request(None, None, None, Some("")), None).expect("empty text is supplied");
    assert!(matches!(empty_text, BudgetPlan::Create(_)));
    let decoded = decode_access_group_budget(br#"{"max_budget": 0}"#).expect("a zero budget");
    assert_eq!(decoded.fields(), fields(Some(decimal(0)), None, None));
}
