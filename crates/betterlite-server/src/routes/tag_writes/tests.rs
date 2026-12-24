#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Extension;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::tag_writes::decode::decode_tag_request;
use betterlite_server_management::tag_writes::error::TagWriteError;
use betterlite_server_management::tag_writes::ports::{
    BudgetHandoff as _, DeploymentLookup as _, TagDeployment, TagStore,
};
use betterlite_server_management::tag_writes::records::TagRecord;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use betterlite_server_spend::member_budget_patch::error::MemberBudgetError;
use betterlite_server_spend::member_budget_patch::ports::BudgetTable as _;
use chrono::{NaiveDateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use tower::ServiceExt as _;

use super::ConfiguredDeployments;
use super::budget::{SpendBudgetHandoff, TagBudgetTable};
use super::http;
use super::state::{NoopTagCache, TagWriteState};
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::auth::route_match::admit;
use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::routes::tests::state_for;

// The three writes share one route handler, so the store answers an existing tag only when a test says so.
struct StubStore {
    existing: bool,
}

#[async_trait]
impl TagStore for StubStore {
    async fn find_tag(&self, name: &str) -> Result<Option<TagRecord>, TagWriteError> {
        if self.existing {
            Ok(Some(record(name)))
        } else {
            Ok(None)
        }
    }

    async fn create_tag(
        &self,
        _data: BTreeMap<String, JsonData>,
    ) -> Result<TagRecord, TagWriteError> {
        Ok(record("alpha"))
    }

    async fn update_tag(
        &self,
        name: &str,
        _data: BTreeMap<String, JsonData>,
    ) -> Result<Option<TagRecord>, TagWriteError> {
        Ok(Some(record(name)))
    }

    async fn delete_tag(&self, _name: &str) -> Result<bool, TagWriteError> {
        Ok(true)
    }

    async fn model_names(
        &self,
        _model_ids: &[String],
    ) -> Result<BTreeMap<String, String>, TagWriteError> {
        Ok(BTreeMap::new())
    }

    async fn model_params(&self, _model_id: &str) -> Result<Option<JsonData>, TagWriteError> {
        Ok(None)
    }

    async fn store_model_params(
        &self,
        _model_id: &str,
        _params: JsonData,
    ) -> Result<(), TagWriteError> {
        Ok(())
    }
}

fn record(name: &str) -> TagRecord {
    TagRecord {
        tag_name: name.to_owned(),
        description: None,
        models: None,
        budget_id: None,
        created_at: Timestamp::Naive(naive("2026-01-01T00:00:00")),
        updated_at: Timestamp::Naive(naive("2026-01-01T00:00:00")),
        created_by: None,
    }
}

fn naive(text: &str) -> NaiveDateTime {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").unwrap()
}

// No caller carries a budget field, so the handoff never reaches the tag budget table here.
fn mounted(existing: bool) -> Router {
    let state = TagWriteState {
        store: Some(Arc::new(StubStore { existing })),
        cache: Arc::new(NoopTagCache),
        deployments: Arc::new(ConfiguredDeployments {
            deployments: None,
            server: None,
        }),
        budgets: None,
        budget_table: Arc::new(TagBudgetTable { stores: None }),
        reset: BudgetResetSettings::default(),
        database: TimeZoneDatabase::none(),
        router_configured: true,
    };
    http::mount(Arc::new(state))
}

async fn send(router: Router, path: &str, body: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn create_answers_the_created_tag() {
    let (status, body) = send(
        mounted(false).layer(Extension(master_caller())),
        "/tag/new",
        r#"{"name":"alpha","description":"first"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Tag alpha created successfully"));
}

#[tokio::test]
async fn update_answers_the_updated_tag() {
    let (status, body) = send(
        mounted(true).layer(Extension(master_caller())),
        "/tag/update",
        r#"{"name":"alpha","description":"second"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Tag alpha updated successfully"));
}

#[tokio::test]
async fn delete_answers_the_deleted_tag() {
    let (status, body) = send(
        mounted(true).layer(Extension(master_caller())),
        "/tag/delete",
        r#"{"name":"alpha"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Tag alpha deleted successfully"));
}

// The auth stage always attaches the caller; without one the handler answers the shared internal 500 body.
#[tokio::test]
async fn a_missing_caller_answers_the_internal_error_body() {
    let (status, body) = send(mounted(false), "/tag/new", r#"{"name":"alpha"}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, "Internal Server Error");
}

#[tokio::test]
async fn a_wrong_typed_name_answers_the_validation_error() {
    let (status, body) = send(
        mounted(false).layer(Extension(master_caller())),
        "/tag/new",
        r#"{"name":5}"#,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = validation_issue(&body);
    assert_eq!(issue["type"], "value_error");
    assert_eq!(issue["loc"][0], "body");
    let message = issue["msg"].as_str().expect("the validation message");
    assert!(
        message.contains("name"),
        "the message names the field: {message}"
    );
}

#[tokio::test]
async fn a_body_that_is_not_json_answers_the_validation_error() {
    let (status, body) = send(
        mounted(false).layer(Extension(master_caller())),
        "/tag/new",
        "not json",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = validation_issue(&body);
    assert_eq!(issue["type"], "json_invalid");
    assert_eq!(issue["loc"][0], "body");
    assert_eq!(issue["msg"], "JSON decode error");
}

fn validation_issue(body: &str) -> JsonValue {
    let parsed: JsonValue = serde_json::from_str(body).expect("the validation body");
    parsed["detail"][0].clone()
}

// LiteLLM's route tables carry no tag write, so the route match stage admits all three paths itself.
#[rstest]
#[case::tag_new("/tag/new")]
#[case::tag_update("/tag/update")]
#[case::tag_delete("/tag/delete")]
fn the_route_match_admits_every_tag_write_route(#[case] path: &str) {
    admit(path, "POST").unwrap();
}

fn deployment_set(rows: &str) -> DeploymentSet {
    let records: Vec<JsonObject> = serde_json::from_str(rows).unwrap();
    DeploymentSet::from_records(&records).unwrap()
}

#[test]
fn an_id_and_a_name_resolve_to_the_configured_deployment() {
    let deployments = deployment_set(
        r#"[{"model_name":"shared-name","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"deployment-1"}}]"#,
    );
    let lookup = ConfiguredDeployments {
        deployments: Some(deployments),
        server: None,
    };
    let expected = vec![TagDeployment {
        model_id: String::from("deployment-1"),
    }];
    assert_eq!(lookup.deployments_by_model("deployment-1"), expected);
    assert_eq!(lookup.deployments_by_model("shared-name"), expected);
    assert!(lookup.deployments_by_model("absent-name").is_empty());
}

#[test]
fn no_model_list_has_no_deployments() {
    let lookup = ConfiguredDeployments {
        deployments: None,
        server: None,
    };
    assert!(lookup.deployments_by_model("shared-name").is_empty());
}

// LiteLLM reads the live llm_router, which the model management API fills from LiteLLM_ProxyModelTable; this route reads only the configured model_list, so a database-only deployment stays untagged. docs/deviations/B1603.yaml records it.
#[test]
fn a_database_only_deployment_is_not_resolved() {
    let deployments = deployment_set(
        r#"[{"model_name":"shared-name","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"deployment-1"}}]"#,
    );
    let lookup = ConfiguredDeployments {
        deployments: Some(deployments),
        server: None,
    };
    assert!(lookup.deployments_by_model("database-only").is_empty());
}

// get_llm_provider infers openai for a bare gpt-4o, so PatternRouter.get_pattern reaches the configured openai/* deployment.
#[test]
fn a_bare_model_name_reaches_a_wildcard_deployment() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list:\n  - model_name: openai/*\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: pattern-1\n")
    .expect("the pattern model list");
    let deployments = DeploymentSet::from_config(&config).expect("the pattern lookup");
    let lookup = ConfiguredDeployments {
        deployments: Some(deployments),
        server: Some(state_for(&config)),
    };
    assert_eq!(
        lookup.deployments_by_model("gpt-4o"),
        vec![TagDeployment {
            model_id: String::from("pattern-1"),
        }]
    );
}

#[tokio::test]
async fn the_budget_table_answers_an_access_error_without_a_database() {
    let table = TagBudgetTable { stores: None };
    let find_error = table.find_unique("tag-budget").await.unwrap_err();
    assert!(matches!(
        &find_error,
        MemberBudgetError::Access(DbError::NoDbConnected)
    ));
    let update_error = table
        .update("tag-budget", BTreeMap::new())
        .await
        .unwrap_err();
    assert!(matches!(
        &update_error,
        MemberBudgetError::Access(DbError::NoDbConnected)
    ));
}

// A caller carrying max_budget asks the handoff to create a budget row, which needs the database.
#[tokio::test]
async fn the_tag_budget_handoff_answers_the_database_error() {
    let auth = master_caller();
    let caller = Caller::from_principal(&auth.principal).unwrap();
    let table = TagBudgetTable { stores: None };
    let settings = BudgetResetSettings::default();
    let database = TimeZoneDatabase::none();
    let handoff = SpendBudgetHandoff {
        budgets: None,
        table: &table,
        caller: &caller,
        clock: BudgetResetClock {
            now: Utc::now(),
            settings: &settings,
            database: &database,
        },
    };
    let request = decode_tag_request(br#"{"name":"alpha","max_budget":5}"#).unwrap();
    let error = handoff
        .budget_for_tag(&request, None, false)
        .await
        .unwrap_err();
    assert!(!error.detail().is_empty());
}
