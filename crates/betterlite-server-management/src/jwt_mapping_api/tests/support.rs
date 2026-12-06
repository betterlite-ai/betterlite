use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::AuthContext;
use indexmap::IndexMap;
use tower::ServiceExt as _;

use crate::jwt_mapping_api::cache::JwtMappingCache;
use crate::jwt_mapping_api::fixtures::recording::RecordingCache;
use crate::jwt_mapping_api::fixtures::rows::{caller, caller_context};
use crate::jwt_mapping_api::fixtures::scripted::ScriptedStore;
use crate::jwt_mapping_api::http::mount;
use crate::jwt_mapping_api::service::JwtMappingState;
use crate::jwt_mapping_api::store::JwtMappingStore;
use crate::jwt_mapping_api::types::{
    CreateJwtMappingRequest, DeleteJwtMappingRequest, UpdateJwtMappingRequest,
};

pub(super) fn admin() -> UserAPIKeyAuth {
    caller("default_user_id", UserRole::ProxyAdmin).expect("the admin caller")
}

pub(super) fn admin_context() -> AuthContext {
    caller_context("default_user_id", UserRole::ProxyAdmin).expect("the admin context")
}

pub(super) fn state_for(
    store: Option<Arc<ScriptedStore>>,
    cache: Option<Arc<RecordingCache>>,
) -> JwtMappingState {
    let store_port: Option<Arc<dyn JwtMappingStore>> =
        store.map(|handle| -> Arc<dyn JwtMappingStore> { handle });
    let cache_port: Option<Arc<dyn JwtMappingCache>> =
        cache.map(|handle| -> Arc<dyn JwtMappingCache> { handle });
    JwtMappingState {
        store: store_port,
        cache: cache_port,
    }
}

pub(super) fn create_request(claim_name: &str, claim_value: &str) -> CreateJwtMappingRequest {
    CreateJwtMappingRequest {
        jwt_claim_name: claim_name.to_owned(),
        jwt_claim_value: claim_value.to_owned(),
        key: None,
        token: None,
        jwt_issuer: None,
        description: None,
    }
}

pub(super) fn update_request(id: &str) -> UpdateJwtMappingRequest {
    UpdateJwtMappingRequest {
        id: id.to_owned(),
        key: None,
        token: None,
        jwt_issuer: None,
        description: None,
        is_active: None,
    }
}

pub(super) fn delete_request(id: &str) -> DeleteJwtMappingRequest {
    DeleteJwtMappingRequest { id: id.to_owned() }
}

pub(super) fn fields(value: &Json) -> &IndexMap<String, Json> {
    let Json::Object(fields) = value else {
        panic!("expected a JSON object")
    };
    fields
}

pub(super) fn field<'value>(value: &'value Json, name: &str) -> &'value Json {
    let Some(field) = fields(value).get(name) else {
        panic!("the response has no {name} field")
    };
    field
}

pub(super) fn text_field<'value>(value: &'value Json, name: &str) -> &'value str {
    let Json::Text(text) = field(value, name) else {
        panic!("{name} is not text")
    };
    text
}

pub(super) fn int_field(value: &Json, name: &str) -> i64 {
    let Json::Number(number) = field(value, name) else {
        panic!("{name} is not a number")
    };
    number.as_i64().expect("an integer")
}

pub(super) async fn ask(
    store: Option<Arc<ScriptedStore>>,
    context: &AuthContext,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, Json) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(CONTENT_TYPE, "application/json")
        .extension(context.clone())
        .body(Body::from(body.to_owned()))
        .expect("the request");
    let response = mount(state_for(store, None))
        .oneshot(request)
        .await
        .expect("the router answers");
    assert_eq!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    let json = serde_json::from_slice(&bytes).expect("a JSON response");
    (status, json)
}
