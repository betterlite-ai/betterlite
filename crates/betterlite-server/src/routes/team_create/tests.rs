#![cfg(test)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Extension, State};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::auth_context_sources::router_settings::MAX_ROUTER_SETTINGS_BYTES;
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::duration::error::DurationError;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::decoder::TeamRowError;
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::member_row_write::ports::{
    MemberBudgetRequest, MemberBudgetSelection as _,
};
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use betterlite_server_management::team_create::error::TeamCreateError;
use betterlite_server_management::team_member_budgets::error::{
    BudgetWriteError, TeamMemberBudgetError,
};
use betterlite_server_management::team_member_budgets::ports::MemberBudgetWrites as _;
use betterlite_server_spend::budget_api::error::BudgetApiError;
use betterlite_server_spend::budget_api::row::BudgetRow;
use betterlite_server_spend::budget_api::store::{BudgetStore, BudgetStoreError};
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use betterlite_server_spend::member_budget_patch::ports::BudgetTable as _;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::routes::tests::{empty_config, state_for};
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

use super::budget::{TeamBudgetSelection, TeamBudgetWrites, budget_write_error};
use super::{actor_name, new_team, respond, routes};
use crate::state::audit_sink::Slot as AuditSinkSlot;

#[test]
fn create_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let engine = super::engine::build(&state);
    let audit = engine
        .audit
        .as_ref()
        .expect("a writer store makes the route audit");
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(&audit.sink, &parts.sink));
    assert!(Arc::ptr_eq(&audit.spawner, &parts.spawner));
}

async fn call(body: Bytes, token: Option<UserAPIKeyAuth>) -> Response {
    let state = state_for(&empty_config());
    let engine = Arc::new(super::engine::build(&state));
    let (parts, _body) = Request::builder()
        .method(Method::POST)
        .body(Body::empty())
        .unwrap()
        .into_parts();
    Box::pin(new_team(
        State(engine),
        parts,
        None,
        token.map(Extension),
        body,
    ))
    .await
}

async fn text_of(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn create_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let shared = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.invalidation))
        .expect("the installed slot hands out its writer");
    let engine = super::engine::build(&state);
    let invalidation = engine
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
}

