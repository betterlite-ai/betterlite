#![cfg(test)]

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};
use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure as Failure;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_mcp::mcp::live_admission::AdmissionRequest;
use betterlite_server_mcp::mcp::request_admission::{AuthFailure, KeyAuthenticator as _};
use http::{HeaderMap, HeaderValue, Method, header};
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;

struct Deny;
#[async_trait]
impl CustomAuth for Deny {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, Failure> {
        assert_eq!(request.route, "/mcp");
        assert_eq!(request.api_key.unwrap().expose_secret(), "sk-test");
        Err(Failure::Http {
            detail: "expired".to_owned(),
            param: None,
            status_code: 401,
            invalid_virtual_key: false,
        })
    }
}

#[tokio::test]
async fn key_auth() {
    let mut state = state_for(&empty_config());
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.custom = Some(Arc::new(Deny));
    let mcp = McpState::shared(&state);
    let request = AdmissionRequest {
        route: "/mcp".to_owned(),
        method: Method::POST,
        headers: HeaderMap::new(),
        body: Bytes::new(),
        client_ip: None,
    };
    let error = mcp
        .identity
        .gateway
        .authenticate("Bearer sk-test", &request)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        AuthFailure::Http {
            status: 401,
            detail: JsonValue::String("expired".to_owned()),
            headers: Vec::new()
        }
    );
}

use crate::auth::auth_identity::StageFailure;
use crate::virtual_key_auth::Denied;
use axum::body::Body;
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::other_message_exception;
use betterlite_auth::auth_key_validation::ValidationFailure;
use betterlite_models::model_registration::JsonObject;
use http::StatusCode;

#[tokio::test]
async fn key_auth_rendered_denial() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let request = AdmissionRequest {
        route: "/v1/models".to_owned(),
        method: Method::POST,
        headers: HeaderMap::from_iter([(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )]),
        body: Bytes::from_static(b"{"),
        client_ip: None,
    };
    let error = mcp
        .identity
        .gateway
        .authenticate("Bearer sk-master", &request)
        .await
        .unwrap_err();
    let AuthFailure::Http {
        status,
        detail,
        headers,
    } = error
    else {
        panic!("a rendered body rejection must remain an HTTP denial");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail.pointer("/error/code").and_then(JsonValue::as_str),
        Some("400")
    );
    assert!(headers.contains(&("content-type".to_owned(), "application/json".to_owned())));
}

#[tokio::test]
async fn unexpected_errors_cannot_trigger_fallback() {
    let denied = Denied {
        response: Box::new(Response::new(Body::empty())),
        failure: Some(Box::new(StageFailure::Unhandled)),
    };
    assert!(matches!(
        super::rejection(denied).await,
        AuthFailure::Unclassified(_)
    ));
}

#[rstest]
#[case::route(
    StatusCode::FORBIDDEN,
    r#"{"error":{"code":"403","type":"auth_error","message":"route denied"}}"#
)]
#[case::plain(StatusCode::UNAUTHORIZED, "missing key")]
#[tokio::test]
async fn rendered_denial(#[case] status: StatusCode, #[case] body: &str) {
    let response = Response::builder()
        .status(status)
        .header("www-authenticate", "Bearer")
        .header("www-authenticate", "Basic")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let denied = Denied {
        response: Box::new(response),
        failure: None,
    };
    let detail = serde_json::from_str(body).unwrap_or_else(|_| JsonValue::String(body.to_owned()));
    assert_eq!(
        super::rejection(denied).await,
        AuthFailure::Http {
            status: status.as_u16(),
            detail,
            headers: vec![
                ("www-authenticate".to_owned(), "Bearer".to_owned()),
                ("www-authenticate".to_owned(), "Basic".to_owned()),
            ],
        }
    );
}

#[rstest]
#[case::existing_proxy(Failure::Proxy {
    exception: other_message_exception("bad key"), invalid_virtual_key: false,
}, "401", "Authentication Error, bad key")]
#[case::budget(Failure::BudgetExceeded {
    message: "over limit".to_owned(), status_code: None, llm_provider: String::new(),
}, "429", "over limit")]
#[case::other(Failure::Other { message: "invalid".to_owned(), param: None },
    "401", "Authentication Error, invalid")]
