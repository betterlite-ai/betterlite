#![cfg(test)]

use super::input::generate_input;
use crate::key_persistence::input::{RequestType, TableName};
use betterlite_server_base::key_fields::decode::decode_key_request;

#[test]
fn generation_user_type_router_none() {
    let fields = decode_key_request(br#"{"user_id":"user","table_name":"user","user_email":"x@example.com","max_budget":5,"models":["model"],"user_alias":"Alias","user_role":"internal_user","sso_user_id":"sso","send_invite_email":true,"object_permission_id":"grants","metadata":{"probe":true}}"#).unwrap().object().unwrap();
    let input = generate_input(&fields).unwrap();
    assert_eq!(input.request_type, RequestType::User);
    assert_eq!(input.table_name, Some(TableName::User));
    assert_eq!(input.user_email.as_deref(), Some("x@example.com"));
    assert_eq!(input.models, ["model"]);
    assert!(input.router_settings.is_none());
    assert_eq!(input.user_alias.as_deref(), Some("Alias"));
    assert_eq!(input.user_role.as_deref(), Some("internal_user"));
    assert_eq!(input.sso_user_id.as_deref(), Some("sso"));
    assert_eq!(input.send_invite_email, Some(true));
    assert_eq!(input.object_permission_id.as_deref(), Some("grants"));
    assert_eq!(input.metadata.0.unwrap()["probe"], JsonData::Bool(true));
}

use super::error::{RouteError, exception};
use super::routes;
use crate::key_persistence::error::KeyPersistenceError;
use crate::routes::tests::{empty_config, state_for};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_management::user_management::error::CreateError;
use betterlite_server_management::user_management::fields::Fields;
use std::collections::BTreeMap;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

#[test]
fn existing_proxy_exception_is_preserved() {
    let state = state_for(&empty_config());
    let proxy = ProxyException::new(ProxyExceptionInit {
        message: "alias required".to_owned(),
        error_type: "alias_error".to_owned(),
        code: ExceptionCode::Status(400),
        param: Some("key_alias".to_owned()),
        headers: BTreeMap::from([("retry-after".to_owned(), "7".to_owned())]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let error = CreateError::Effect(RouteError::Generation(KeyPersistenceError::RotationAlias(
        Box::new(proxy.clone()),
    )));
    assert_eq!(exception(&state, &error), proxy);
}

#[tokio::test]
async fn no_database400_no_reachable500() {
    let state = state_for(&empty_config());
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::new())).unwrap();
    let router = routes(&state)
        .layer(Extension(TaskTracker::new()))
        .layer(Extension(auth));
    let response = router
        .oneshot(
            Request::post("/user/new")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let fields: Fields = serde_json::from_slice(&bytes).unwrap();
    assert!(fields.contains_key("error"));
}

#[tokio::test]
async fn route_requires_auth_and_rejects_password() {
    let state = state_for(&empty_config());
    let router: Router = routes(&state).layer(Extension(TaskTracker::new()));
    let missing = router
        .clone()
        .oneshot(Request::post("/user/new").body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::new())).unwrap();
    let rejected = router
        .layer(Extension(auth))
        .oneshot(
            Request::post("/user/new")
                .body(Body::from(r#"{"password":"secret"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

use super::enrollment::RequestEnrollment;
use crate::routes::team_member_writes::enrollment;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::user_fields::membership::TeamAddError;
use std::sync::Mutex;

#[test]
fn enrollment_failure_preserves_proxy_fields() {
    let state = state_for(&empty_config());
    let (native, _audit) = enrollment(&state);
    let proxy = ProxyException::new(ProxyExceptionInit {
        message: "membership denied".to_owned(),
        error_type: "team_denial".to_owned(),
        code: ExceptionCode::Status(401),
        param: Some("/team/member_add".to_owned()),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let adder = RequestEnrollment {
        inner: &native,
        proxy: Mutex::new(Some(proxy.clone())),
    };
    let failure = adder
        .finish(Err(CreateError::Team(TeamAddError::Proxy {
            error_type: proxy.error_type.clone(),
            message: proxy.message.clone(),
        })))
        .unwrap_err();
    assert_eq!(exception(&state, &failure), proxy);
    // A swallowed duplicate must never turn a successful response into a failure.
    let duplicate = RequestEnrollment {
        inner: &native,
        proxy: Mutex::new(Some(proxy)),
    };
    let success = Fields::from([("key".to_owned(), JsonData::String("raw".to_owned()))]);
    assert_eq!(duplicate.finish(Ok(success.clone())).unwrap(), success);
}
