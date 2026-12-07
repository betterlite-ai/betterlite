#![cfg(test)]

use std::collections::BTreeMap;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::duration::error::DurationError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_management::customer_create::cache::{
    EndUserCacheEviction, NoopEndUserCache,
};
use betterlite_server_management::customer_create::error::{
    CacheEvictionError, CustomerCreateError, StoreError,
};
use betterlite_server_management::customer_create::rows::{CustomerResponse, blocked_row};
use betterlite_server_management::customer_create::service::unblock_error_message;
use betterlite_server_management::customer_create::store::CustomerStore;
use betterlite_server_management::object_permissions::ambiguity::AmbiguityError;
use betterlite_server_management::object_permissions::error::ObjectPermissionError;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::auth::auth_identity::AuthContext;

use super::error::create_error;
use super::http;
use super::router_model_names;
use super::state::CustomerRouteState;

fn caller() -> AuthContext {
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","roles":[],"auth_method":"api_key"}"#,
    )
    .expect("the test principal");
    AuthContext { principal }
}

fn customer(user_id: &str) -> CustomerResponse {
    CustomerResponse {
        user_id: user_id.to_owned(),
        blocked: PydanticBool(false),
        alias: None,
        spend: Decimal::ZERO,
        allowed_model_region: None,
        default_model: None,
        budget_id: None,
        litellm_budget_table: None,
        object_permission_id: None,
        object_permission: None,
    }
}

fn blocked(user_id: &str) -> LiteLLMEndUserTable {
    let text = format!(r#"{{"user_id": "{user_id}", "blocked": true}}"#);
    let value: JsonData = serde_json::from_str(&text).expect("the block row");
    blocked_row(value).expect("the block row decodes")
}

fn state(
    store: Option<Arc<dyn CustomerStore>>,
    cache: Arc<dyn EndUserCacheEviction>,
    models: &[&str],
) -> CustomerRouteState {
    CustomerRouteState {
        store,
        cache,
        router_configured: !models.is_empty(),
        model_names: models.iter().map(|name| (*name).to_owned()).collect(),
        budget_reset: BudgetResetSettings::default(),
        timezone: TimeZoneDatabase::from_env(),
        diagnostics: Arc::new(BugReportNotices {
            enabled: false,
            snapshot: ProxyConfigSnapshot::default(),
            dockerenv: PathBuf::from("/nonexistent/.dockerenv"),
        }),
    }
}

fn app(store: Option<Arc<dyn CustomerStore>>, models: &[&str]) -> Router {
    let state = state(store, Arc::new(NoopEndUserCache), models);
    http::mount(Arc::new(state))
}

async fn post(
    application: Router,
    path: &str,
    body: &str,
    context: Option<AuthContext>,
) -> (StatusCode, JsonValue) {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    if let Some(auth) = context {
        request.extensions_mut().insert(auth);
    }
    let response = application
        .oneshot(request)
        .await
        .expect("the route answers");
    body_of(response).await
}

async fn body_of(response: Response) -> (StatusCode, JsonValue) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    let value = serde_json::from_slice(&bytes).unwrap_or(JsonValue::Null);
    (status, value)
}

#[derive(Default)]
struct RecordingCache {
    calls: Mutex<Vec<Vec<String>>>,
}

