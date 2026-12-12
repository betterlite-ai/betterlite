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

use axum::body::to_bytes;
use axum::http::{Method, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use std::net::SocketAddr;
use tower::ServiceExt as _;

use super::{
    CREATE, RESULT, SEARCH, assert_error, context, gateway, index_request, post, reply, routes,
    send, serve, state_for,
};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::server::shared_state::shared;
use crate::state::ServerState;

#[tokio::test]
async fn modeled_create_keeps_the_explicit_provider_override() {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"name":"fileSearchStores/a","displayName":"notes","createTime":"2025-01-01T00:00:00.000Z"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small";
    let app = gateway(
        config,
        BTreeMap::from([
            (
                "GEMINI_API_BASE".to_owned(),
                format!("http://{}", server.address),
            ),
            ("GEMINI_API_KEY".to_owned(), "studio-key".to_owned()),
        ]),
    );
    let (_, body) = send(
        &app,
        post(
            "/v1/vector_stores",
            r#"{"name":"notes","model":"alias","custom_llm_provider":"gemini"}"#,
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("id"), Some(&JsonValue::from("fileSearchStores/a")));
    let wire = server.finish().unwrap();
    assert_eq!(wire.line, "POST /v1beta/fileSearchStores HTTP/1.1");
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("x-goog-api-key: studio-key")
    );
}

#[tokio::test]
async fn empty_deployment_credentials_fall_back_to_global_values() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: ''\n      api_key: ''\nlitellm_settings:\n  api_base: http://{}/global\n  api_key: sk-global",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/global/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-global")
    );
}

#[tokio::test]
async fn empty_declared_provider_uses_deployment_model_prefix() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      custom_llm_provider: ''\n      api_base: http://{}/deployed\n      api_key: sk-deploy",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/deployed/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-deploy")
    );
}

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

#[tokio::test]
async fn model_group_selection_is_scoped_to_the_callers_team() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::new() }
        .load(&format!(
            "model_list:\n  - model_name: shared\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/team-a\n      api_key: sk-team-a\n    model_info: {{team_id: team-a, team_public_model_name: shared}}\n  - model_name: shared\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/team-b\n      api_key: sk-team-b\n    model_info: {{team_id: team-b, team_public_model_name: shared}}",
            address = server.address
        ))
        .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"query":"hello","model":"shared"}"#);
    request.extensions_mut().insert(context(
        r#"{"team_id":"team-a","user_role":"internal_user"}"#,
    ));
    send(&app, request, StatusCode::OK).await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/team-a/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-team-a")
    );
    assert!(!wire.head.contains("sk-team-b"));
}

#[tokio::test]
async fn deployment_id_selects_its_model() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy\n    model_info: {{id: deployment-id}}",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"deployment-id"}"#),
        StatusCode::OK,
    )
    .await;
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .contains("/deployed/vector_stores/vs_a/search")
    );
}

