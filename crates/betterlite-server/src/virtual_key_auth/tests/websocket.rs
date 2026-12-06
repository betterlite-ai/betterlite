use secrecy::SecretString;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::http::HeaderMap;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::virtual_key_auth::ports::Telemetry;
use crate::virtual_key_auth::tests::support::*;
use crate::virtual_key_auth::websocket::{
    self, SocketAnswer, SocketDenied, SocketException, SocketRequest,
};

fn socket(headers: &HeaderMap) -> SocketRequest<'_> {
    SocketRequest {
        headers,
        query: None,
        scope_path: Some("/v1/models"),
        root_path: None,
        app_root_path: None,
        body: br#"{"model":"test"}"#.to_vec(),
    }
}

fn authenticated(answer: SocketAnswer) -> UserAPIKeyAuth {
    match answer {
        SocketAnswer::Authenticated(token) => *token,
        SocketAnswer::Denied(denied) => {
            panic!(
                "the socket authenticates, but was denied: {}",
                detail(&denied)
            )
        }
    }
}

fn denied(answer: SocketAnswer) -> SocketDenied {
    match answer {
        SocketAnswer::Authenticated(_) => panic!("the socket must be denied"),
        SocketAnswer::Denied(denied) => denied,
    }
}

fn detail(denied: &SocketDenied) -> String {
    match &denied.exception {
        SocketException::Http { status, detail } => format!("HTTP {status}: {detail}"),
        SocketException::WebSocket { code } => format!("WebSocket {code}"),
    }
}

#[tokio::test]
async fn websocket_scope_defeats_host_poisoning() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let headers = header_map(&[
        ("host", "poisoned.example"),
        ("authorization", "Bearer sk-master"),
    ]);
    let token = authenticated(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    assert_eq!(route_of(&token).as_deref(), Some("/v1/models"));
    assert_eq!(
        token_view(&token).api_key.as_deref(),
        Some("litellm_proxy_master_key")
    );
}

#[tokio::test]
async fn websocket_header_precedence_and_case() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let headers = header_map(&[
        ("AUTHORIZATION", "Bearer sk-master"),
        ("API-KEY", "sk-wrong"),
        ("SEC-WEBSOCKET-PROTOCOL", "openai-insecure-api-key.sk-worse"),
        ("x-litellm-api-key", "sk-wrong"),
    ]);
    let token = authenticated(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    assert_eq!(
        token_view(&token).api_key.as_deref(),
        Some("litellm_proxy_master_key")
    );
}

