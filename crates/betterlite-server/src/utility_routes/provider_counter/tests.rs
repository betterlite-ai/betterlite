#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_errors::request_state::ReceivedClock;
use betterlite_bedrock::aws_endpoints::live_reads::AWS_BEARER_TOKEN_BEDROCK;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json as ModelJson;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, TimeZone as _, Utc};
use rstest::rstest;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::super::tests::router_selection::routed;
use super::super::tests::{config, message, request, serve_once};
use super::super::token_count::select;
use super::super::token_counter;
use super::count::ProviderCounter;
use super::signing_time;
use crate::app::inference::router_calls::realtime_executors::tests::add_deployment;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::state_for;

const BEDROCK_COUNT_REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"inputTokens\": 12}";

// a bearer written into the shared live map after startup reaches the count, so the counter reads Shared.live_secrets per call
#[tokio::test]
async fn bedrock_counter_reads_the_shared_live_secrets() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = routed(&config(&format!(
        "model_list:\n  - model_name: count-model\n    litellm_params:\n      model: bedrock/anthropic.claude-3-5-sonnet-20240620-v1:0\n      api_base: http://{address}\n      aws_region_name: us-east-1\n"
    )));
    state.shared.live_secrets.environment.lock().await.insert(
        AWS_BEARER_TOKEN_BEDROCK.to_owned(),
        "live-count-bearer".to_owned(),
    );
    let mut held = request("count-model");
    held.messages = Some(vec![message("user", "hello")]);
    let (result, served) = tokio::join!(
        token_counter(&state, &held, true),
        timeout(
            Duration::from_secs(5),
            serve_once(listener, BEDROCK_COUNT_REPLY)
        )
    );
    let request_head = served
        .expect("the count request arrives within the timeout")
        .to_lowercase();
    assert!(
        request_head.contains("authorization: bearer live-count-bearer"),
        "{request_head}"
    );
    let answer = result.expect("the provider count answers");
    assert_eq!(answer.total_tokens, 12);
}

#[tokio::test]
async fn selected_provider_and_vertex_pins_override_the_startup_row() {
    let state = routed(&config(
        "model_list:
  - model_name: voice
    litellm_params:
      model: gemini-2.5-flash
      custom_llm_provider: gemini
      vertex_project: old-project
      vertex_credentials: old-credentials
",
    ));
    let params: JsonObject = serde_json::from_str(
        r#"{
            "model":"gemini-2.5-flash",
            "custom_llm_provider":"vertex_ai",
            "vertex_project":"new-project",
            "vertex_ai_project":"other-project",
            "vertex_location":"",
            "vertex_ai_location":"europe-west1",
            "vertex_count_tokens_location":"us-east5",
            "vertex_ai_credentials":"selected-credentials"
        }"#,
    )
    .unwrap();
    add_deployment(&state, params);
    let picked = select(&state, "fresh").await.unwrap();
    let (_deployment, choice) = picked.counter(&state).unwrap();
    assert_eq!(choice.provider.as_deref(), Some("vertex_ai"));
    let Some(ProviderCounter::Vertex(vertex)) = choice.counter else {
        panic!("the selected provider should supply the Vertex counter");
    };
    let settings = &vertex.counter.settings;
    assert_eq!(settings.project.as_deref(), Some("new-project"));
    assert_eq!(settings.location.as_deref(), Some("europe-west1"));
    assert_eq!(
        settings.credentials.as_ref().unwrap().as_text(),
        Some("selected-credentials")
    );
}