#[tokio::test]
async fn missing_caller_is_unauthorized() {
    let response = call(Bytes::from_static(b"{}"), None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let text = text_of(response).await;
    assert!(text.contains("auth_error"), "got {text}");
}

#[tokio::test]
async fn registered_route_answers_without_a_caller() {
    let state = state_for(&empty_config());
    let application = routes(&state);
    let response = application
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/team/new")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let text = text_of(response).await;
    assert!(text.contains("the API key is not valid"), "got {text}");
}

#[tokio::test]
async fn non_post_method_is_not_allowed() {
    let state = state_for(&empty_config());
    let response = routes(&state)
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/team/new")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response
            .headers()
            .get(header::ALLOW)
            .and_then(|value| value.to_str().ok()),
        Some("POST")
    );
    assert!(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn caller_route_for_the_same_path_wins_the_merge() {
    let state = state_for(&empty_config());
    let application = Router::new()
        .route("/team/new", post(|| async { "caller" }))
        .merge(routes(&state));
    let response = application
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/team/new")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text_of(response).await, "caller");
}

#[tokio::test]
async fn missing_database_is_internal_server_error() {
    let token = constructed_identity(None, Some(UserRole::InternalUser), None).unwrap();
    let response = call(
        Bytes::from_static(br#"{"team_alias": "no-db"}"#),
        Some(token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = text_of(response).await;
    assert!(text.contains("No db connected"), "got {text}");
    assert!(text.contains("internal_server_error"), "got {text}");
}

#[tokio::test]
async fn malformed_json_is_unprocessable() {
    let token = constructed_identity(None, Some(UserRole::InternalUser), None).unwrap();
    let response = call(Bytes::from_static(b"{"), Some(token)).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let text = text_of(response).await;
    assert!(text.contains("detail"), "got {text}");
}

#[tokio::test]
async fn oversized_router_settings_are_rejected_before_decode() {
    let token = constructed_identity(None, Some(UserRole::InternalUser), None).unwrap();
    let oversized = format!(
        r#"{{"team_id":"team-a","router_settings":{{"weights":{{"public":{{"dep":1}}}},"pad":"{}"}}}}"#,
        "x".repeat(MAX_ROUTER_SETTINGS_BYTES)
    );
    let response = call(Bytes::from(oversized.into_bytes()), Some(token)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = text_of(response).await;
    assert!(
        text.contains("router settings exceed one MiB"),
        "got {text}"
    );
}

fn key_caller(user_id: Option<&str>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    if let Some(present) = user_id {
        fields.insert("user_id".to_owned(), JsonData::String(present.to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

#[test]
fn actor_name_reads_the_key_user() {
    assert_eq!(
        actor_name(&key_caller(Some("caller-user")), "admin-name"),
        "caller-user"
    );
    assert_eq!(
        actor_name(&key_caller(Some("")), "admin-name"),
        "admin-name"
    );
    assert_eq!(actor_name(&key_caller(None), "admin-name"), "admin-name");
}

#[test]
fn facts_name_each_failure_class() {
    let database = respond::facts(&TeamCreateError::NoDatabase);
    assert_eq!(database.class_name, "InternalServerError");
    assert_eq!(database.status_code, Some(500));
    assert_eq!(database.message.as_deref(), Some("No db connected"));
    let refusal = respond::facts(&TeamCreateError::Http {
        status: 400,
        message: String::from("a refused team"),
    });
    assert_eq!(refusal.class_name, "HTTPException");
    assert_eq!(refusal.status_code, Some(400));
    assert_eq!(refusal.message.as_deref(), Some("a refused team"));
    let failure = respond::facts(&TeamCreateError::Row(TeamRowError::NotAnObject));
    assert_eq!(failure.class_name, "InternalServerError");
    assert_eq!(failure.status_code, Some(500));
    assert_eq!(
        failure.message.as_deref(),
        Some("input needs to be a dictionary")
    );
}

fn notices() -> BugReportNotices {
    BugReportNotices {
        enabled: false,
        snapshot: ProxyConfigSnapshot::default(),
        dockerenv: PathBuf::from("/nonexistent/.dockerenv"),
    }
}

#[tokio::test]
async fn internal_error_answers_the_generic_500() {
    let response = respond::internal_error();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = text_of(response).await;
    assert!(text.contains("Internal Server Error"), "got {text}");
    assert!(text.contains("\"500\""), "got {text}");
}

#[tokio::test]
async fn render_keeps_each_error_status_and_message() {
    let missing = respond::render(&notices(), &TeamCreateError::NoDatabase);
    assert_eq!(missing.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let missing_text = text_of(missing).await;
    assert!(
        missing_text.contains("No db connected"),
        "got {missing_text}"
    );

    let refused = respond::render(
        &notices(),
        &TeamCreateError::Http {
            status: 400,
            message: String::from("soft_budget too high"),
        },
    );
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let refused_text = text_of(refused).await;
    assert!(
        refused_text.contains("soft_budget too high"),
        "got {refused_text}"
    );

    let failed = respond::render(
        &notices(),
        &TeamCreateError::Row(TeamRowError::MissingTeamId),
    );
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let failed_text = text_of(failed).await;
    assert!(
        failed_text.contains("team_id is required"),
        "got {failed_text}"
    );
}

struct FakeBudgetStore {
    id: Option<String>,
}

fn stored_row(id: Option<&str>) -> BudgetRow {
    BudgetRow {
        budget_id: id.map(str::to_owned),
        max_budget: None,
        soft_budget: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        model_max_budget: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_models: None,
        temp_budget_increase: None,
        temp_budget_expiry: None,
        created_at: String::from("2026-01-02T03:04:05Z"),
        created_by: String::from("caller"),
        updated_at: String::from("2026-01-02T03:04:05Z"),
        updated_by: String::from("caller"),
        organization: None,
        projects: None,
        keys: None,
        end_users: None,
        tags: None,
        model_access_groups: None,
        team_membership: None,
        organization_membership: None,
    }
}

#[async_trait]
impl BudgetStore for FakeBudgetStore {
    async fn create(
        &self,
        _values: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BudgetStoreError> {
        Ok(stored_row(self.id.as_deref()))
    }

    async fn update(
        &self,
        _budget_id: &str,
        _values: BTreeMap<String, JsonData>,
    ) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(Some(stored_row(self.id.as_deref())))
    }

    async fn find_one(&self, _budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(None)
    }

    async fn find_many(&self, _budget_ids: &[String]) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        Ok(Vec::new())
    }

    async fn list(&self) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        Ok(Vec::new())
    }

    async fn delete(&self, _budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(None)
    }
}

fn reset_clock<'clock>(
    settings: &'clock BudgetResetSettings,
    database: &'clock TimeZoneDatabase,
) -> BudgetResetClock<'clock> {
    BudgetResetClock {
        now: Utc::now(),
        settings,
        database,
    }
}

#[tokio::test]
async fn budget_writes_return_the_created_budget_id() {
    let store = FakeBudgetStore {
        id: Some(String::from("budget-9")),
    };
    let settings = BudgetResetSettings::default();
    let database = TimeZoneDatabase::from_env();
    let writes = TeamBudgetWrites {
        store: &store,
        actor: String::from("caller"),
        clock: reset_clock(&settings, &database),
    };
    let created = serde_json::from_str::<BudgetNewRequest>(r#"{"max_budget": 5}"#).unwrap();
    assert_eq!(writes.new_budget(created).await.unwrap(), "budget-9");
    let updated =
        serde_json::from_str::<BudgetNewRequest>(r#"{"budget_id": "budget-9", "max_budget": 6}"#)
            .unwrap();
    assert_eq!(writes.update_budget(updated).await.unwrap(), "budget-9");
}

#[tokio::test]
async fn budget_write_without_a_budget_id_is_rejected() {
    let store = FakeBudgetStore { id: None };
    let settings = BudgetResetSettings::default();
    let database = TimeZoneDatabase::from_env();
    let writes = TeamBudgetWrites {
        store: &store,
        actor: String::from("caller"),
        clock: reset_clock(&settings, &database),
    };
    let created = serde_json::from_str::<BudgetNewRequest>(r#"{"max_budget": 5}"#).unwrap();
    let error = writes.new_budget(created).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("the budget row has no budget id"),
        "got {error}"
    );
}

#[rstest]
#[case::bad_request(
    BudgetApiError::BadRequest {
        detail: String::from("max_budget must be a non-negative finite number"),
    },
    "max_budget must be a non-negative finite number"
)]
#[case::duplicate(
    BudgetApiError::Duplicate {
        budget_id: String::from("team-budget-1"),
    },
    "Budget with id 'team-budget-1' already exists."
)]
fn budget_write_refusals_keep_their_bad_request_detail(
    #[case] failure: BudgetApiError,
    #[case] detail: &str,
) {
    let write_error = budget_write_error(failure);
    assert!(matches!(
        &write_error,
        TeamMemberBudgetError::Budget(BudgetWriteError::Rejected { .. })
    ));
    let team_error = TeamCreateError::from(write_error);
    assert_eq!(team_error.status(), 400);
    assert_eq!(team_error.to_string(), detail);
}

#[rstest]
#[case::db_not_connected(BudgetApiError::DbNotConnected {
    status: StatusCode::INTERNAL_SERVER_ERROR,
})]
#[case::no_db_connected(BudgetApiError::NoDbConnected)]
#[case::missing_row(BudgetApiError::MissingRow)]
#[case::caller(BudgetApiError::Caller(
    serde_json::from_str::<i32>("not-json").unwrap_err()
))]
#[case::store(BudgetApiError::Store(BudgetStoreError::MissingRow))]
#[case::reset(BudgetApiError::Reset(DurationError::CalendarOverflow))]
fn budget_write_errors_classify_like_litellm(#[case] failure: BudgetApiError) {
    let message = failure.to_string();
    let write_error = budget_write_error(failure);
    assert!(matches!(
        &write_error,
        TeamMemberBudgetError::Budget(BudgetWriteError::Failed(_))
    ));
    let team_error = TeamCreateError::from(write_error);
    assert_eq!(team_error.status(), 500);
    assert_eq!(team_error.to_string(), message);
}