#[tokio::test]
async fn configured_deployment_mock_answers_search_without_provider_io() {
    let config = "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://127.0.0.1:1\n      mock_response: sample";
    let (_, body) = send(
        &gateway(config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    let sample = r#"{"object":"vector_store.search_results.page","search_query":"sample query","data":[{"score":0.95,"content":[{"text":"This is a sample search result from the vector store.","type":"text"}]}]}"#;
    assert_eq!(body, serde_json::from_str::<JsonValue>(sample).unwrap());
}

#[tokio::test]
async fn search_keeps_a_recognized_prefix_that_provider_inference_reclassifies() {
    let app = gateway(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: azure/command-a-03-2025\n      api_base: http://127.0.0.1:1\n      api_key: sk-azure",
        BTreeMap::new(),
    );
    let response = app
        .oneshot(post(SEARCH, r#"{"query":"hello","model":"alias"}"#))
        .await
        .unwrap();
    assert!(!response.status().is_success());
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert!(body.to_string().contains("azure"));
}

#[rstest]
#[case::passthrough("  pass_through_request_timeout: 1")]
#[case::default_params("router_settings:\n  default_litellm_params: {timeout: 1}")]
#[tokio::test]
async fn modeled_create_uses_router_timeout_instead_of_passthrough_timeout(#[case] settings: &str) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], CREATE),
        Duration::from_secs(2),
    )
    .unwrap();
    let config = format!(
        "{settings}\nmodel_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy",
        server.address
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post("/v1/vector_stores", r#"{"name":"notes","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("id"), Some(&JsonValue::from("vs_a")));
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .contains("/deployed/vector_stores")
    );
}

#[rstest]
#[case::teamless(
    "private",
    r#"{"user_role":"internal_user"}"#,
    StatusCode::TOO_MANY_REQUESTS
)]
#[case::viewer(
    "private",
    r#"{"user_role":"proxy_admin_viewer"}"#,
    StatusCode::TOO_MANY_REQUESTS
)]
#[case::scoped_admin(
    "private",
    r#"{"user_role":"proxy_admin","team_id":"other"}"#,
    StatusCode::BAD_REQUEST
)]
#[case::alias(
    "alias",
    r#"{"user_role":"internal_user","team_id":"other"}"#,
    StatusCode::BAD_REQUEST
)]
#[case::group(
    "group",
    r#"{"user_role":"internal_user"}"#,
    StatusCode::TOO_MANY_REQUESTS
)]
#[case::by_id(
    "owned-id",
    r#"{"user_role":"internal_user","team_id":"other"}"#,
    StatusCode::BAD_REQUEST
)]
#[tokio::test]
async fn foreign_team_is_excluded_before_selection(
    #[case] model: &str,
    #[case] caller: &str,
    #[case] status: StatusCode,
) {
    let source = "model_list:
  - model_name: private
    litellm_params: {model: openai/embedding, mock_response: forbidden}
    model_info: {team_id: owner, id: owned-id}
router_settings:
  model_group_alias: {alias: private}
  routing_groups:
    - {group_name: group, models: [private], routing_strategy: simple-shuffle}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, &format!(r#"{{"model":"{model}","query":"hello"}}"#));
    request.extensions_mut().insert(context(caller));
    let (_, body) = send(&app, request, status).await;
    if status == StatusCode::TOO_MANY_REQUESTS {
        assert_error(&body, "rate_limit_error", "429", &JsonValue::Null);
        assert!(
            body.to_string()
                .contains("No deployments available for selected model")
        );
    } else {
        assert!(body.to_string().contains("no healthy deployments"));
    }
}

#[rstest]
#[case::public("public", r#"{"user_role":"proxy_admin"}"#)]
#[case::group("group", r#"{"team_id":"owner","user_role":"internal_user"}"#)]
#[case::owned_id("owned-id", r#"{"team_id":"owner","user_role":"internal_user"}"#)]
#[tokio::test]
async fn authorized_team_candidates_are_callable(#[case] model: &str, #[case] caller: &str) {
    let source = "model_list:
  - model_name: private
    litellm_params: {model: openai/embedding, mock_response: allowed}
    model_info: {team_id: owner, team_public_model_name: public, id: owned-id}
router_settings:
  routing_groups:
    - {group_name: group, models: [private], routing_strategy: simple-shuffle}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, &format!(r#"{{"model":"{model}","query":"hello"}}"#));
    request.extensions_mut().insert(context(caller));
    let (_, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(
        body.get("search_query"),
        Some(&JsonValue::from("sample query"))
    );
}

#[rstest]
#[case::ambiguous(r#"{"user_role":"proxy_admin"}"#, StatusCode::BAD_REQUEST)]
#[case::own_team(r#"{"user_role":"proxy_admin","team_id":"a"}"#, StatusCode::OK)]
#[tokio::test]
async fn admin_public_name_requires_one_team(#[case] caller: &str, #[case] status: StatusCode) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(
        "model_list:
  - model_name: first
    litellm_params: {model: openai/first, mock_response: allowed}
    model_info: {team_id: a, team_public_model_name: shared, id: team-a-id}
  - model_name: second
    litellm_params: {model: openai/second, api_base: 'http://127.0.0.1:1'}
    model_info: {team_id: b, team_public_model_name: shared}",
    )
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"model":"shared","query":"hello"}"#);
    request.extensions_mut().insert(context(caller));
    let (_, body) = send(&app, request, status).await;
    if status == StatusCode::BAD_REQUEST {
        assert!(body.to_string().contains("multiple teams"));
        let mut direct = post(SEARCH, r#"{"model":"team-a-id","query":"hello"}"#);
        direct.extensions_mut().insert(context(caller));
        let (_, selected) = send(&app, direct, StatusCode::OK).await;
        assert_eq!(
            selected.get("search_query"),
            Some(&JsonValue::from("sample query"))
        );
    } else {
        assert_eq!(
            body.get("search_query"),
            Some(&JsonValue::from("sample query"))
        );
    }
}

#[rstest]
#[case::key(r#"{"models":["gold"]}"#)]
#[case::team(r#"{"team_models":["gold"]}"#)]
#[tokio::test]
async fn shared_model_only_uses_granted_credentials(#[case] principal: &str) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!("model_list:
  - model_name: shared
    litellm_params: {{model: openai/first, api_key: sk-silver, api_base: 'http://{address}/silver', weight: 1}}
    model_info: {{access_groups: [silver]}}
  - model_name: shared
    litellm_params: {{model: openai/second, api_key: sk-gold, api_base: 'http://{address}/gold'}}
    model_info: {{access_groups: [gold]}}", address = server.address);
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"model":"shared","query":"hello"}"#);
    request.extensions_mut().insert(context(principal));
    send(&app, request, StatusCode::OK).await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/gold/vector_stores/"));
    assert!(wire.head.contains("sk-gold"));
    assert!(!wire.head.contains("sk-silver"));
}

#[rstest]
#[case::skipped("bedrock_mantle/openai.gpt-oss-120b", "unused", "wanted", "")]
#[case::id_collision("openai/other", "wanted", "wanted", "")]
#[case::one_alias(
    "openai/other",
    "unused",
    "start",
    "litellm_settings:\n  model_alias_map: {start: wanted, wanted: other}"
)]
#[tokio::test]
async fn selection_keeps_the_original_configuration_row(
    #[case] first: &str,
    #[case] id: &str,
    #[case] model: &str,
    #[case] settings: &str,
) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!("model_list:
  - model_name: other
    litellm_params: {{model: {first}, api_key: sk-other}}
    model_info: {{id: {id}}}
  - model_name: wanted
    litellm_params: {{model: private-embedding-model, custom_llm_provider: openai, api_base: 'http://{}/wanted', api_key: sk-right}}
{settings}", server.address);
    let request = post(SEARCH, &format!(r#"{{"model":"{model}","query":"hello"}}"#));
    send(&gateway(&config, BTreeMap::new()), request, StatusCode::OK).await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/wanted/vector_stores/"));
    assert!(wire.head.contains("sk-right"));
    assert!(!wire.head.contains("sk-other"));
}

#[tokio::test]
async fn wildcard_keeps_the_resolved_gemini_model() {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"candidates":[]}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:
  - model_name: 'studio/*'
    litellm_params: {{model: 'gemini/*', api_base: 'http://{}', api_key: studio-key}}",
        server.address
    );
    let request = post(
        "/vector_stores/fileSearchStores/a/search",
        r#"{"model":"studio/gemini-2.0-flash","query":"hello"}"#,
    );
    send(&gateway(&config, BTreeMap::new()), request, StatusCode::OK).await;
    assert_eq!(
        server.finish().unwrap().line,
        "POST /v1beta/models/gemini-2.0-flash:generateContent HTTP/1.1"
    );
}