#[rstest]
#[case::primary("vertex_credentials", "{}")]
#[case::alias("vertex_ai_credentials", "{}")]
#[case::null_primary("vertex_ai_credentials", r#"{"vertex_credentials":null}"#)]
#[case::empty_primary("vertex_ai_credentials", r#"{"vertex_credentials":""}"#)]
#[case::both("vertex_credentials", r#"{"vertex_ai_credentials":"other.json"}"#)]
#[tokio::test]
async fn live_vertex_document_takes_precedence_over_global_credentials(
    #[case] key: &str,
    #[case] other: &str,
) {
    let mut config = config(
        "model_list:\n  - model_name: initial\n    litellm_params: {model: openai/gpt-4o}\n",
    );
    config.sections.vertex_credential_sources.credentials =
        Some(ConfiguredCredentials::from_text("global.json".to_owned()).unwrap());
    let state = routed(&config);
    let mut params: JsonObject = serde_json::from_str(other).unwrap();
    let document = r#"{"type":"service_account","project_id":"live-project","private_key":"test-key","client_email":"counter@example.org"}"#;
    params.insert(key.to_owned(), serde_json::from_str(document).unwrap());
    params.insert(
        "model".to_owned(),
        ModelJson::Text("vertex_ai/gemini-2.5-flash".to_owned()),
    );
    add_deployment(&state, params);
    let picked = select(&state, "fresh").await.unwrap();
    let (_deployment, choice) = picked.counter(&state).unwrap();
    let Some(ProviderCounter::Vertex(vertex)) = choice.counter else {
        panic!("the selected provider should supply the Vertex counter");
    };
    let Some(ConfiguredCredentials::Source(source)) = vertex.counter.settings.credentials else {
        panic!("the selected credential should be a service account");
    };
    assert_eq!(source.project_id(), Some("live-project"));
    assert_eq!(
        state
            .config
            .sections
            .vertex_credential_sources
            .credentials
            .as_ref()
            .unwrap()
            .as_text(),
        Some("global.json")
    );
}

struct SigningClock;

#[test]
fn bedrock_rejects_a_signing_clock_before_the_epoch() {
    let before = DateTime::from_timestamp(-1, 0).unwrap();
    assert!(signing_time(before).is_err());
}

impl ReceivedClock for SigningClock {
    fn now(&self) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2025, 1, 2, 3, 4, 5).unwrap()
    }
}

#[tokio::test]
async fn live_bedrock_selection_keeps_the_endpoint_region_and_signing_credentials() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"inputTokens":23}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let mut state = state_for(&config(
        "model_list:\n  - model_name: initial\n    litellm_params: {model: openai/gpt-4o}\n",
    ));
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.clock = Arc::new(SigningClock);
    assert!(install_router(&state, false));
    router_calls(&state).unwrap();
    let params = format!(
        r#"{{"model":"bedrock/anthropic.claude-3-5-sonnet-20240620-v1:0","aws_bedrock_runtime_endpoint":"http://{}","aws_region_name":"eu-west-2","aws_access_key_id":"live-access","aws_secret_access_key":"live-secret","aws_session_token":"live-session"}}"#,
        upstream.address
    );
    add_deployment(&state, serde_json::from_str(&params).unwrap());
    let mut held = request("fresh");
    held.messages = Some(vec![message("user", "hello")]);
    let response = token_counter(&state, &held, true).await.unwrap();
    assert_eq!(response.total_tokens, 23);
    let received = upstream.finish().unwrap();
    assert!(received.line.contains("/count-tokens"));
    let headers = received.head.to_ascii_lowercase();
    assert!(headers.contains("x-amz-date: 20250102t030405z"));
    assert!(headers.contains("credential=live-access/20250102/"));
    assert!(headers.contains("/eu-west-2/bedrock/aws4_request"));
    assert!(headers.contains("x-amz-security-token: live-session"));
}