#[tokio::test]
async fn failed_budget_write_renders_the_internal_server_error_500() {
    let error = TeamCreateError::from(budget_write_error(BudgetApiError::Store(
        BudgetStoreError::MissingRow,
    )));
    let response = respond::render(&notices(), &error);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = text_of(response).await;
    assert!(text.contains("internal_server_error"), "got {text}");
    assert!(text.contains("create returned no budget row"), "got {text}");
}

#[tokio::test]
async fn duplicate_budget_write_answers_the_bad_request_detail() {
    let error = TeamCreateError::from(budget_write_error(BudgetApiError::Duplicate {
        budget_id: String::from("team-budget-1"),
    }));
    let response = respond::render(&notices(), &error);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = text_of(response).await;
    assert!(
        text.contains("Budget with id 'team-budget-1' already exists."),
        "got {text}"
    );
}

#[tokio::test]
async fn selection_without_a_database_reports_the_access_failure() {
    let store = PostgresStore { pool: None };
    let availability = Availability::default();
    let settings = BudgetResetSettings::default();
    let database = TimeZoneDatabase::from_env();
    let selection = TeamBudgetSelection {
        client: PrismaClient {
            writer: &store,
            reader: &store,
            availability: &availability,
        },
        clock: reset_clock(&settings, &database),
    };
    selection.find_unique("budget-9").await.unwrap_err();
    selection.create(BTreeMap::new()).await.unwrap_err();
    selection
        .update("budget-9", BTreeMap::new())
        .await
        .unwrap_err();
    let allowed: Vec<String> = Vec::new();
    let request = MemberBudgetRequest {
        max_budget_in_team: Some(Amount(Decimal::from(5_i32))),
        allowed_models: Some(allowed.as_slice()),
        budget_duration: None,
        default_team_budget_id: None,
        actor: "caller",
    };
    selection.resolve(&request, None).await.unwrap_err();
}