#[rstest]
#[case::search(
    "openai/embedding",
    SEARCH,
    r#"{"query":"hello","model":"alias","custom_llm_provider":"gemini"}"#,
    RESULT
)]
#[case::create(
    "azure/command-a-03-2025",
    "/v1/vector_stores",
    r#"{"name":"notes","model":"alias"}"#,
    CREATE
)]
#[tokio::test]
async fn route_uses_the_expected_openai_provider(
    #[case] model: &str,
    #[case] path: &str,
    #[case] body: &str,
    #[case] result: &str,
) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], result),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:
  - model_name: alias
    litellm_params: {{model: {model}, api_base: 'http://{}/selected', api_key: sk-openai}}",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(path, body),
        StatusCode::OK,
    )
    .await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/selected/vector_stores"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-openai")
    );
}

#[rstest]
#[case::credential("true", r#"{"query":"hello"}"#, false)]
#[case::deployment("false", r#"{"query":"hello","model":"secure"}"#, true)]
#[tokio::test]
async fn registered_ssl_verify_overrides_the_global_setting(
    #[case] global: &str,
    #[case] payload: &str,
    #[case] verified: bool,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    let config = format!("litellm_settings:
  ssl_verify: {global}
credential_list:
  - credential_name: stored
    credential_info: {{}}
    credential_values: {{ssl_verify: false}}
vector_store_registry:
  - vector_store_name: notes
    litellm_params: {{vector_store_id: vs_a, custom_llm_provider: openai, api_base: '{base}', api_key: sk-stored, litellm_credential_name: stored}}
model_list:
  - model_name: secure
    litellm_params: {{model: openai/embedding, ssl_verify: true}}");
    let app = gateway(&config, BTreeMap::new());
    let (connected, response) = tokio::join!(
        timeout(Duration::from_secs(5), serve_self_signed(listener)),
        app.oneshot(post(SEARCH, payload))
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
    let config = "model_list:
  - model_name: alias
    litellm_params: {model: openai/embedding, mock_response: sample}";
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
async fn wildcard_can_match_the_inferred_provider() {
    let source = "model_list:
  - model_name: 'openai/*'
    litellm_params: {model: 'openai/*', mock_response: sample}";
    let (_, body) = send(
        &gateway(source, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"gpt-4o"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        body.get("search_query"),
        Some(&JsonValue::from("sample query"))
    );
}

#[tokio::test]
async fn unresolved_model_keeps_the_requested_name() {
    let source = "model_list:
  - model_name: other
    litellm_params: {model: openai/embedding, mock_response: sample}";
    let (_, body) = send(
        &gateway(source, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"absent"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(body.to_string().contains("You passed in model=absent."));
}

#[rstest]
#[case::search(SEARCH, r#"{"query":"hello"}"#, RESULT)]
#[case::create("/v1/vector_stores", r#"{"name":"notes"}"#, CREATE)]
#[tokio::test]
async fn model_less_routes_use_the_first_team_model(
    #[case] path: &str,
    #[case] payload: &str,
    #[case] result: &str,
) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], result),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "litellm_settings:
  api_key: sk-global
  api_base: http://{address}/global
model_list:
  - model_name: private-a
    model_info: {{team_id: a, team_public_model_name: public-a}}
    litellm_params: {{model: openai/embedding, api_key: sk-team, api_base: 'http://{address}/team'}}
  - model_name: other
    model_info: {{team_id: a}}
    litellm_params: {{model: openai/other, api_key: sk-other, api_base: 'http://{address}/other'}}",
        address = server.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(path, payload);
    request
        .extensions_mut()
        .insert(context(r#"{"team_id":"a","user_role":"internal_user"}"#));
    send(&app, request, StatusCode::OK).await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/team/vector_stores"));
    assert!(wire.head.contains("sk-team"));
    assert!(!wire.head.contains("sk-global"));
}

#[rstest]
#[case::owner("owner", "reserved", true, StatusCode::OK)]
#[case::disabled("other", "reserved", true, StatusCode::BAD_REQUEST)]
#[case::enabled("other", "reserved", false, StatusCode::OK)]
#[case::available_sibling("other", "pool", true, StatusCode::OK)]
#[tokio::test]
async fn active_reservations_screen_vector_candidates(
    #[case] team: &str,
    #[case] model: &str,
    #[case] disabled: bool,
    #[case] status: StatusCode,
) {
    let windows = "[{start: '00:00', end: '12:00', timezone: UTC, team_ids: [owner]}, {start: '12:00', end: '00:00', timezone: UTC, team_ids: [owner]}]";
    let source = format!(
        "model_list:
  - model_name: reserved
    model_info: {{access_windows: {windows}}}
    litellm_params: {{model: openai/embedding, mock_response: sample}}
  - model_name: unavailable
    model_info: {{access_windows: {windows}}}
    litellm_params: {{model: openai/unavailable, api_base: 'http://127.0.0.1:1'}}
  - model_name: foreign
    model_info: {{team_id: owner}}
    litellm_params: {{model: openai/foreign, api_base: 'http://127.0.0.1:1'}}
  - model_name: pool
    model_info: {{access_windows: {windows}}}
    litellm_params: {{model: openai/blocked, weight: 1, api_base: 'http://127.0.0.1:1'}}
  - model_name: pool
    litellm_params: {{model: openai/available, mock_response: sample}}
router_settings:
  default_fallbacks: [unavailable, foreign, pool]"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let payload =
        format!(r#"{{"model":"{model}","query":"hello","disable_fallbacks":{disabled}}}"#);
    let mut request = post(SEARCH, &payload);
    request.extensions_mut().insert(context(&format!(
        r#"{{"team_id":"{team}","user_role":"internal_user"}}"#
    )));
    let (_, body) = send(&app, request, status).await;
    if status == StatusCode::BAD_REQUEST {
        let error = body.to_string();
        assert!(error.contains("Deployment reserved is reserved for another team until"));
    } else {
        assert_eq!(
            body.get("search_query"),
            Some(&JsonValue::from("sample query"))
        );
    }
}

#[rstest]
#[case::priority("preferred")]
#[case::fallback("missing")]
#[tokio::test]
async fn priority_and_default_fallback_select_the_primary(#[case] model: &str) {
    let source = "model_list:
  - model_name: backup
    litellm_params: {model: openai/backup, weight: 100, api_base: 'http://127.0.0.1:1'}
  - model_name: primary
    litellm_params: {model: openai/primary, mock_response: sample}
router_settings:
  default_fallbacks: [primary, backup]
  routing_groups:
    - {group_name: preferred, models: [backup, primary], routing_strategy: priority, model_priorities: {primary: 1, backup: 2}}";
    let request = post(SEARCH, &format!(r#"{{"model":"{model}","query":"hello"}}"#));
    let (_, body) = send(&gateway(source, BTreeMap::new()), request, StatusCode::OK).await;
    assert_eq!(
        body.get("search_query"),
        Some(&JsonValue::from("sample query"))
    );
}

#[rstest]
#[case::implicit(r#"{"name":"notes","model":"unclassified-model"}"#)]
#[case::explicit(r#"{"name":"notes","model":"unclassified-model","custom_llm_provider":"openai"}"#)]
#[tokio::test]
async fn wildcard_create_requires_a_resolvable_provider(#[case] payload: &str) {
    let source = "model_list:
  - model_name: '*'
    litellm_params: {model: '*', mock_response: sample}";
    let (_, body) = send(
        &gateway(source, BTreeMap::new()),
        post("/v1/vector_stores", payload),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_error(&body, "invalid_request_error", "400", &JsonValue::Null);
    assert!(body.to_string().contains("LLM Provider NOT provided"));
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
        SEARCH,
        r#"{"query":"hello","model":"offline","ssl_verify":true}"#,
    );
    mocked.extensions_mut().insert(context(caller));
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
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/default/vector_stores/"));
}

fn missing_ca_state(address: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        "litellm_settings:
  ssl_verify: false
  api_key: sk-default
  api_base: http://{address}/default
model_list:
  - model_name: offline
    litellm_params: {{model: openai/mock, mock_response: sample}}"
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

#[tokio::test]
async fn explicit_credentials_skip_the_model_less_team_default() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "litellm_settings:
  api_base: http://{}/global
model_list:
  - model_name: private-a
    model_info: {{team_id: a}}
    litellm_params: {{model: openai/embedding, mock_response: sample}}",
        server.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"query":"hello","api_key":"sk-explicit"}"#);
    request
        .extensions_mut()
        .insert(context(r#"{"team_id":"a","user_role":"internal_user"}"#));
    send(&app, request, StatusCode::OK).await;
    let wire = server.finish().unwrap();
    assert!(wire.head.contains("sk-explicit"));
    assert!(wire.line.contains("/global/vector_stores/"));
}

#[tokio::test]
async fn reserved_id_remains_unavailable_to_a_teamless_admin() {
    let source = "model_list:
  - model_name: private
    litellm_params: {model: openai/embedding, mock_response: sample}
    model_info:
      id: private-id
      team_id: owner
      access_windows:
        - {start: '00:00', end: '12:00', timezone: UTC, team_ids: [owner]}
        - {start: '12:00', end: '00:00', timezone: UTC, team_ids: [owner]}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"query":"hello","model":"private-id"}"#);
    request
        .extensions_mut()
        .insert(context(r#"{"user_role":"proxy_admin"}"#));
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert!(body.to_string().contains("reserved for another team"));
}

#[tokio::test]
async fn wildcard_matches_retain_the_key_access_group_constraint() {
    let source = "model_list:
  - model_name: 'openai/*'
    model_info: {access_groups: [silver]}
    litellm_params: {model: 'openai/*', weight: 1, api_base: 'http://127.0.0.1:1'}
  - model_name: 'openai/*'
    model_info: {access_groups: [gold]}
    litellm_params: {model: 'openai/*', mock_response: sample}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"query":"hello","model":"openai/gpt-4o"}"#);
    request
        .extensions_mut()
        .insert(context(r#"{"models":["gold"]}"#));
    let (_, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(
        body.get("search_query"),
        Some(&JsonValue::from("sample query"))
    );
}
