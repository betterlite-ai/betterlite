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
use http::{HeaderMap, Method};
use secrecy::ExposeSecret as _;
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

#[test]
fn unexpected_errors_cannot_trigger_fallback() {
    let failure = Failure::Other {
        message: "unexpected".to_owned(),
        param: None,
    };
    assert!(matches!(
        super::classify(&failure),
        AuthFailure::Unclassified(_)
    ));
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
    let fault = DbError {
        error_type,
        message: "lookup failed".to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    };
    let error = PermissionError::Lookup(DbLookupError::Database(fault));
    assert_eq!(super::read_fault(&error), expected);
}
