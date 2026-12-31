#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error as _;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_model_lists::credential::{CredentialEntry, CredentialSnapshot};
use betterlite_config::tls::TlsPolicyError;
use betterlite_core::api::vector_store_http_write::service::ClientSource as _;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use chrono::Utc;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::arguments::parse;
use super::catalog::ModelHint;
use super::failure::provider_message;
use super::provider::{SetupError, Source};
use super::{FileRoute, VectorFileCalls};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::router_routing::failure::generic_failure;
use crate::credentials::registry::CredentialRegistry;
use crate::messages_call::MessagesCallError;
use crate::state::ServerState;

const CONFIG: &str = "model_list: [{model_name: chat, litellm_params: {model: openai/gpt-4o}}]";

fn direct_server(address: SocketAddr) -> Arc<ServerState> {
    let source =
        format!("{CONFIG}\nlitellm_settings:\n  api_base: http://{address}\n  api_key: sk-global");
    state_from(&source, &BTreeMap::new())
}

#[rstest]
#[case::create(FileRoute::Create)]
#[case::list(FileRoute::List)]
#[case::retrieve(FileRoute::Retrieve)]
#[case::content(FileRoute::Content)]
#[case::update(FileRoute::Update)]
#[case::delete(FileRoute::Delete)]
#[tokio::test]
async fn unknown_fields_reach_sdk_kwargs(#[case] route: FileRoute) {
    let headers = [("content-type", "application/json")];
    let mock = serve(reply("200 OK", &headers, r#"{"id":"f"}"#), Duration::ZERO).unwrap();
    let state = direct_server(mock.address);
    let calls = VectorFileCalls::new(&state);
    let handle = logging(0.0_f64);
    let args: RequestMap = serde_json::from_str(
        r#"{"vector_store_id":"vs_a","file_id":"f","attributes":{},"future_key":{"n":0},
            "options":[{"Authorization":"Bearer nested-private","trace":"keep"}],
            "gigachat_access_token":"gigachat-private","private_key":{"value":"secret-material"}}"#,
    )
    .unwrap();
    let body = Box::pin(calls.call(route, &args, Some(&handle)))
        .await
        .unwrap();
    assert_eq!(body, serde_json::from_str::<Json>(r#"{"id":"f"}"#).unwrap());
    mock.finish().unwrap();
    let log = handle.state.lock().unwrap();
    assert_eq!(log.litellm_params.get("future_key"), args.get("future_key"));
    let options = serde_json::from_str::<Json>(r#"[{"trace":"keep"}]"#).unwrap();
    assert_eq!(log.litellm_params.get("options"), Some(&options));
    assert!(!log.litellm_params.contains_key("gigachat_access_token"));
    let logged = serde_json::to_string(&(&log.litellm_params, &log.model_call_details)).unwrap();
    assert!(!logged.contains("nested-private"));
    assert!(!logged.contains("gigachat-private"));
    assert!(!logged.contains("secret-material"));
    assert_eq!(
        log.optional_params.get("vector_store_id"),
        args.get("vector_store_id")
    );
    assert_eq!(
        log.litellm_params.contains_key("attributes"),
        !matches!(route, FileRoute::Create | FileRoute::Update)
    );
    assert_eq!(
        log.litellm_params.contains_key("file_id"),
        route == FileRoute::List
    );
}

#[rstest]
#[case::file(FileRoute::Create, "file_id", Json::Bool(false))]
#[case::store(FileRoute::Retrieve, "vector_store_id", Json::Null)]
#[case::chunking(FileRoute::Create, "chunking_strategy", Json::List(Vec::new()))]
#[case::limit(FileRoute::List, "limit", Json::Text("10x".to_owned()))]
#[case::overflow(FileRoute::List, "limit", Json::Text("9223372036854775808".to_owned()))]
#[case::headers(FileRoute::Content, "extra_headers", Json::Bool(true))]
#[case::attributes(FileRoute::Update, "attributes", Json::Null)]
#[case::timeout(FileRoute::Delete, "timeout", Json::Text("soon".to_owned()))]
#[case::credential(FileRoute::List, "litellm_credential_name", Json::Bool(true))]
#[case::provider(FileRoute::Update, "custom_llm_provider", Json::Bool(false))]
#[case::update_file(FileRoute::Update, "file_id", Json::Null)]
#[case::query(FileRoute::List, "extra_query", Json::Bool(true))]
#[case::body(FileRoute::Update, "extra_body", Json::List(Vec::new()))]
#[tokio::test]
async fn invalid_argument_names_the_field(
    #[case] route: FileRoute,
    #[case] field: &str,
    #[case] value: Json,
) {
    let state = state_from(CONFIG, &BTreeMap::new());
    let mut args: RequestMap =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","file_id":"f","attributes":{}}"#)
            .unwrap();
    args.insert(field.to_owned(), value);
    let error = Box::pin(VectorFileCalls::new(&state).call(route, &args, None))
        .await
        .unwrap_err();
    let failure = generic_failure(error);
    assert_eq!(failure.status(), 400);
    assert!(failure.to_string().contains(field), "{failure}");
}

#[tokio::test]
async fn collection_failure_belongs_to_one_attempt() {
    let response = reply(
        "404 Not Found",
        &[
            ("content-type", "application/json"),
            ("x-request-id", "missing"),
        ],
        r#"{"error":{"message":"store missing"}}"#,
    );
    let mock = serve(response, Duration::ZERO).unwrap();
    let state = direct_server(mock.address);
    let calls = VectorFileCalls::new(&state);
    let mut args: RequestMap =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","file_id":"f"}"#).unwrap();
    let first = Box::pin(calls.call(FileRoute::Create, &args, None))
        .await
        .unwrap_err();
    assert_eq!(generic_failure(first).status(), 404);
    mock.finish().unwrap();

    args.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("azure".to_owned()),
    );
    let second = Box::pin(calls.call(FileRoute::List, &args, None))
        .await
        .unwrap_err();
    let MessagesCallError::Call(failure) = generic_failure(second) else {
        panic!("missing list failure");
    };
    assert_eq!(failure.status, Some(500));
    assert!(failure.message.contains("not supported for azure"));
    assert!(failure.provider_headers.is_none());
}

#[tokio::test]
async fn update_requires_attributes() {
    let state = state_from(CONFIG, &BTreeMap::new());
    let args = serde_json::from_str(r#"{"vector_store_id":"vs_a","file_id":"f"}"#).unwrap();
    let error = Box::pin(VectorFileCalls::new(&state).call(FileRoute::Update, &args, None))
        .await
        .unwrap_err();
    let MessagesCallError::Call(failure) = generic_failure(error) else {
        panic!("missing attributes must fail the call");
    };
    assert_eq!(failure.status, Some(400));
    assert!(failure.message.contains("attributes"));
}

#[tokio::test]
async fn local_log_uses_the_request_identifiers_and_defaults() {
    let state = state_from(CONFIG, &BTreeMap::new());
    let calls = VectorFileCalls::new(&state);
    let args =
        serde_json::from_str(r#"{"model":"vs-group","litellm_call_id":"caller-id"}"#).unwrap();
    let log = calls
        .new_log(<&str>::from(FileRoute::Create), &args)
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(log.call_type, "avector_store_file_create");
    assert_eq!(log.litellm_call_id, "caller-id");
    assert_eq!(log.model, "vs-group");
    let generated = calls
        .new_log(<&str>::from(FileRoute::List), &RequestMap::new())
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(generated.call_type, "avector_store_file_list");
    assert!(generated.model.is_empty());
    Uuid::parse_str(&generated.litellm_call_id).unwrap();
}

#[rstest]
#[case::default(None, true)]
#[case::verified(Some(true), true)]
#[case::unverified(Some(false), false)]
#[tokio::test]
async fn matching_tls_reuses_the_proxy_client(#[case] verify: Option<bool>, #[case] same: bool) {
    let state = state_from(CONFIG, &BTreeMap::new());
    let calls = VectorFileCalls::new(&state);
    let source = Source {
        pool: &calls.clients,
        failure: &OnceCell::new(),
    };
    let pending = source.client(verify).unwrap();
    let mut timeout = None;
    let selected = pending.select(&mut timeout).await.unwrap();
    let again = source.client(verify).unwrap();
    let reused = again.select(&mut timeout).await.unwrap();
    assert!(Arc::ptr_eq(&selected.deployments, &reused.deployments));
    assert_eq!(
        Arc::ptr_eq(&state.shared.client.deployments, &selected.deployments),
        same
    );
}

#[rstest]
fn replays_the_vector_file_error_corpus(#[files("fuzz/corpus/vector_file_error/*")] path: PathBuf) {
    let input = fs::read_to_string(&path).unwrap();
    let message = provider_message(&input);
    match path.file_name().unwrap().to_str().unwrap() {
        "nested" => assert_eq!(message, "nested"),
        "flat" => assert_eq!(message, "flat"),
        "malformed" | "plain" => assert_eq!(message, input),
        _ => {}
    }
}

#[test]
fn alternate_policy_preserves_the_original_error() {
    let policy = Arc::new(TlsPolicyError::SecurityLevel);
    let error = SetupError::Policy(Arc::clone(&policy));
    assert_eq!(error.source().unwrap().to_string(), policy.to_string());
    let SetupError::Policy(cause) = error else {
        panic!("lost the policy failure");
    };
    assert!(Arc::ptr_eq(&cause, &policy));
}

#[tokio::test]
async fn broken_alternate_ca_only_affects_verified_requests() {
    let vars = BTreeMap::from([
        ("SSL_VERIFY".to_owned(), "false".to_owned()),
        (
            "SSL_CERT_FILE".to_owned(),
            "/missing/betterlite-vector-files-ca.pem".to_owned(),
        ),
    ]);
    let mock = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"id":"f"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "{CONFIG}\nlitellm_settings: {{api_base: 'http://{}', api_key: sk-global}}",
        mock.address
    );
    let calls = VectorFileCalls::new(&state_from(&config, &vars));
    let mut args: RequestMap =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","ssl_verify":true}"#).unwrap();
    let error = Box::pin(calls.call(FileRoute::List, &args, None))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("SSL_CERT_FILE"));
    args.shift_remove("ssl_verify");
    Box::pin(calls.call(FileRoute::List, &args, None))
        .await
        .unwrap();
    assert_eq!(
        mock.finish().unwrap().line,
        "GET /vector_stores/vs_a/files HTTP/1.1"
    );
}

fn install_managed_store(state: &ServerState) {
    let entry = CredentialEntry {
        credential_name: "live".to_owned(),
        credential_values: serde_json::from_str(
            r#"{"api_key":"sk-live","azure_ad_token":"managed-private","aws_session_token":"managed-session",
                "extra_headers":{"Authorization":"Bearer fallback-private","X-ApiKey":"managed-header"},
                "options":[{"headers":{"X-Api-Key":"nested-private","apiKey":"nested-compact"}}]}"#,
        ).unwrap(),
    };
    let store =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","litellm_credential_name":"live"}"#)
            .unwrap();
    let registry = VectorStoreRegistry {
        stores: vec![store],
        clock: Arc::new(Utc::now),
        credentials: Arc::new(CredentialSnapshot::new(vec![entry])),
    };
    *state.shared.vector_stores.stores.write().unwrap() = Some(registry);
}

#[rstest]
#[case::create(FileRoute::Create)]
#[case::list(FileRoute::List)]
#[case::retrieve(FileRoute::Retrieve)]
#[case::content(FileRoute::Content)]
#[case::update(FileRoute::Update)]
#[case::delete(FileRoute::Delete)]
#[tokio::test]
async fn shared_registry_values_take_precedence(#[case] route: FileRoute) {
    let headers = [("content-type", "application/json")];
    let mock = serve(reply("200 OK", &headers, r#"{"id":"f"}"#), Duration::ZERO).unwrap();
    let state = direct_server(mock.address);
    let calls = VectorFileCalls::new(&state);
    install_managed_store(&state);
    let args = serde_json::from_str(
        r#"{"vector_store_id":"vs_a","file_id":"f","attributes":{},"api_key":"sk-original","aws_web_identity_token":"request-private","vertex_ai_credentials":"vertex-private"}"#,
    )
    .unwrap();
    let handle = logging(0.0_f64);
    Box::pin(calls.call(route, &args, Some(&handle)))
        .await
        .unwrap();
    let sent = mock.finish().unwrap();
    let log = handle.state.lock().unwrap();
    let logged = serde_json::to_string(&(&log.litellm_params, &log.model_call_details)).unwrap();
    assert!(!logged.contains("managed-private"));
    assert!(!logged.contains("managed-session"));
    assert!(!logged.contains("fallback-private"));
    assert!(!logged.contains("managed-header"));
    assert!(!logged.contains("nested-private"));
    assert!(!logged.contains("nested-compact"));
    assert!(!logged.contains("sk-live"));
    assert!(!logged.contains("sk-original"));
    assert!(!logged.contains("request-private"));
    assert!(!logged.contains("vertex-private"));
    assert!(!log.litellm_params.contains_key("api_key"));
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-live")
    );
}

#[rstest]
#[case::named(false)]
#[case::managed(true)]
#[tokio::test]
async fn managed_credential_headers_stay_out_of_logs(#[case] managed: bool) {
    let headers = [("content-type", "application/json")];
    let mock = serve(reply("200 OK", &headers, r#"{"data":[]}"#), Duration::ZERO).unwrap();
    let state = direct_server(mock.address);
    if managed {
        install_managed_store(&state);
    }
    let item = serde_json::from_str(
        r#"{"credential_name":"live","credential_info":{},"credential_values":{
            "api_key":"sk-named",
            "extra_headers":{"Authorization":"Bearer named-private","X-Trace":"trace-id","X-ApiKey":"compact-private"},
            "options":[{"headers":{"Authorization":"Bearer option-private","X-Trace":"kept"}}]}}"#,
    )
    .unwrap();
    state.shared.credentials.upsert_credentials(vec![item]);
    let args =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","litellm_credential_name":"live"}"#)
            .unwrap();
    let handle = logging(0.0_f64);
    let calls = VectorFileCalls::new(&state);
    Box::pin(calls.call(FileRoute::List, &args, Some(&handle)))
        .await
        .unwrap();
    let sent = mock.finish().unwrap().head.to_ascii_lowercase();
    assert!(sent.contains("x-trace: trace-id"));
    assert!(sent.contains("x-apikey: compact-private"));
    assert!(sent.contains("authorization: bearer sk-named"));
    let log = handle.state.lock().unwrap();
    let options = serde_json::from_str::<Json>(r#"[{"headers":{"X-Trace":"kept"}}]"#).unwrap();
    assert_eq!(log.litellm_params.get("options"), Some(&options));
    let params = serde_json::to_string(&log.litellm_params).unwrap();
    let details = serde_json::to_string(&log.model_call_details).unwrap();
    assert!(!params.contains("named-private"));
    assert!(!details.contains("named-private"));
    assert!(!params.contains("compact-private"));
    assert!(!details.contains("compact-private"));
    assert!(!params.contains("option-private"));
    assert!(!details.contains("option-private"));
}

fn limit_arguments(state: &ServerState, named: bool) -> RequestMap {
    let fields = r#"{"default_api_key_rpm_limit":17,"default_api_key_tpm_limit":21,
        "apikey":"compact-secret","metadata":{"user_api_key_team_id":"team-2",
        "user_api_key_alias":"files","user_api_key_token":"token-secret"}}"#;
    let mut args =
        RequestMap::from([("vector_store_id".to_owned(), Json::Text("vs_a".to_owned()))]);
    if named {
        let item = serde_json::from_str(&format!(
            r#"{{"credential_name":"limits","credential_info":{{}},"credential_values":{fields}}}"#
        ))
        .unwrap();
        state.shared.credentials.upsert_credentials(vec![item]);
        args.insert(
            "litellm_credential_name".to_owned(),
            Json::Text("limits".to_owned()),
        );
    } else {
        args.extend(serde_json::from_str::<RequestMap>(fields).unwrap());
    }
    args
}

#[rstest]
#[case::request(false)]
#[case::credential(true)]
#[tokio::test]
async fn public_limits_and_team_metadata_reach_logs(#[case] named: bool) {
    let headers = [("content-type", "application/json")];
    let mock = serve(reply("200 OK", &headers, r#"{"data":[]}"#), Duration::ZERO).unwrap();
    let state = direct_server(mock.address);
    let args = limit_arguments(&state, named);
    let handle = logging(0.0_f64);
    let sdk = VectorFileCalls::new(&state);
    Box::pin(sdk.call(FileRoute::List, &args, Some(&handle)))
        .await
        .unwrap();
    mock.finish().unwrap();
    let log = handle.state.lock().unwrap();
    let params = &log.litellm_params;
    let public = serde_json::from_str::<Json>(
        r#"{"user_api_key_team_id":"team-2","user_api_key_alias":"files"}"#,
    )
    .unwrap();
    assert_eq!(params["metadata"], public);
    assert_eq!(
        params["default_api_key_rpm_limit"],
        Json::Number(serde_json::Number::from(17_u32))
    );
    assert_eq!(
        params["default_api_key_tpm_limit"],
        Json::Number(serde_json::Number::from(21_u32))
    );
    let Json::Object(details) = &log.model_call_details["litellm_params"] else {
        panic!("SDK parameters missing from model call details");
    };
    assert_eq!(details["metadata"], public);
    assert_eq!(
        details["default_api_key_rpm_limit"],
        params["default_api_key_rpm_limit"]
    );
    let logged = serde_json::to_string(&(params, &log.model_call_details)).unwrap();
    assert!(!logged.contains("compact-secret"));
    assert!(!logged.contains("token-secret"));
}

#[rstest]
#[case::explicit("sk-explicit", "sk-explicit")]
#[case::empty("", "sk-global")]
#[tokio::test]
async fn provider_key_precedes_globals_without_entering_kwargs(
    #[case] key: &str,
    #[case] expected: &str,
) {
    let mock = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"data":[]}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = direct_server(mock.address);
    let sdk = VectorFileCalls::new(&state);
    let handle = logging(1.0_f64);
    let args = RequestMap::from([
        ("vector_store_id".to_owned(), Json::Text("vs_a".to_owned())),
        ("api_key".to_owned(), Json::Text(key.to_owned())),
    ]);
    Box::pin(sdk.call(FileRoute::List, &args, Some(&handle)))
        .await
        .unwrap();
    let sent = mock.finish().unwrap();
    let auth = format!("authorization: bearer {expected}");
    assert!(sent.head.to_ascii_lowercase().contains(&auth));
    let log = handle.state.lock().unwrap();
    assert!(!log.litellm_params.contains_key("api_key"));
}

#[rstest]
#[case::credentials(true, Some("http://chosen.test"), Some("sk-selected"))]
#[case::defaults(true, None, None)]
#[case::store_key(false, None, Some("sk-store"))]
#[case::store_base(false, Some("http://store.test"), None)]
#[case::store_model(false, None, None)]
fn selected_fields_override_other_attempt_defaults(
    #[case] concrete: bool,
    #[case] base: Option<&str>,
    #[case] key: Option<&str>,
) {
    let hint = ModelHint {
        target: "chosen".to_owned(),
        concrete_model: concrete.then(|| "openai/concrete".to_owned()),
        base: base.map(str::to_owned),
        key: key.map(|value| SecretString::from(value.to_owned())),
        headers: None,
    };
    let args = serde_json::from_str(
        r#"{"vector_store_id":"vs_a","model":"openai/other","api_base":"http://other.test","api_key":"sk-other"}"#,
    ).unwrap();
    let parsed = parse(
        FileRoute::List,
        &args,
        &CredentialRegistry::default(),
        Some(&hint),
    )
    .unwrap();
    let model = if concrete {
        "openai/concrete"
    } else {
        "openai/other"
    };
    assert_eq!(parsed.fields["model"], model);
    let expected_base = base.or((!concrete).then_some("http://other.test"));
    assert_eq!(
        parsed
            .fields
            .get("api_base")
            .map(|value| value.as_str().unwrap()),
        expected_base
    );
    assert!(parsed.fields.get("api_key").is_none());
    let expected_key = key.or((!concrete).then_some("sk-other"));
    assert_eq!(
        parsed.api_key.as_ref().map(ExposeSecret::expose_secret),
        expected_key
    );
}

#[test]
fn explicit_key_bypasses_an_invalid_named_key() {
    let registry = CredentialRegistry::default();
    let item = serde_json::from_str(
        r#"{"credential_name":"files","credential_info":{},"credential_values":{"api_key":false,"limit":5}}"#,
    ).unwrap();
    registry.upsert_credentials(vec![item]);
    let mut args =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","litellm_credential_name":"files"}"#)
            .unwrap();
    let Err(error) = parse(FileRoute::List, &args, &registry, None) else {
        panic!("a credential with a boolean API key was accepted");
    };
    let failure = generic_failure(error);
    assert_eq!(failure.status(), 400);
    assert!(failure.to_string().contains("api_key"));
    args.insert("api_key".to_owned(), Json::Text("sk-explicit".to_owned()));
    let parsed = parse(FileRoute::List, &args, &registry, None).unwrap();
    assert_eq!(parsed.fields["limit"].as_i64(), Some(5));
    assert_eq!(
        parsed.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-explicit")
    );
    assert!(parsed.fields.get("api_key").is_none());
}
