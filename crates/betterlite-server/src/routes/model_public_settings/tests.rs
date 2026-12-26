#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Extension, State};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::model_public_settings::service::ModelPublicSettings;
use betterlite_server_management::model_public_settings::store::{SettingsStore, StoreError};
use serde::Deserialize;
use tower::ServiceExt as _;

use super::{MAKE_PUBLIC_PATH, Operation, OverrideCell, handle, routes};
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::routes::model_management::routes as group_routes;
use crate::routes::tests::{empty_config, state_for};

#[derive(Default)]
struct Store {
    section: Mutex<Option<JsonData>>,
}

impl Store {
    fn seeded(value: JsonData) -> Self {
        Self {
            section: Mutex::new(Some(value)),
        }
    }
}

#[async_trait]
impl SettingsStore for Store {
    async fn litellm_settings(&self) -> Result<Option<JsonData>, StoreError> {
        Ok(self.section.lock().expect("store lock").clone())
    }

    async fn save_litellm_settings(&self, value: JsonData) -> Result<(), StoreError> {
        *self.section.lock().expect("store lock") = Some(value);
        Ok(())
    }
}

fn caller(user_id: &str, role: UserRole) -> AuthContext {
    let fields = BTreeMap::from([
        ("user_id".to_owned(), JsonData::String(user_id.to_owned())),
        ("user_role".to_owned(), JsonData::String(role.to_string())),
    ]);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the token builds");
    let principal = principal_from_key(
        &key,
        Projection {
            auth_method: AuthMethod::ApiKey,
            issuer: None,
            subject_fallback: None,
            scopes: &[],
            credential_ref: None,
            network: None,
        },
    );
    AuthContext { principal }
}

fn service(store: Arc<Store>, store_model_in_db: bool) -> Arc<ModelPublicSettings> {
    Arc::new(ModelPublicSettings::new(
        store,
        Arc::new(OverrideCell(Arc::default())),
        store_model_in_db,
    ))
}

async fn invoke(
    settings: &Arc<ModelPublicSettings>,
    operation: Operation,
    auth: Option<AuthContext>,
    body: &'static [u8],
) -> Response {
    Box::pin(handle(
        State(Arc::clone(settings)),
        Extension(operation),
        auth.map(Extension),
        Bytes::from_static(body),
    ))
    .await
}

async fn body_of(response: Response) -> Bytes {
    to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads")
}

#[tokio::test]
async fn routes_answer_a_missing_caller() {
    let application = routes(&state_for(&empty_config()));
    let request = Request::builder()
        .method(Method::POST)
        .uri(MAKE_PUBLIC_PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"model_groups":["gpt-4o"]}"#))
        .expect("the request builds");
    let response = application
        .oneshot(request)
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        &*body_of(response).await,
        br#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#
    );
}

#[tokio::test]
async fn public_groups_success_response() {
    let settings = service(Arc::new(Store::default()), true);
    let response = invoke(
        &settings,
        Operation::PublicGroups,
        Some(caller("admin-user", UserRole::ProxyAdmin)),
        br#"{"model_groups":["gpt-4o","claude-3"]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        &*body_of(response).await,
        br#"{"message":"Successfully updated public model groups","public_model_groups":["gpt-4o","claude-3"],"updated_by":"admin-user"}"#
    );
}

#[tokio::test]
async fn useful_links_success_response() {
    let settings = service(Arc::new(Store::default()), true);
    let response = invoke(
        &settings,
        Operation::UsefulLinks,
        Some(caller("admin-user", UserRole::ProxyAdmin)),
        br#"{"useful_links":{"Docs":"https://example.com/docs"}}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        &*body_of(response).await,
        br#"{"message":"Successfully updated useful links","useful_links":{"Docs":"https://example.com/docs"},"updated_by":"admin-user"}"#
    );
}

