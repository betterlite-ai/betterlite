use rcgen::{CertificateParams, KeyPair};
use rustls::{
    ServerConfig,
    crypto::aws_lc_rs,
    pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpListener,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;

use axum::http::{Method, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use std::net::SocketAddr;
use tower::ServiceExt as _;

use super::{
    RESULT, SEARCH, context, gateway, index_request, master_caller, post, reply, routes, send,
    serve, state_for,
};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::server::shared_state::shared;
use crate::state::ServerState;

#[tokio::test]
async fn malformed_registered_header_credential_is_sanitized() {
    let secret = "Bearer must-not-leak";
    let config = format!(
        "credential_list:\n  - credential_name: stored\n    credential_info: {{}}\n    credential_values:\n      extra_headers: '{secret}'\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      litellm_credential_name: stored"
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(body.to_string().contains("extra_headers"));
    assert!(!body.to_string().contains(secret));
}

#[tokio::test]
async fn registered_header_credential_rejects_nontext_values() {
    let config = "credential_list:\n  - credential_name: stored\n    credential_info: {}\n    credential_values:\n      extra_headers: {Authorization: 3}\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      litellm_credential_name: stored";
    let (_, body) = send(
        &gateway(config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body.get("detail"),
        Some(&JsonValue::from(
            "the extra_headers field has an invalid type"
        ))
    );
}

#[tokio::test]
async fn unsupported_registered_credential_field_is_named_and_rejected() {
    let config = "credential_list:\n  - credential_name: stored\n    credential_info: {}\n    credential_values: {ssl_protocol: TLSv1}\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      litellm_credential_name: stored";
    let (_, body) = send(
        &gateway(config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body.get("detail"),
        Some(&JsonValue::from(
            "unsupported vector store credential field: ssl_protocol"
        ))
    );
}

#[rstest]
#[case::disable("true", false)]
#[case::enable("false", true)]
#[tokio::test]
async fn registered_ssl_verify_overrides_the_global_setting(
    #[case] global: &str,
    #[case] verified: bool,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    let config = format!("litellm_settings:
  ssl_verify: {global}
credential_list:
  - credential_name: stored
    credential_info: {{}}
    credential_values: {{ssl_verify: {verified}}}
vector_store_registry:
  - vector_store_name: notes
    litellm_params: {{vector_store_id: vs_a, custom_llm_provider: openai, api_base: '{base}', api_key: sk-stored, litellm_credential_name: stored}}");
    let app = gateway(&config, BTreeMap::new());
    let (connected, response) = tokio::join!(
        timeout(Duration::from_secs(5), serve_self_signed(listener)),
        app.oneshot(post(SEARCH, r#"{"query":"hello"}"#))
    );
    assert_eq!(connected.unwrap(), !verified);
    assert_eq!(response.unwrap().status().is_success(), !verified);
}

async fn serve_self_signed(listener: TcpListener) -> bool {
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    let (socket, _peer) = listener.accept().await.unwrap();
    let Ok(stream) = TlsAcceptor::from(Arc::new(config)).accept(socket).await else {
        return false;
    };
    let mut reader = BufReader::new(stream);
    let mut length = 0_usize;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    reader.read_exact(&mut vec![0_u8; length]).await.unwrap();
    let body = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{RESULT}",
        RESULT.len()
    );
    reader.get_mut().write_all(body.as_bytes()).await.unwrap();
    reader.get_mut().shutdown().await.unwrap();
    true
}

#[rstest]
#[case::bad_query(r#"{"query":7,"model":"alias"}"#, StatusCode::BAD_REQUEST)]
#[case::nullable(
    r#"{"query":"hello","model":"alias","timeout":null,"request_timeout":null}"#,
    StatusCode::OK
)]
#[tokio::test]
async fn argument_types_are_checked_before_sdk_dispatch(
    #[case] payload: &str,
    #[case] status: StatusCode,
) {
    let config = "vector_store_registry:
  - vector_store_name: notes
    litellm_params: {vector_store_id: vs_a, custom_llm_provider: openai, litellm_credential_name: stored}
credential_list:
  - credential_name: stored
    credential_info: {}
    credential_values: {mock_response: sample}";
    let (_, body) = send(
        &gateway(config, BTreeMap::new()),
        post(SEARCH, payload),
        status,
    )
    .await;
    if status == StatusCode::BAD_REQUEST {
        assert_eq!(
            body.get("detail"),
            Some(&JsonValue::from("the query field has an invalid type"))
        );
    } else {
        assert_eq!(
            body.get("search_query"),
            Some(&JsonValue::from("sample query"))
        );
    }
}

#[tokio::test]
async fn unused_ca_file_cannot_break_indexes_or_default_requests() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let state = missing_ca_state(server.address);
    let app = routes(&state, ProcessorSettings::default());
    let caller = r#"{"user_role":"internal_user"}"#;
    send(
        &app,
        index_request(Method::GET, context(caller)),
        StatusCode::FORBIDDEN,
    )
    .await;
    let mut mocked = post(
        "/vector_stores/offline/search",
        r#"{"query":"hello","ssl_verify":true}"#,
    );
    mocked.extensions_mut().insert(master_caller());
    let (_, sample) = send(&app, mocked, StatusCode::OK).await;
    assert_eq!(
        sample.get("search_query"),
        Some(&JsonValue::from("sample query"))
    );
    let mut verified = post(SEARCH, r#"{"query":"hello","ssl_verify":true}"#);
    verified.extensions_mut().insert(context(caller));
    send(&app, verified, StatusCode::INTERNAL_SERVER_ERROR).await;
    let mut request = post(SEARCH, r#"{"query":"hello"}"#);
    request.extensions_mut().insert(context(caller));
    send(&app, request, StatusCode::OK).await;
    let wire = super::finish(server).await.unwrap();
    assert!(wire.line.contains("/default/vector_stores/"));
}

fn missing_ca_state(address: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        "litellm_settings:
  ssl_verify: false
  api_key: sk-default
  api_base: http://{address}/default
vector_store_registry:
  - vector_store_name: offline
    litellm_params: {{vector_store_id: offline, custom_llm_provider: openai, litellm_credential_name: stored}}
credential_list:
  - credential_name: stored
    credential_info: {{}}
    credential_values: {{mock_response: sample}}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_for(&config);
    let env = BTreeMap::from([(
        "SSL_CERT_FILE".to_owned(),
        "/missing/vector-ca.pem".to_owned(),
    )]);
    let injected = shared(
        Arc::clone(&state.executor.bundled_catalog),
        state.shared.client.clone(),
        env,
    )
    .unwrap();
    Arc::new(ServerState::new(
        &config,
        Arc::clone(&state.executor),
        Arc::new(injected),
    ))
}