#[rstest]
#[case::key(r#""gemini_api_key":"studio-key""#, Some("studio-key"), &[], &["application/json"])]
#[case::headers(
    r#""gemini_api_key":{"Authorization":"Bearer studio-map","X-Tenant":"tenant-a"}"#,
    None,
    &["tenant-a"],
    &["application/json"]
)]
#[case::repeated_headers(
    r#""gemini_api_key":{"Authorization":"Bearer studio-map","X-Tenant":"tenant-a","x-tenant":"tenant-b"}"#,
    None,
    &["tenant-a", "tenant-b"],
    &["application/json"]
)]
#[case::mixed_case_order(
    r#""gemini_api_key":{"Authorization":"Bearer studio-map","x-tenant":"first","X-TENANT":"second","X-Tenant":"third","content-type":"other"}"#,
    None,
    &["first", "second", "third"],
    &["application/json", "other"]
)]
#[case::content_override(
    r#""gemini_api_key":{"Authorization":"Bearer studio-map","Content-Type":"custom","content-type":"other"}"#,
    None,
    &[],
    &["custom", "other"]
)]
#[case::explicit(r#""api_key":"explicit","gemini_api_key":{"Authorization":"Bearer studio-map","X-Tenant":"tenant-a","x-tenant":"tenant-b"}"#, Some("explicit"), &[], &["application/json"])]
#[case::environment(r#""gemini_api_key":null"#, Some("environment"), &[], &["application/json"])]
#[tokio::test]
async fn live_gemini_selection_uses_the_deployment_gemini_api_key(
    #[case] auth: &str,
    #[case] key: Option<&str>,
    #[case] tenants: &[&str],
    #[case] content_types: &[&str],
) {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"totalTokens":17}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let mut initial = config(
        "model_list:\n  - model_name: initial\n    litellm_params: {model: openai/gpt-4o}\n",
    );
    initial.sections.studio_identity.environment_key = Some(SecretString::from("environment"));
    let state = routed(&initial);
    let params = format!(
        r#"{{"model":"gemini/gemini-2.0-flash","api_base":"http://{}",{auth}}}"#,
        upstream.address
    );
    add_deployment(&state, serde_json::from_str(&params).unwrap());
    let mut held = request("fresh");
    held.contents =
        Some(serde_json::from_str(r#"[{"role":"user","parts":[{"text":"hello"}]}]"#).unwrap());
    let response = token_counter(&state, &held, true).await.unwrap();
    assert_eq!(response.total_tokens, 17);
    let received = upstream.finish().unwrap();
    assert!(received.line.contains("/gemini-2.0-flash:countTokens"));
    let headers = received.head.to_ascii_lowercase();
    let values = |prefix: &str| {
        headers
            .lines()
            .filter_map(|line| line.strip_prefix(prefix))
            .collect::<Vec<_>>()
    };
    assert_eq!(values("x-tenant: "), tenants);
    assert_eq!(values("content-type: "), content_types);
    assert_eq!(values("x-goog-api-key: "), key.as_slice());
    assert_eq!(
        headers.contains("authorization: bearer studio-map"),
        key.is_none()
    );
}

#[rstest]
#[case::invalid_shape("gemini", "gemini_api_key", "17")]
#[case::invalid_header("gemini", "gemini_api_key", r#"{"Authorization":true}"#)]
#[case::invalid_name("gemini", "gemini_api_key", r#"{"bad name":"first"}"#)]
#[case::invalid_repeat(
    "gemini",
    "gemini_api_key",
    r#"{"X-Tenant":"first","x-tenant":"bad\nvalue"}"#
)]
#[case::invalid_document("vertex_ai", "vertex_credentials", "false")]
#[case::invalid_alias("vertex_ai", "vertex_ai_credentials", "[]")]
#[tokio::test]
async fn invalid_provider_auth_is_rejected_before_counting(
    #[case] provider: &str,
    #[case] field: &str,
    #[case] auth: &str,
) {
    let initial = config(
        "model_list:\n  - model_name: initial\n    litellm_params: {model: openai/gpt-4o}\n",
    );
    let state = routed(&initial);
    let params = format!(r#"{{"model":"{provider}/gemini-2.0-flash","{field}":{auth}}}"#);
    add_deployment(&state, serde_json::from_str(&params).unwrap());
    let picked = select(&state, "fresh").await.unwrap();
    let Err(error) = picked.counter(&state) else {
        panic!("invalid {field} must not select global credentials");
    };
    assert!(error.to_string().contains(field));
}