// LiteLLM's request model is required and forbids unknown fields, so FastAPI answers 422 first
#[tokio::test]
async fn make_public_body_errors_get_422() {
    let settings = service(Arc::new(Store::default()), true);
    let missing = invoke(
        &settings,
        Operation::PublicGroups,
        Some(caller("admin-user", UserRole::ProxyAdmin)),
        b"{}",
    )
    .await;
    assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        &*body_of(missing).await,
        br#"{"detail":[{"type":"missing","loc":["body","model_groups"],"msg":"Field required"}]}"#
    );
    let extra = invoke(
        &settings,
        Operation::PublicGroups,
        Some(caller("admin-user", UserRole::ProxyAdmin)),
        br#"{"model_groups":["gpt-4o"],"extra":1}"#,
    )
    .await;
    assert_eq!(extra.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn forbidden_caller_gets_403() {
    let settings = service(Arc::new(Store::default()), true);
    let response = invoke(
        &settings,
        Operation::PublicGroups,
        Some(caller("plain-user", UserRole::InternalUser)),
        br#"{"model_groups":["gpt-4o"]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        &*body_of(response).await,
        br#"{"detail":{"error":"Only proxy admins can update public model groups. Your role=internal_user"}}"#
    );
}

#[tokio::test]
async fn store_model_in_db_off_gets_500() {
    let settings = service(Arc::new(Store::default()), false);
    let response = invoke(
        &settings,
        Operation::PublicGroups,
        Some(caller("admin-user", UserRole::ProxyAdmin)),
        br#"{"model_groups":["gpt-4o"]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        &*body_of(response).await,
        br#"{"detail":{"error":"Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature."}}"#
    );
}

#[tokio::test]
async fn section_not_object_gets_proxy_exception() {
    let store = Arc::new(Store::seeded(JsonData::Array(Vec::new())));
    let settings = service(store, true);
    let response = invoke(
        &settings,
        Operation::PublicGroups,
        Some(caller("admin-user", UserRole::ProxyAdmin)),
        br#"{"model_groups":["gpt-4o"]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        &*body_of(response).await,
        br#"{"error":{"message":"Error updating public model groups: the stored litellm_settings are not an object","type":"internal_server_error","param":null,"code":"500"}}"#
    );
}

// LiteLLM's useful-links catch-all keeps the copy-pasted public-model-groups text
#[tokio::test]
async fn useful_links_failure_keeps_the_public_groups_text() {
    let store = Arc::new(Store::seeded(JsonData::Array(Vec::new())));
    let settings = service(store, true);
    let response = invoke(
        &settings,
        Operation::UsefulLinks,
        Some(caller("admin-user", UserRole::ProxyAdmin)),
        br#"{"useful_links":{"Docs":"https://example.com/docs"}}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        &*body_of(response).await,
        br#"{"error":{"message":"Error updating public model groups: the stored litellm_settings are not an object","type":"internal_server_error","param":null,"code":"500"}}"#
    );
}

const GROUPS_CONFIG: &str = "
model_list:
  - model_name: first
    litellm_params: {model: openai/gpt-4o}
  - model_name: second
    litellm_params: {model: openai/gpt-4o-mini}
";

#[derive(Deserialize)]
struct GroupInfo {
    data: Vec<GroupRow>,
}

#[derive(Deserialize)]
struct GroupRow {
    model_group: String,
    is_public_model_group: bool,
}

// the groups /model_group/info marks public, as the proxy admin reads them
async fn public_groups(group_info: Router) -> Vec<String> {
    let mut request = Request::builder()
        .uri("/model_group/info")
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(master_caller());
    let listed = group_info
        .oneshot(request)
        .await
        .expect("the route answers");
    assert_eq!(listed.status(), StatusCode::OK);
    let body: GroupInfo = serde_json::from_slice(&body_of(listed).await).expect("a group list");
    body.data
        .into_iter()
        .filter(|row| row.is_public_model_group)
        .map(|row| row.model_group)
        .collect()
}

#[tokio::test]
async fn db_override_public_model_groups_make_public() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(GROUPS_CONFIG)
    .expect("the config loads");
    let state = state_for(&config);
    let overrides = Arc::clone(&state.shared.config_sync.runtime_overrides);
    let settings = Arc::new(ModelPublicSettings::new(
        Arc::new(Store::default()),
        Arc::new(OverrideCell(overrides)),
        true,
    ));
    let group_info = group_routes(&state);
    let published = invoke(
        &settings,
        Operation::PublicGroups,
        Some(caller("admin-user", UserRole::ProxyAdmin)),
        br#"{"model_groups":["second"]}"#,
    )
    .await;
    assert_eq!(published.status(), StatusCode::OK);
    assert_eq!(
        public_groups(group_info).await,
        vec!["second".to_owned()],
        "the next /model_group/info shows what make_public wrote"
    );
}
