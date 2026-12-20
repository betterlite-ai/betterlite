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
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::PydanticBool;
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;
use betterlite_server_management::customer_create::cache::{
    EndUserCacheEviction, NoopEndUserCache,
};
use betterlite_server_management::customer_create::error::{CacheEvictionError, StoreError};
use betterlite_server_management::customer_create::rows::CustomerResponse;
use betterlite_server_management::customer_update::store::{CustomerUpdateStore, ExistingCustomer};
use betterlite_server_management::object_permissions::ambiguity::AmbiguityError;
use betterlite_server_management::object_permissions::error::ObjectPermissionError;
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::auth::auth_identity::AuthContext;

use super::http;
use super::state::CustomerUpdateRouteState;

fn caller() -> AuthContext {
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","roles":[],"auth_method":"api_key","user":{"id":"caller-user"}}"#,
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

fn state(
    store: Option<Arc<dyn CustomerUpdateStore>>,
    cache: Arc<dyn EndUserCacheEviction>,
) -> CustomerUpdateRouteState {
    CustomerUpdateRouteState {
        store,
        cache,
        diagnostics: Arc::new(BugReportNotices {
            enabled: false,
            snapshot: ProxyConfigSnapshot::default(),
            dockerenv: PathBuf::from("/nonexistent/.dockerenv"),
        }),
    }
}

fn app(store: Option<Arc<dyn CustomerUpdateStore>>) -> Router {
    http::mount(Arc::new(state(store, Arc::new(NoopEndUserCache))))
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Failure {
    PreRead,
    PermissionAmbiguous,
    Delete,
}

struct FakeStore {
    existing: Option<ExistingCustomer>,
    response: CustomerResponse,
    failure: Option<Failure>,
    existing_ids: Vec<String>,
    delete_count: usize,
    budget_created: Mutex<Option<BTreeMap<String, JsonData>>>,
}

impl FakeStore {
    fn new(existing: Option<ExistingCustomer>, user_id: &str) -> Self {
        Self {
            existing,
            response: customer(user_id),
            failure: None,
            existing_ids: Vec::new(),
            delete_count: 1,
            budget_created: Mutex::new(None),
        }
    }

    fn budget_created(&self) -> Option<BTreeMap<String, JsonData>> {
        self.budget_created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn failing(mut self, failure: Failure) -> Self {
        self.failure = Some(failure);
        self
    }

    fn with_existing_ids(mut self, existing_ids: &[&str]) -> Self {
        self.existing_ids = existing_ids.iter().map(|id| (*id).to_owned()).collect();
        self
    }
}

#[async_trait]
impl CustomerUpdateStore for FakeStore {
    async fn find_customer(&self, _user_id: &str) -> Result<Option<ExistingCustomer>, StoreError> {
        if self.failure == Some(Failure::PreRead) {
            return Err(StoreError::Unavailable {
                message: "the update pre-read failed".to_owned(),
            });
        }
        Ok(self.existing.clone())
    }

    async fn apply_object_permission(
        &self,
        non_default_values: &mut BTreeMap<String, JsonData>,
        _existing_object_permission_id: Option<&str>,
        _customer_data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError> {
        if self.failure == Some(Failure::PermissionAmbiguous) {
            return Err(ObjectPermissionError::Ambiguous(
                AmbiguityError::Ambiguous {
                    collisions: "'server' matches MCP servers ['a', 'b']".to_owned(),
                },
            ));
        }
        non_default_values.remove("object_permission");
        Ok(())
    }

    async fn create_budget(&self, data: BTreeMap<String, JsonData>) -> Result<String, StoreError> {
        *self
            .budget_created
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(data);
        Ok("budget-route".to_owned())
    }

    async fn update_budget(
        &self,
        _budget_id: &str,
        _data: BTreeMap<String, JsonData>,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn update_customer(
        &self,
        _user_id: &str,
        _data: BTreeMap<String, JsonData>,
    ) -> Result<Option<()>, StoreError> {
        Ok(Some(()))
    }

    async fn project_customer(&self, _user_id: &str) -> Result<CustomerResponse, StoreError> {
        Ok(self.response.clone())
    }

    async fn find_existing_ids(&self, _user_ids: &[String]) -> Result<Vec<String>, StoreError> {
        Ok(self.existing_ids.clone())
    }

    async fn delete_customers(&self, _user_ids: &[String]) -> Result<usize, StoreError> {
        if self.failure == Some(Failure::Delete) {
            return Err(StoreError::Unavailable {
                message: "the delete failed".to_owned(),
            });
        }
        Ok(self.delete_count)
    }
}

#[rstest]
#[case::customer("/customer/update")]
#[case::end_user("/end_user/update")]
#[tokio::test]
async fn update_answers_on_both_aliases(#[case] path: &str) {
    let linked = ExistingCustomer {
        budget_id: None,
        object_permission_id: None,
    };
    let (status, body) = post(
        app(Some(Arc::new(FakeStore::new(
            Some(linked),
            "alias-customer",
        )))),
        path,
        r#"{"user_id": "alias-customer"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{path}");
    assert_eq!(body["user_id"], "alias-customer", "{path}");
    assert_eq!(body["blocked"], false, "{path}");
}

#[rstest]
#[case::customer("/customer/delete")]
#[case::end_user("/end_user/delete")]
#[tokio::test]
async fn delete_answers_on_both_aliases(#[case] path: &str) {
    let store = FakeStore::new(None, "alias-customer").with_existing_ids(&["alias-customer"]);
    let (status, body) = post(
        app(Some(Arc::new(store))),
        path,
        r#"{"user_ids": ["alias-customer"]}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{path}");
    assert_eq!(body["deleted_customers"], 1_i32, "{path}");
    assert_eq!(
        body["message"], "Successfully deleted customers with ids: ['alias-customer']",
        "{path}"
    );
}

#[rstest]
#[case::customer_update("/customer/update", r#"{"user_id": "u"}"#)]
#[case::end_user_update("/end_user/update", r#"{"user_id": "u"}"#)]
#[case::customer_delete("/customer/delete", r#"{"user_ids": ["u"]}"#)]
#[case::end_user_delete("/end_user/delete", r#"{"user_ids": ["u"]}"#)]
#[tokio::test]
async fn missing_caller_falls_back_to_the_shared_internal_error(
    #[case] path: &str,
    #[case] body: &str,
) {
    // the auth stage rejects a missing bearer before the handler runs, so this is only the wiring fallback
    let (status, payload) = post(app(None), path, body, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
    assert_eq!(payload, JsonValue::Null, "{path}");
}

#[tokio::test]
async fn invalid_body_is_422() {
    let linked = ExistingCustomer {
        budget_id: None,
        object_permission_id: None,
    };
    let (status, body) = post(
        app(Some(Arc::new(FakeStore::new(Some(linked), "u")))),
        "/customer/update",
        "not json",
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "json_invalid");
    assert_eq!(body["detail"][0]["loc"][0], "body");
    assert_eq!(body["detail"][0]["msg"], "JSON decode error");
}

#[tokio::test]
async fn missing_user_id_is_422() {
    let linked = ExistingCustomer {
        budget_id: None,
        object_permission_id: None,
    };
    let (status, body) = post(
        app(Some(Arc::new(FakeStore::new(Some(linked), "u")))),
        "/customer/update",
        "{}",
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "value_error");
    assert_eq!(body["detail"][0]["loc"][0], "body");
    let message = body["detail"][0]["msg"]
        .as_str()
        .expect("the validation message");
    assert!(
        message.contains("user_id"),
        "the message names the field: {message}"
    );
}

#[tokio::test]
async fn update_without_database_is_the_error_envelope() {
    let (status, body) = post(
        app(None),
        "/customer/update",
        r#"{"user_id": "u"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "Not connected to DB!");
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["param"], JsonValue::Null);
    assert_eq!(body["error"]["code"], "500");
}

#[tokio::test]
async fn delete_without_database_is_the_error_envelope() {
    let (status, body) = post(
        app(None),
        "/customer/delete",
        r#"{"user_ids": ["u"]}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "Not connected to DB!");
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["code"], "500");
}

#[tokio::test]
async fn missing_customer_is_404_not_found() {
    let (status, body) = post(
        app(Some(Arc::new(FakeStore::new(None, "ghost")))),
        "/customer/update",
        r#"{"user_id": "ghost"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body["error"]["message"],
        "End User Id=ghost does not exist in db"
    );
    assert_eq!(body["error"]["type"], "not_found");
    assert_eq!(body["error"]["param"], "user_id");
    assert_eq!(body["error"]["code"], "404");
}

#[tokio::test]
async fn missing_customer_ids_is_404_not_found() {
    let store = FakeStore::new(None, "u").with_existing_ids(&["kept"]);
    let (status, body) = post(
        app(Some(Arc::new(store))),
        "/customer/delete",
        r#"{"user_ids": ["kept", "ghost"]}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body["error"]["message"],
        "End User Id(s)=ghost do not exist in db"
    );
    assert_eq!(body["error"]["type"], "not_found");
    assert_eq!(body["error"]["param"], "user_ids");
    assert_eq!(body["error"]["code"], "404");
}

#[tokio::test]
async fn empty_delete_list_is_the_internal_error_envelope() {
    let (status, body) = post(
        app(Some(Arc::new(FakeStore::new(None, "u")))),
        "/customer/delete",
        r#"{"user_ids": []}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["error"]["message"],
        "user_id is required, passed user_id = []"
    );
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["param"], JsonValue::Null);
    assert_eq!(body["error"]["code"], "500");
}

#[tokio::test]
async fn store_failure_is_the_internal_error_envelope() {
    let store = FakeStore::new(None, "u").failing(Failure::PreRead);
    let (status, body) = post(
        app(Some(Arc::new(store))),
        "/customer/update",
        r#"{"user_id": "u"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["error"]["message"],
        "the customer store is unavailable: the update pre-read failed"
    );
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["param"], JsonValue::Null);
    assert_eq!(body["error"]["code"], "500");
}

#[tokio::test]
async fn ambiguous_permission_keeps_its_400() {
    let linked = ExistingCustomer {
        budget_id: None,
        object_permission_id: None,
    };
    let store = FakeStore::new(Some(linked), "u").failing(Failure::PermissionAmbiguous);
    let (status, body) = post(
        app(Some(Arc::new(store))),
        "/customer/update",
        r#"{"user_id": "u", "object_permission": {"mcp_tool_permissions": {"server": ["tool"]}}}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["param"], JsonValue::Null);
    assert_eq!(body["error"]["code"], "400");
    let message = body["error"]["message"]
        .as_str()
        .expect("the permission message");
    assert!(
        message.contains("Ambiguous mcp_tool_permissions key"),
        "the message names the collision: {message}"
    );
}

#[tokio::test]
async fn delete_failure_is_the_internal_error_envelope() {
    let store = FakeStore::new(None, "u")
        .with_existing_ids(&["u"])
        .failing(Failure::Delete);
    let (status, body) = post(
        app(Some(Arc::new(store))),
        "/customer/delete",
        r#"{"user_ids": ["u"]}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["error"]["message"],
        "the customer store is unavailable: the delete failed"
    );
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["code"], "500");
}

#[tokio::test]
async fn successful_update_evicts_the_end_user_key() {
    let linked = ExistingCustomer {
        budget_id: None,
        object_permission_id: None,
    };
    let cache = Arc::new(RecordingCache::default());
    let eviction_cache = Arc::clone(&cache);
    let application = http::mount(Arc::new(state(
        Some(Arc::new(FakeStore::new(Some(linked), "evict-customer"))),
        eviction_cache,
    )));
    let (status, _body) = post(
        application,
        "/customer/update",
        r#"{"user_id": "evict-customer", "alias": "a"}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cache.take(),
        vec![vec![
            "end_user_id:evict-customer".to_owned(),
            "end_user_restricted_registry".to_owned(),
        ]]
    );
}

#[tokio::test]
async fn update_passes_the_caller_as_the_budget_actor() {
    let linked = ExistingCustomer {
        budget_id: None,
        object_permission_id: None,
    };
    let store = Arc::new(FakeStore::new(Some(linked), "actor-customer"));
    let store_handle = Arc::clone(&store);
    let injected: Arc<dyn CustomerUpdateStore> = store_handle;
    let application = http::mount(Arc::new(state(Some(injected), Arc::new(NoopEndUserCache))));
    let (status, _body) = post(
        application,
        "/customer/update",
        r#"{"user_id": "actor-customer", "max_budget": 12}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let created = store
        .budget_created()
        .expect("the budget insert was recorded");
    assert_eq!(
        created.get("created_by"),
        Some(&JsonData::String("caller-user".to_owned()))
    );
    assert_eq!(
        created.get("updated_by"),
        Some(&JsonData::String("caller-user".to_owned()))
    );
}

#[tokio::test]
async fn successful_delete_evicts_every_requested_key() {
    let store = FakeStore::new(None, "u").with_existing_ids(&["first", "second"]);
    let cache = Arc::new(RecordingCache::default());
    let eviction_cache = Arc::clone(&cache);
    let application = http::mount(Arc::new(state(Some(Arc::new(store)), eviction_cache)));
    let (status, _body) = post(
        application,
        "/customer/delete",
        r#"{"user_ids": ["first", "second"]}"#,
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cache.take(),
        vec![vec![
            "end_user_id:first".to_owned(),
            "end_user_id:second".to_owned(),
            "end_user_restricted_registry".to_owned(),
        ]]
    );
}
