#![cfg(test)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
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
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::auth::auth_identity::AuthContext;

use super::error::create_error;
use super::http;
use super::state::CustomerRouteState;

const CREATE_PATHS: [&str; 2] = ["/customer/new", "/end_user/new"];
const BLOCK_PATHS: [&str; 2] = ["/customer/block", "/end_user/block"];
const UNBLOCK_PATHS: [&str; 2] = ["/customer/unblock", "/end_user/unblock"];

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
    let value: JsonData = serde_json::from_value(json!({"user_id": user_id, "blocked": true}))
        .expect("the block row");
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
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    if let Some(context) = context {
        request.extensions_mut().insert(context);
    }
    let response = application
        .oneshot(request)
        .await
        .expect("the route answers");
    body_of(response).await
}

async fn body_of(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[derive(Default)]
struct RecordingCache {
    calls: Mutex<Vec<Vec<String>>>,
}

impl RecordingCache {
    fn take(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut self.calls.lock().unwrap_or_else(PoisonError::into_inner))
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

struct FailingResult {
    budget: bool,
    customer: bool,
    block: bool,
}

#[async_trait]
impl CustomerStore for FailingResult {
    async fn upsert_blocked(&self, user_id: &str) -> Result<LiteLLMEndUserTable, StoreError> {
        if self.block {
            return Err(StoreError::Unavailable {
                message: "the block upsert failed".to_owned(),
            });
        }
        Ok(blocked(user_id))
    }

    async fn create_budget(&self, _data: BTreeMap<String, JsonData>) -> Result<String, StoreError> {
        if self.budget {
            return Err(StoreError::Unavailable {
                message: "the budget insert failed".to_owned(),
            });
        }
        Ok("budget-route".to_owned())
    }

    async fn create_end_user(
        &self,
        _data: BTreeMap<String, JsonData>,
    ) -> Result<CustomerResponse, StoreError> {
        if self.customer {
            return Err(StoreError::Unavailable {
                message: "the customer insert failed".to_owned(),
            });
        }
        Ok(customer("route-customer"))
    }

    async fn set_object_permission(
        &self,
        _data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError> {
        Ok(())
    }
}

#[tokio::test]
async fn all_six_paths_are_registered() {
    let store: Arc<dyn CustomerStore> = Arc::new(StoredCustomer {
        response: customer("case-user"),
    });
    let application = app(Some(store), &[]);
    for path in CREATE_PATHS {
        let (status, body) = post(
            application.clone(),
            path,
            r#"{"user_id": "case-user"}"#,
            Some(caller()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body["user_id"], "case-user", "{path}");
    }
    let cache = Arc::new(RecordingCache::default());
    let application = http::mount(Arc::new(state(
        Some(Arc::new(StoredCustomer {
            response: customer("case-user"),
        })),
        Arc::clone(&cache) as Arc<dyn EndUserCacheEviction>,
        &[],
    )));
    for path in BLOCK_PATHS {
        let (status, body) = post(
            application.clone(),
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
    }
    assert_eq!(
        cache.take(),
        vec![
            vec![
                "end_user_id:a".to_owned(),
                "end_user_id:b".to_owned(),
                "end_user_restricted_registry".to_owned(),
            ],
            vec![
                "end_user_id:a".to_owned(),
                "end_user_id:b".to_owned(),
                "end_user_restricted_registry".to_owned(),
            ],
        ]
    );
    for path in UNBLOCK_PATHS {
        let (status, body) = post(
            application.clone(),
            path,
            r#"{"user_ids": ["a"]}"#,
            Some(caller()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(body["detail"]["error"], unblock_error_message(), "{path}");
    }
}

#[tokio::test]
async fn missing_caller_falls_back_to_the_shared_internal_error() {
    // the auth stage rejects a missing bearer before the handler runs, so this is only the wiring fallback
    let store: Arc<dyn CustomerStore> = Arc::new(StoredCustomer {
        response: customer("case-user"),
    });
    let application = app(Some(store), &[]);
    for path in CREATE_PATHS {
        let (status, _) = post(
            application.clone(),
            path,
            r#"{"user_id": "case-user"}"#,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
    }
    for path in BLOCK_PATHS {
        let (status, _) = post(application.clone(), path, r#"{"user_ids": ["a"]}"#, None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
    }
    for path in UNBLOCK_PATHS {
        let (status, _) = post(application.clone(), path, r#"{"user_ids": ["a"]}"#, None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
    }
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
        budget: false,
        customer: false,
        block: true,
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
    let (status, body) = post(application, "/customer/unblock", "{}", Some(caller())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "value_error");
    assert!(
        body["detail"][0]["msg"]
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
    let (status, body) = post(
        application,
        "/end_user/new",
        r#"{"user_id": "case-user", "max_budget": 1, "budget_id": "b"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["detail"][0]["msg"],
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
    assert_eq!(body["error"]["param"], Value::Null);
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
        budget: true,
        customer: false,
        block: false,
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
async fn create_store_failure_is_500() {
    let store: Arc<dyn CustomerStore> = Arc::new(FailingResult {
        budget: false,
        customer: true,
        block: false,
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
    assert_eq!(body["error"]["param"], Value::Null, "{error:?}");
    assert_eq!(body["error"]["code"], code, "{error:?}");
    assert!(!body["error"]["message"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn create_error_maps_every_failure_to_its_status() {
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
        CustomerCreateError::Guard(ManagementGuardError::BudgetDuration {
            message: "the duration is invalid".to_owned(),
            status: StatusCode::BAD_REQUEST,
        }),
        StatusCode::BAD_REQUEST,
        "400",
    )
    .await;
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
