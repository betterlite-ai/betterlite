#![cfg(test)]

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Weak};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::response::Response;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_config::loader::ConfigLoader;
use betterlite_server_mcp::mcp::live_admission::AdmissionRequest;
use betterlite_server_mcp::mcp::request_admission::{AuthFailure, KeyAuthenticator as _};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use rstest::rstest;
use secrecy::SecretString;
use serde_json::json;

use super::{ServerKeys, key_request, raised};
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::virtual_key_auth::Denied;

const ROUTE: &str = "/v1/models";
const MASTER_ONLY: &str = "general_settings:\n  master_key: sk-master\n";

fn keys_over(yaml: &str) -> (Arc<ServerState>, ServerKeys) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    let state = state_for(&config);
    let keys = ServerKeys {
        state: Arc::downgrade(&state),
        master: Some(SecretString::from("sk-master")),
    };
    (state, keys)
}

fn request(headers: HeaderMap) -> AdmissionRequest {
    AdmissionRequest {
        route: ROUTE.to_owned(),
        method: Method::GET,
        headers,
        client_ip: None,
        body: Bytes::new(),
    }
}

#[tokio::test]
async fn the_given_key_admits_the_request() {
    let (_state, keys) = keys_over(MASTER_ONLY);
    let mut token = keys
        .authenticate("Bearer sk-master", &request(HeaderMap::new()))
        .await
        .unwrap();
    assert_eq!(request_identity(&mut token).route.as_deref(), Some(ROUTE));
}

// user_api_key_auth raises a ProxyException for a rejected key, and the request's own key header is never read
#[rstest]
#[case::no_key("", None, "Authentication Error, No api key passed in.")]
#[case::request_header_ignored(
    "",
    Some("Bearer sk-master"),
    "Authentication Error, No api key passed in."
)]
#[case::not_bearer(
    "Bearer ",
    None,
    "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix."
)]
#[tokio::test]
async fn a_rejected_key_is_the_proxy_exception_it_raised(
    #[case] api_key: &str,
    #[case] header_key: Option<&str>,
    #[case] message: &str,
) {
    let (_state, keys) = keys_over(MASTER_ONLY);
    let mut headers = HeaderMap::new();
    if let Some(value) = header_key {
        headers.insert("x-litellm-api-key", HeaderValue::from_str(value).unwrap());
    }
    let failure = keys
        .authenticate(api_key, &request(headers))
        .await
        .unwrap_err();
    assert_eq!(
        failure,
        AuthFailure::Proxy {
            code: Some("401".to_owned()),
            message: message.to_owned(),
        }
    );
}

#[tokio::test]
async fn a_dropped_server_is_unclassified() {
    let keys = ServerKeys {
        state: Weak::new(),
        master: None,
    };
    let failure = keys
        .authenticate("Bearer sk-master", &request(HeaderMap::new()))
        .await
        .unwrap_err();
    assert!(matches!(failure, AuthFailure::Unclassified(_)));
}

// get_api_key_from_custom_header reads litellm_key_header_name off the request, after the api_key argument
#[tokio::test]
async fn a_configured_key_header_is_read_off_the_request() {
    let (_state, keys) = keys_over(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: x-litellm-api-key\n",
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-litellm-api-key",
        HeaderValue::from_static("Bearer sk-master"),
    );
    let mut token = keys.authenticate("", &request(headers)).await.unwrap();
    assert_eq!(request_identity(&mut token).route.as_deref(), Some(ROUTE));
}

fn denied(status: StatusCode, body: &'static str) -> Denied {
    let response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::WWW_AUTHENTICATE, "Bearer")
        .body(Body::from(body))
        .unwrap();
    Denied {
        response: Box::new(response),
        failure: None,
    }
}

// an HTTPException from user_api_key_auth keeps its status, detail and headers for the fallback arms
#[tokio::test]
async fn a_401_detail_is_the_http_exception_it_raised() {
    let failure = raised(denied(
        StatusCode::UNAUTHORIZED,
        r#"{"detail":"Invalid proxy server token passed."}"#,
    ))
    .await;
    assert_eq!(
        failure,
        AuthFailure::Http {
            status: 401,
            detail: json!("Invalid proxy server token passed."),
            headers: vec![("www-authenticate".to_owned(), "Bearer".to_owned())],
        }
    );
}

// an answer that is neither exception's shape stays out of both fallback arms
#[tokio::test]
async fn a_plain_text_500_is_unclassified() {
    let failure = raised(denied(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal Server Error",
    ))
    .await;
    assert_eq!(
        failure,
        AuthFailure::Unclassified("Internal Server Error".to_owned())
    );
}

// request.client is the direct peer the trusted proxy ranges are matched against
#[tokio::test]
async fn the_rebuilt_request_carries_the_direct_peer() {
    let (state, _keys) = keys_over(MASTER_ONLY);
    let mut admission = request(HeaderMap::new());
    admission.client_ip = Some("10.1.2.3".to_owned());
    let rebuilt = key_request(&state, "Bearer sk-master", &admission).unwrap();
    let peer = rebuilt
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .unwrap();
    assert_eq!(peer.0.ip(), IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3)));
}