#[tokio::test]
async fn websocket_custom_header_overrides_authorization() {
    let state = state_yaml(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: x-litellm-api-key\n",
    );
    let headers = header_map(&[
        ("authorization", "Bearer sk-master"),
        ("x-litellm-api-key", "Bearer sk-other"),
    ]);
    let denial = denied(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    match denial.exception {
        SocketException::Http { status, detail } => {
            assert_eq!(status, 403);
            assert_eq!(detail, "No connected db.");
        }
        SocketException::WebSocket { code } => {
            panic!("a custom key header takes precedence, got WebSocket {code}")
        }
    }
}

#[tokio::test]
async fn websocket_api_key_precedes_protocol() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let headers = header_map(&[
        ("api-key", "sk-master"),
        ("sec-websocket-protocol", "openai-insecure-api-key.sk-worse"),
    ]);
    let token = authenticated(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    assert_eq!(
        token_view(&token).api_key.as_deref(),
        Some("litellm_proxy_master_key")
    );
}

#[tokio::test]
async fn websocket_first_protocol_empty_stops() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let headers = header_map(&[(
        "sec-websocket-protocol",
        "openai-insecure-api-key.,openai-insecure-api-key.sk-master",
    )]);
    let denial = denied(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    assert_eq!(denial.close_code, Some(1008));
    match &denial.exception {
        SocketException::Http { status, detail } => {
            assert_eq!(*status, 403);
            assert_eq!(detail, "No API key provided");
        }
        SocketException::WebSocket { code } => panic!("an HTTP rejection closes, got {code}"),
    }
}

#[tokio::test]
async fn websocket_empty_bearer_reaches_auth() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let headers = header_map(&[("authorization", "Bearer ")]);
    let denial = denied(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    assert_eq!(denial.close_code, Some(1008));
    match &denial.exception {
        SocketException::Http { status, detail } => {
            assert_eq!(*status, 403);
            assert!(detail.contains("Malformed API Key passed in."), "{detail}");
        }
        SocketException::WebSocket { code } => panic!("an HTTP rejection closes, got {code}"),
    }
}

#[tokio::test]
async fn websocket_missing_and_malformed_close1008_http403() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let headers = header_map(&[]);
    let denial = denied(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    assert_eq!(denial.close_code, Some(1008));
    match &denial.exception {
        SocketException::Http { status, detail } => {
            assert_eq!(*status, 403);
            assert_eq!(detail, "No API key provided");
        }
        SocketException::WebSocket { code } => panic!("an HTTP rejection closes, got {code}"),
    }
}

#[tokio::test]
async fn websocket_malformed_authorization_closes() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let headers = header_map(&[("authorization", "Token sk-x")]);
    let denial = denied(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    assert_eq!(denial.close_code, Some(1008));
    match &denial.exception {
        SocketException::Http { status, detail } => {
            assert_eq!(*status, 403);
            assert_eq!(detail, "Invalid Authorization header format");
        }
        SocketException::WebSocket { code } => panic!("an HTTP rejection closes, got {code}"),
    }
}

#[tokio::test]
async fn websocket_invalid_key_quiet1008() {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let resolver = Arc::new(FakeResolver::invalid());
    let port: Arc<dyn MasterKeyResolver> = Arc::<FakeResolver>::clone(&resolver);
    let slot = Arc::get_mut(&mut state).expect("the state is unshared");
    slot.auth_key_validation.has_database = true;
    *slot
        .master_database_auth
        .resolver
        .lock()
        .expect("the resolver slot locks") = Some(port);
    let headers = header_map(&[("authorization", "Bearer sk-revoked")]);
    let denial = denied(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    assert!(denial.close_code.is_none());
    match &denial.exception {
        SocketException::WebSocket { code } => assert_eq!(*code, 1008),
        SocketException::Http { status, detail } => {
            panic!("an invalid key is quiet, got HTTP {status}: {detail}")
        }
    }
    assert_eq!(resolver.calls.load(Ordering::Acquire), 1_usize);
}

#[tokio::test]
async fn websocket_query_reaches_the_synthetic_uri() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let headers = header_map(&[("authorization", "Bearer sk-master")]);
    let request = SocketRequest {
        query: Some("model=bad query"),
        ..socket(&headers)
    };
    let denial = denied(
        websocket::authenticate(state, Some(SecretString::from("sk-master")), request).await,
    );
    assert_eq!(denial.close_code, Some(1008));
    match &denial.exception {
        SocketException::Http { status, detail } => {
            assert_eq!(*status, 403);
            assert_eq!(detail, "the WebSocket request URI is not valid");
        }
        SocketException::WebSocket { code } => {
            panic!("an invalid URI rejects over HTTP, got {code}")
        }
    }
}

// an empty header value is absent, so the next credential source answers, as `if not authorization` and `if not api_key` do
#[tokio::test]
async fn websocket_empty_header_values_fall_through() {
    let first_state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let empty_authorization = header_map(&[("authorization", ""), ("api-key", "sk-master")]);
    let from_api_key = authenticated(
        websocket::authenticate(
            first_state,
            Some(SecretString::from("sk-master")),
            socket(&empty_authorization),
        )
        .await,
    );
    assert_eq!(
        token_view(&from_api_key).api_key.as_deref(),
        Some("litellm_proxy_master_key")
    );

    let second_state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let empty_api_key = header_map(&[
        ("api-key", ""),
        (
            "sec-websocket-protocol",
            "openai-insecure-api-key.sk-master",
        ),
    ]);
    let from_protocol = authenticated(
        websocket::authenticate(
            second_state,
            Some(SecretString::from("sk-master")),
            socket(&empty_api_key),
        )
        .await,
    );
    assert_eq!(
        token_view(&from_protocol).api_key.as_deref(),
        Some("litellm_proxy_master_key")
    );
}

#[tokio::test]
async fn websocket_other_failure_logs_close403() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let headers = header_map(&[("authorization", "Bearer sk-unknown")]);
    let denied = denied(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    assert_eq!(denied.close_code, Some(1008));
    match &denied.exception {
        SocketException::Http { status, detail } => {
            assert_eq!(*status, 403);
            assert_eq!(detail, "No connected db.");
        }
        SocketException::WebSocket { code } => panic!("an HTTP rejection closes, got {code}"),
    }
}

#[tokio::test]
async fn websocket_synthetic_uri_keeps_the_scope_path() {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let telemetry = Arc::new(RecordingTelemetry::default());
    let recorded: Telemetry = Arc::<RecordingTelemetry>::clone(&telemetry);
    let slot = Arc::get_mut(&mut state).expect("the state is unshared");
    slot.virtual_key_auth.telemetry = Some(recorded);
    let headers = header_map(&[("authorization", "Bearer sk-master")]);
    let token = authenticated(
        websocket::authenticate(
            state,
            Some(SecretString::from("sk-master")),
            socket(&headers),
        )
        .await,
    );
    // the opaque span telemetry attached cannot be serialized, so read the route
    assert_eq!(route_of(&token).as_deref(), Some("/v1/models"));
    let paths = telemetry.paths.lock().expect("the telemetry paths lock");
    assert_eq!(paths.len(), 1_usize);
    assert_eq!(paths.first().map(String::as_str), Some("/v1/models"));
}