impl RecordingCache {
    fn take(&self) -> Vec<Vec<String>> {
        mem::take(&mut self.calls.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl EndUserCacheEviction for RecordingCache {
    async fn evict(&self, keys: &[String]) -> Result<(), CacheEvictionError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(keys.to_vec());
        Ok(())
    }
}

struct StoredCustomer {
    response: CustomerResponse,
}

#[async_trait]
impl CustomerStore for StoredCustomer {
    async fn upsert_blocked(&self, user_id: &str) -> Result<LiteLLMEndUserTable, StoreError> {
        Ok(blocked(user_id))
    }

    async fn create_budget(&self, _data: BTreeMap<String, JsonData>) -> Result<String, StoreError> {
        Ok("budget-route".to_owned())
    }

    async fn create_end_user(
        &self,
        _data: BTreeMap<String, JsonData>,
    ) -> Result<CustomerResponse, StoreError> {
        Ok(self.response.clone())
    }

    async fn set_object_permission(
        &self,
        _data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError> {
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FailingStep {
    Budget,
    Customer,
    Block,
}

struct FailingResult {
    fails: FailingStep,
}

impl FailingResult {
    fn failed(&self, step: FailingStep, message: &str) -> Result<(), StoreError> {
        if self.fails == step {
            return Err(StoreError::Unavailable {
                message: message.to_owned(),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl CustomerStore for FailingResult {
    async fn upsert_blocked(&self, user_id: &str) -> Result<LiteLLMEndUserTable, StoreError> {
        self.failed(FailingStep::Block, "the block upsert failed")?;
        Ok(blocked(user_id))
    }

    async fn create_budget(&self, _data: BTreeMap<String, JsonData>) -> Result<String, StoreError> {
        self.failed(FailingStep::Budget, "the budget insert failed")?;
        Ok("budget-route".to_owned())
    }

    async fn create_end_user(
        &self,
        _data: BTreeMap<String, JsonData>,
    ) -> Result<CustomerResponse, StoreError> {
        self.failed(FailingStep::Customer, "the customer insert failed")?;
        Ok(customer("route-customer"))
    }

    async fn set_object_permission(
        &self,
        _data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError> {
        Ok(())
    }
}

#[rstest]
#[case("/customer/new")]
#[case("/end_user/new")]
#[tokio::test]
async fn create_paths_are_registered(#[case] path: &str) {
    let store: Arc<dyn CustomerStore> = Arc::new(StoredCustomer {
        response: customer("case-user"),
    });
    let application = app(Some(store), &[]);
    let (status, body) = post(
        application,
        path,
        r#"{"user_id": "case-user"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{path}");
    assert_eq!(body["user_id"], "case-user", "{path}");
}

#[rstest]
#[case("/customer/block")]
#[case("/end_user/block")]
#[tokio::test]
async fn block_paths_are_registered(#[case] path: &str) {
    let cache = Arc::new(RecordingCache::default());
    let cache_handle: Arc<RecordingCache> = Arc::clone(&cache);
    let cache_port: Arc<dyn EndUserCacheEviction> = cache_handle;
    let application = http::mount(Arc::new(state(
        Some(Arc::new(StoredCustomer {
            response: customer("case-user"),
        })),
        cache_port,
        &[],
    )));
    let (status, body) = post(
        application,
        path,
        r#"{"user_ids": ["a", "b"]}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{path}");
    assert_eq!(body["blocked_users"][0]["user_id"], "a", "{path}");
    assert_eq!(body["blocked_users"][1]["user_id"], "b", "{path}");
    assert!(
        body["blocked_users"][0]["blocked"].as_bool().unwrap(),
        "{path}"
    );
    assert_eq!(
        cache.take(),
        vec![vec![
            "end_user_id:a".to_owned(),
            "end_user_id:b".to_owned(),
            "end_user_restricted_registry".to_owned(),
        ]]
    );
}

#[rstest]
#[case("/customer/unblock")]
#[case("/end_user/unblock")]
#[tokio::test]
async fn unblock_paths_are_registered(#[case] path: &str) {
    let application = app(None, &[]);
    let (status, body) = post(application, path, r#"{"user_ids": ["a"]}"#, Some(caller())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    assert_eq!(body["detail"]["error"], unblock_error_message(), "{path}");
}

#[rstest]
#[case("/customer/new", r#"{"user_id": "case-user"}"#)]
#[case("/end_user/new", r#"{"user_id": "case-user"}"#)]
#[case("/customer/block", r#"{"user_ids": ["a"]}"#)]
#[case("/end_user/block", r#"{"user_ids": ["a"]}"#)]
#[case("/customer/unblock", r#"{"user_ids": ["a"]}"#)]
#[case("/end_user/unblock", r#"{"user_ids": ["a"]}"#)]
#[tokio::test]
async fn missing_caller_falls_back_to_the_shared_internal_error(
    #[case] path: &str,
    #[case] body: &str,
) {
    // the auth stage rejects a missing bearer before the handler runs, so this is only the wiring fallback
    let store: Arc<dyn CustomerStore> = Arc::new(StoredCustomer {
        response: customer("case-user"),
    });
    let application = app(Some(store), &[]);
    let (status, _) = post(application, path, body, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
}

#[tokio::test]
async fn create_without_database_reports_the_proxy_diagnostic() {
    let application = app(None, &[]);
    let (status, body) = post(
        application,
        "/customer/new",
        r#"{"user_id": "case-user"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn block_without_database_reports_the_block_diagnostic() {
    let application = app(None, &[]);
    let (status, body) = post(
        application,
        "/end_user/block",
        r#"{"user_ids": ["a"]}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["detail"]["error"], "Postgres DB Not connected");
}

#[tokio::test]
async fn block_failure_becomes_a_500_detail_error() {
    let store: Arc<dyn CustomerStore> = Arc::new(FailingResult {
        fails: FailingStep::Block,
    });
    let application = app(Some(store), &[]);
    let (status, body) = post(
        application,
        "/customer/block",
        r#"{"user_ids": ["a"]}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        "the customer store is unavailable: the block upsert failed"
    );
}

#[tokio::test]
async fn unblock_parses_the_body_before_the_enterprise_error() {
    let application = app(None, &[]);
    let (status, body) = post(
        application.clone(),
        "/customer/unblock",
        "{",
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "json_invalid");
    assert_eq!(body["detail"][0]["msg"], "JSON decode error");
    let (shape_status, shape_body) =
        post(application, "/customer/unblock", "{}", Some(caller())).await;
    assert_eq!(shape_status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(shape_body["detail"][0]["type"], "value_error");
    assert!(
        shape_body["detail"][0]["msg"]
            .as_str()
            .unwrap()
            .starts_with("Value error, ")
    );
}

#[tokio::test]
async fn malformed_customer_bodies_are_validation_errors() {
    let store: Arc<dyn CustomerStore> = Arc::new(StoredCustomer {
        response: customer("case-user"),
    });
    let application = app(Some(store), &[]);
    let (status, body) = post(
        application.clone(),
        "/end_user/new",
        "not json",
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["msg"], "JSON decode error");
    let (both_status, both_body) = post(
        application,
        "/end_user/new",
        r#"{"user_id": "case-user", "max_budget": 1, "budget_id": "b"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(both_status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        both_body["detail"][0]["msg"],
        "Value error, Set either 'max_budget' or 'budget_id', not both."
    );
}

#[tokio::test]
async fn create_default_model_without_a_router_is_422() {
    let store: Arc<dyn CustomerStore> = Arc::new(StoredCustomer {
        response: customer("case-user"),
    });
    let application = app(Some(store), &[]);
    let (status, body) = post(
        application,
        "/customer/new",
        r#"{"user_id": "case-user", "default_model": "some-model"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["code"], "422");
    assert_eq!(body["error"]["param"], JsonValue::Null);
    assert_eq!(
        body["error"]["message"],
        CommonProxyErrors::NoLlmRouter.as_str()
    );
}

#[tokio::test]
async fn create_unknown_default_model_is_422() {
    let store: Arc<dyn CustomerStore> = Arc::new(StoredCustomer {
        response: customer("case-user"),
    });
    let application = app(Some(store), &["known-model"]);
    let (status, body) = post(
        application,
        "/customer/new",
        r#"{"user_id": "case-user", "default_model": "other-model"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "422");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("Default Model not on proxy."));
    assert!(message.contains("Default_model=other-model"));
}

#[tokio::test]
async fn create_budget_failure_is_422() {
    let store: Arc<dyn CustomerStore> = Arc::new(FailingResult {
        fails: FailingStep::Budget,
    });
    let application = app(Some(store), &[]);
    let (status, body) = post(
        application,
        "/customer/new",
        r#"{"user_id": "case-user", "max_budget": 1}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["code"], "422");
}

#[tokio::test]
async fn create_with_model_max_budget_is_422() {
    let store: Arc<dyn CustomerStore> = Arc::new(StoredCustomer {
        response: customer("case-user"),
    });
    let application = app(Some(store), &[]);
    let (status, body) = post(
        application,
        "/customer/new",
        r#"{"user_id": "case-user", "model_max_budget": {}}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["code"], "422");
    assert_eq!(
        body["error"]["message"],
        "model_max_budget cannot be set on a customer budget"
    );
}

#[tokio::test]
async fn create_store_failure_is_500() {
    let store: Arc<dyn CustomerStore> = Arc::new(FailingResult {
        fails: FailingStep::Customer,
    });
    let application = app(Some(store), &[]);
    let (status, body) = post(
        application,
        "/customer/new",
        r#"{"user_id": "case-user"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["code"], "500");
    assert_eq!(
        body["error"]["message"],
        "the customer store is unavailable: the customer insert failed"
    );
}

async fn assert_failure_mapping(error: CustomerCreateError, expected: StatusCode, code: &str) {
    let response = create_error(&state(None, Arc::new(NoopEndUserCache), &[]), &error);
    let (status, body) = body_of(response).await;
    assert_eq!(status, expected, "{error:?}");
    assert_eq!(body["error"]["type"], "internal_server_error", "{error:?}");
    assert_eq!(body["error"]["param"], JsonValue::Null, "{error:?}");
    assert_eq!(body["error"]["code"], code, "{error:?}");
    assert!(!body["error"]["message"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn create_duplicate_is_a_bad_request() {
    let duplicate = create_error(
        &state(None, Arc::new(NoopEndUserCache), &[]),
        &CustomerCreateError::Duplicate {
            user_id: "dup".to_owned(),
        },
    );
    let (status, body) = body_of(duplicate).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "bad_request");
    assert_eq!(body["error"]["param"], "user_id");
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(
        body["error"]["message"],
        "Customer already exists, passed user_id=dup. Please pass a new user_id."
    );
}

#[tokio::test]
async fn create_error_maps_request_failures() {
    assert_failure_mapping(
        CustomerCreateError::NoRouter,
        StatusCode::UNPROCESSABLE_ENTITY,
        "422",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::UnknownDefaultModel {
            model: "missing".to_owned(),
            names: vec!["known".to_owned()],
        },
        StatusCode::UNPROCESSABLE_ENTITY,
        "422",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::BudgetCreate(StoreError::Unavailable {
            message: "no budget".to_owned(),
        }),
        StatusCode::UNPROCESSABLE_ENTITY,
        "422",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::ModelMaxBudget,
        StatusCode::UNPROCESSABLE_ENTITY,
        "422",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::Guard(ManagementGuardError::BudgetDuration {
            message: "the duration is invalid".to_owned(),
            status: StatusCode::BAD_REQUEST,
        }),
        StatusCode::BAD_REQUEST,
        "400",
    )
    .await;
}

#[tokio::test]
async fn create_error_maps_guard_and_permission_failures() {
    assert_failure_mapping(
        CustomerCreateError::Guard(ManagementGuardError::EmptyModelName),
        StatusCode::INTERNAL_SERVER_ERROR,
        "500",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::Permission(ObjectPermissionError::Ambiguous(
            AmbiguityError::Ambiguous {
                collisions: "server".to_owned(),
            },
        )),
        StatusCode::BAD_REQUEST,
        "400",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::Permission(ObjectPermissionError::MissingObjectPermissionId),
        StatusCode::INTERNAL_SERVER_ERROR,
        "500",
    )
    .await;
}

#[tokio::test]
async fn create_error_maps_internal_failures() {
    assert_failure_mapping(
        CustomerCreateError::Store(StoreError::Unavailable {
            message: "no row".to_owned(),
        }),
        StatusCode::INTERNAL_SERVER_ERROR,
        "500",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::Cache(CacheEvictionError {
            message: "no cache".to_owned(),
        }),
        StatusCode::INTERNAL_SERVER_ERROR,
        "500",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::Duration(DurationError::InvalidFormat {
            spec: "soon".to_owned(),
        }),
        StatusCode::INTERNAL_SERVER_ERROR,
        "500",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::ResetOffset,
        StatusCode::INTERNAL_SERVER_ERROR,
        "500",
    )
    .await;
    assert_failure_mapping(
        CustomerCreateError::Encoding(serde_json::from_str::<i32>("x").unwrap_err()),
        StatusCode::INTERNAL_SERVER_ERROR,
        "500",
    )
    .await;
}

const ALIAS_CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
router_settings:
  model_group_alias:
    chat-alias: chat
  routing_groups:
    - group_name: cheap
      models:
        - chat
      routing_strategy: simple-shuffle
";

// get_model_names(None) carries the model_list groups, the aliases and the routing groups, so all three pass as default_model.
#[tokio::test]
async fn default_model_accepts_an_alias_and_a_routing_group() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(ALIAS_CONFIG)
    .expect("the alias config loads");
    let names = router_model_names(&config);
    assert!(names.iter().any(|name| name == "chat"));
    assert!(names.iter().any(|name| name == "chat-alias"));
    assert!(names.iter().any(|name| name == "cheap"));
    let store: Arc<dyn CustomerStore> = Arc::new(StoredCustomer {
        response: customer("alias-user"),
    });
    let application = http::mount(Arc::new(CustomerRouteState {
        store: Some(store),
        cache: Arc::new(NoopEndUserCache),
        router_configured: true,
        model_names: names,
        budget_reset: BudgetResetSettings::default(),
        timezone: TimeZoneDatabase::from_env(),
        diagnostics: Arc::new(BugReportNotices {
            enabled: false,
            snapshot: ProxyConfigSnapshot::default(),
            dockerenv: PathBuf::from("/nonexistent/.dockerenv"),
        }),
    }));
    let (status, body) = post(
        application,
        "/customer/new",
        r#"{"user_id": "alias-user", "default_model": "chat-alias"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["user_id"], "alias-user");
}

const SHADOWED_GROUP_CONFIG: &str = "
model_list:
  - model_name: shared-name
    litellm_params: {model: gpt-4o-mini}
router_settings:
  routing_groups:
    - group_name: shared-name
      models: [gpt-4o-mini]
      routing_strategy: priority
      model_priorities: {gpt-4o-mini: 1}
";

// An index that fails leaves no accepted name, so every default_model answers the not-on-proxy 422.
#[test]
fn an_unindexable_config_yields_no_model_names() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(SHADOWED_GROUP_CONFIG)
    .expect("the shadowed-group config loads");
    assert!(router_model_names(&config).is_empty());
}