#[case::outage(
    Failure::Database(database_error(ErrorType::Connect)),
    "503",
    TRANSIENT_MESSAGE
)]
#[case::data(
    Failure::Database(database_error(ErrorType::Data)),
    "401",
    "Authentication Error, lookup failed"
)]
#[tokio::test]
async fn proxy_denials(#[case] source: Failure, #[case] code: &str, #[case] message: &str) {
    let failure = StageFailure::ResolvedKey(Box::new(ValidationFailure {
        source: Box::new(source),
        identity: None,
        request_data: JsonObject::new(),
    }));
    let denied = Denied {
        response: Box::new(Response::new(Body::empty())),
        failure: Some(Box::new(failure)),
    };
    assert_eq!(
        super::rejection(denied).await,
        AuthFailure::Proxy {
            code: Some(code.to_owned()),
            message: message.to_owned()
        }
    );
}

#[tokio::test]
async fn unreadable_denial() {
    let response = Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .body(Body::from(vec![0xff_u8]))
        .unwrap();
    let denied = Denied {
        response: Box::new(response),
        failure: None,
    };
    assert_eq!(
        super::rejection(denied).await,
        AuthFailure::Http {
            status: 401,
            detail: JsonValue::Null,
            headers: Vec::new()
        }
    );
}

#[tokio::test]
async fn model_denial() {
    let failure = StageFailure::ResolvedKey(Box::new(ValidationFailure {
        source: Box::new(Failure::ModelAccessDenied {
            detail: "model denied".to_owned(),
            internal_message: "private".to_owned(),
            status_code: 403,
        }),
        identity: None,
        request_data: JsonObject::new(),
    }));
    let denied = Denied {
        response: Box::new(Response::new(Body::empty())),
        failure: Some(Box::new(failure)),
    };
    assert_eq!(
        super::rejection(denied).await,
        AuthFailure::Http {
            status: 403,
            detail: JsonValue::String("model denied".to_owned()),
            headers: Vec::new(),
        }
    );
}

#[tokio::test]
async fn admission_exception() {
    let exception = other_message_exception("blocked");
    let denied = Denied {
        response: Box::new(Response::new(Body::empty())),
        failure: Some(Box::new(StageFailure::AuthAdmission(Box::new(exception)))),
    };
    assert_eq!(
        super::rejection(denied).await,
        AuthFailure::Proxy {
            code: Some("401".to_owned()),
            message: "Authentication Error, blocked".to_owned(),
        }
    );
}

use axum::body::Bytes;
use betterlite_auth::admitted_user::ReadFault;
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_mcp::oauth_resource::base_url::RequestOrigin;
use betterlite_server_mcp::mcp::admission_fallback::challenge::ChallengeContext;
use betterlite_server_mcp::mcp::credential_write::WriteChecks as _;
use betterlite_server_mcp::mcp::request_admission::{McpRequest, RequestAdmissionError};
use rstest::rstest;

#[tokio::test]
async fn route_guard() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"allowed_routes":["/other"]}"#).unwrap(),
    ))
    .unwrap();
    let result = mcp
        .identity
        .gateway
        .admit_write(&key, "/mcp/credentials")
        .await;
    result.unwrap_err();
}

#[tokio::test]
async fn admission() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let callers = mcp.identity.callers.as_ref().unwrap();
    let route = "/mcp";
    let origin = RequestOrigin {
        base_url: "https://proxy.test",
        x_forwarded_proto: None,
        x_forwarded_host: None,
        x_forwarded_port: None,
        from_trusted_proxy: false,
    };
    let challenge = ChallengeContext {
        proxy_base_url: None,
        origin,
        server_root_path: "",
        original_path: None,
        path: route,
        app_root_path: None,
        root_path: None,
    };
    let admission = AdmissionRequest {
        route: route.to_owned(),
        method: Method::POST,
        headers: HeaderMap::new(),
        body: Bytes::new(),
        client_ip: None,
    };
    let request = McpRequest {
        headers: &[
            (b"authorization", b"Bearer a"),
            (b"Authorization", b"Bearer b"),
        ],
        route,
        client_ip: None,
        challenge,
        admission,
        registry: &mcp.core.registry.servers,
    };
    let result = callers.admit_mcp_request(request).await;
    assert!(matches!(result, Err(RequestAdmissionError::Headers(_))));
}

#[rstest]
#[case::unavailable(
    ErrorType::Connect,
    ReadFault::DatabaseUnavailable { message: TRANSIENT_MESSAGE.to_owned() }
)]
#[case::invalid_row(ErrorType::Data, ReadFault::Refused)]
fn permission_errors(#[case] error_type: ErrorType, #[case] expected: ReadFault) {
    let error = PermissionError::Lookup(DbLookupError::Database(database_error(error_type)));
    assert_eq!(super::read_fault(&error), expected);
}

fn database_error(error_type: ErrorType) -> DbError {
    DbError {
        error_type,
        message: "lookup failed".to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}
