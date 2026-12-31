#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::api::realtime_http_calls::error::RealtimeHttpCallsError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::api::realtime_http_transport::error::{RealtimeHttpError, StatusFailure};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_sdk::router_call_contract::error::GenericError;
use rstest::rstest;
use secrecy::SecretString;
use tempfile::NamedTempFile;
use tokio::time::timeout;
use tracing::subscriber::with_default;

use super::super::tests::{answering_upstream, failing_upstream, fallback_config, installed};
use super::AttemptFailure;
use super::credential_order::declared_order;
use crate::api::realtime_secret_routes::call::Chosen;
use crate::api::realtime_secret_routes::errors::Route;
use crate::app::inference::router_calls::{load_credentials, router_calls};
use crate::app::inference::router_completion::chat_target::tests::upsert;
use crate::app::inference::router_completion::tests::install_router;
use crate::app::inference::router_routing::realtime;
use crate::proxy_router::handle::RouterHandle;
use crate::route_read_through::ModelReadThrough;
use crate::routes::tests::{empty_config, executor_and_shared, state_for};
use crate::state::ServerState;

fn voice_config(address: SocketAddr) -> Config {
    let source = format!(
        "model_list:
  - model_name: voice
    litellm_params:
      model: openai/gpt-4o-realtime-preview
      api_key: configured-key
      extra_headers: {{X-Tenant: voice}}
      api_base: http://{address}
router_settings:
  retry_after: 0
  num_retries: 1
"
    );
    signed_config(&source)
}

pub(crate) fn signed_config(source: &str) -> Config {
    let mut config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    config.general_settings.cipher.signing_key =
        Some(SecretString::from("realtime-test".to_owned()));
    config
}

pub(crate) fn configured(address: SocketAddr) -> Arc<ServerState> {
    let state = state_for(&voice_config(address));
    assert!(install_router(&state, false));
    router_calls(&state).unwrap();
    state
}

pub(crate) fn add_live(state: &ServerState, address: SocketAddr, model: &str) {
    let params =
        format!(r#"{{"model":"{model}","api_key":"live-key","api_base":"http://{address}"}}"#);
    add_deployment(state, serde_json::from_str(&params).unwrap());
}

pub(crate) fn header_deployment(state: &ServerState, address: SocketAddr, media: &str) {
    let params = format!(
        r#"{{
            "model":"openai/gpt-realtime",
            "api_key":"deployment-key",
            "api_base":"http://{address}",
            "extra_headers":{{
                "x-tenant":"First",
                "X-Tenant":"Second",
                "Content-Type":"{media}",
                "content-type":"application/other",
                "authorization":"additional",
                "Authorization":"Bearer override"
            }}
        }}"#
    );
    add_deployment(state, serde_json::from_str(&params).unwrap());
}

pub(crate) fn assert_header_order(request: &Request, media: &str) {
    let values = |name: &str| {
        request
            .head
            .lines()
            .filter_map(|line| line.split_once(": "))
            .filter_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value))
            .collect::<Vec<_>>()
    };
    assert_eq!(values("x-tenant"), ["First", "Second"]);
    assert_eq!(values("authorization"), ["Bearer override", "additional"]);
    assert_eq!(values("content-type"), [media, "application/other"]);
}

pub(crate) fn add_deployment(state: &ServerState, params: JsonObject) {
    upsert(
        &state.shared.router,
        DeploymentSpec {
            model_name: String::from("fresh"),
            litellm_params: params,
            model_info: serde_json::from_str(r#"{"id":"live-deployment"}"#).unwrap(),
            extra: JsonObject::new(),
        },
    );
}

pub(crate) fn retry_upstream(media: &str, body: &str) -> Serving<Vec<Request>> {
    serve_each(vec![
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json"), ("Retry-After", "37")],
            r#"{"error":{"message":"retry"}}"#,
        ),
        reply("200 OK", &[("content-type", media)], body),
    ])
    .unwrap()
}

#[rstest]
#[case::secret("acreate_realtime_client_secret", r#""session":{}"#, "num_retries: 1")]
#[case::transcription(
    "acreate_realtime_transcription_session",
    r#""transcription_session":{}"#,
    "litellm_credential_name: retry"
)]
#[case::webrtc(
    "arealtime_calls",
    r#""sdp_body":"dj0wDQo=","openai_ephemeral_key":"ephemeral""#,
    "num_retries: 1"
)]
#[tokio::test]
async fn merged_attempt_retries_override_zero_without_waiting_for_provider_cooldown(
    #[case] route: &'static str,
    #[case] payload: &str,
    #[case] setting: &str,
) {
    let upstream = retry_upstream("application/json", "{}");
    let source = format!(
        "model_list:
  - model_name: voice
    litellm_params:
      model: openai/gpt-realtime
      api_key: configured-key
      api_base: http://{}
      {setting}
router_settings:
  retry_after: 0
  num_retries: 0
",
        upstream.address
    );
    let server = installed(&source);
    let item = serde_json::from_str(
        r#"{"credential_name":"retry","credential_info":{},"credential_values":{"num_retries":1}}"#,
    )
    .unwrap();
    server.shared.credentials.upsert_credentials(vec![item]);
    let fields = serde_json::from_str(&format!(r#"{{"model":"voice",{payload}}}"#)).unwrap();
    let call = realtime::send(&server, route, &fields, None);
    let answer = timeout(Duration::from_secs(10), call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.status, 200);
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[tokio::test]
async fn fallback_rewrites_the_session_model_per_attempt() {
    let primary = failing_upstream(r#"{"error":{"message":"try another deployment"}}"#);
    let backup = answering_upstream(r#"{"value":"temporary"}"#);
    let models = ["openai/gpt-4o-realtime-preview", "openai/gpt-realtime"];
    let config = fallback_config(models, primary.address, backup.address);
    let server = installed(&config);
    let fields = serde_json::from_str(
        r#"{"model":"primary","session":{"type":"realtime","model":"primary"}}"#,
    )
    .unwrap();
    let route = Route::ClientSecret.call_type();
    let answer = realtime::send(&server, route, &fields, None).await.unwrap();
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, r#"{"value":"temporary"}"#);
    assert!(
        primary
            .finish()
            .unwrap()
            .body
            .contains("gpt-4o-realtime-preview")
    );
    assert!(backup.finish().unwrap().body.contains("gpt-realtime"));
}

#[test]
fn http_status_failures_keep_real_response_headers_for_backoff_and_cooldown() {
    let status = StatusFailure {
        status_code: 500,
        message: String::from("failed"),
        headers: serde_json::from_str(r#"{"Retry-After":"37"}"#).unwrap(),
    };
    let error = AttemptFailure::Http(RealtimeHttpCallsError::Dispatch(RealtimeHttpError::Status(
        status,
    )));
    let (raised, cooldown) = error.into_generic(Some(0));
    assert_eq!(raised.class().metadata().retry.num_retries, Some(0));
    assert_eq!(cooldown.as_ref().unwrap().get("retry-after"), Some("37"));
    let GenericError::Failed(failure) = raised else {
        panic!("expected the provider's HTTP status failure");
    };
    assert_eq!(failure.response_headers.as_deref(), cooldown.as_ref());
}

#[tokio::test]
async fn explicit_zero_suppresses_router_and_credential_retries() {
    let upstream = failing_upstream(r#"{"error":{"message":"do not retry"}}"#);
    let server = configured("127.0.0.1:1".parse().unwrap());
    let params = format!(
        r#"{{"model":"openai/gpt-realtime","api_base":"http://{}","num_retries":0,"litellm_credential_name":"retry"}}"#,
        upstream.address
    );
    add_deployment(&server, serde_json::from_str(&params).unwrap());
    let item = serde_json::from_str(
        r#"{"credential_name":"retry","credential_info":{},"credential_values":{"api_key":"late-key","num_retries":1}}"#,
    )
    .unwrap();
    server.shared.credentials.upsert_credentials(vec![item]);
    let fields = serde_json::from_str(r#"{"model":"fresh","session":{}}"#).unwrap();
    let route = Route::ClientSecret.call_type();
    let call = realtime::send(&server, route, &fields, None);
    let error = timeout(Duration::from_secs(10), call)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, "500");
    assert!(error.message.contains("do not retry"));
    assert!(upstream.finish().unwrap().head.contains("Bearer late-key"));
}

#[rstest]
#[case::null("null", None)]
#[case::zero("0", Some(0))]
#[case::resolved_environment(r#"" 2 ""#, Some(2))]
#[case::empty_environment(r#""""#, None)]
#[test]
fn retry_count_reads_deployment_numbers_and_resolved_environment(
    #[case] raw: &str,
    #[case] expected: Option<u32>,
) {
    let encoded = format!(r#"{{"model":"openai/gpt-realtime","num_retries":{raw}}}"#);
    let fields: JsonObject = serde_json::from_str(&encoded).unwrap();
    assert_eq!(Chosen::try_from(&fields).unwrap().num_retries, expected);
}

#[rstest]
#[case::negative("-1")]
#[case::malformed(r#""invalid""#)]
#[case::boolean("true")]
#[test]
fn invalid_retry_counts_name_the_deployment_field(#[case] raw: &str) {
    let encoded = format!(r#"{{"model":"openai/gpt-realtime","num_retries":{raw}}}"#);
    let fields: JsonObject = serde_json::from_str(&encoded).unwrap();
    let Err(error) = Chosen::try_from(&fields) else {
        panic!("invalid retry count was accepted");
    };
    assert!(
        GenericError::from(error)
            .to_string()
            .contains("num_retries")
    );
}

#[rstest]
#[case::non_map(r#""private-value""#)]
#[case::non_text(r#"{"Authorization":["private-value"]}"#)]
#[test]
fn malformed_deployment_headers_name_the_field_without_exposing_values(#[case] raw: &str) {
    let encoded = format!(r#"{{"model":"openai/gpt-realtime","extra_headers":{raw}}}"#);
    let fields: JsonObject = serde_json::from_str(&encoded).unwrap();
    let Err(error) = Chosen::try_from(&fields) else {
        panic!("malformed extra_headers were accepted");
    };
    let message = GenericError::from(error).to_string();
    assert!(message.contains("extra_headers"));
    assert!(!message.contains("private-value"));
    assert!(!message.contains("Authorization"));
}

#[rstest]
#[case::missing_model(r#"{"api_key":"private-value"}"#, "model")]
#[case::bad_timeout(r#"{"model":"voice","timeout":"private-value"}"#, "timeout")]
#[test]
fn realtime_deployment_errors_identify_the_invalid_field(#[case] raw: &str, #[case] field: &str) {
    let fields: JsonObject = serde_json::from_str(raw).unwrap();
    let Err(error) = Chosen::try_from(&fields) else {
        panic!("invalid deployment was accepted");
    };
    let message = GenericError::from(error).to_string();
    assert!(message.contains(field));
    assert!(!message.contains("private-value"));
}

#[rstest]
#[case::null("null", None)]
#[case::empty("{}", Some(BTreeMap::new()))]
#[test]
fn realtime_deployment_headers_keep_null_and_empty_distinct(
    #[case] raw: &str,
    #[case] expected: Option<BTreeMap<String, String>>,
) {
    let encoded = format!(r#"{{"model":"voice","extra_headers":{raw}}}"#);
    let fields: JsonObject = serde_json::from_str(&encoded).unwrap();
    let chosen = Chosen::try_from(&fields).unwrap();
    assert_eq!(chosen.extra_headers, expected);
}

#[tokio::test]
async fn explicit_credentials_dispatch_directly_without_a_router() {
    let server = state_for(&empty_config());
    let upstream = answering_upstream(r#"{"id":"transcribed"}"#);
    let params = format!(
        r#"{{"model":"openai/gpt-4o-transcribe","api_base":"http://{}","api_key":"direct-key","transcription_session":{{}}}}"#,
        upstream.address
    );
    let fields = serde_json::from_str(&params).unwrap();
    let route = Route::Transcription.call_type();
    let answer = realtime::send(&server, route, &fields, None).await.unwrap();
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, r#"{"id":"transcribed"}"#);
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/v1/realtime/transcription_sessions"));
    assert!(request.head.contains("Bearer direct-key"));
}

struct FirstRouter {
    handle: Arc<RouterHandle>,
    config: Config,
}

#[async_trait]
impl ModelReadThrough for FirstRouter {
    async fn attempt_model(&self, model: &str) -> bool {
        assert_eq!(model, "voice");
        self.handle
            .install_from_config(&self.config, false, RouterConstruction::default())
            .unwrap()
    }
}

#[tokio::test]
async fn first_router_from_read_through_serves_the_retry() {
    let upstream = answering_upstream(r#"{"value":"found"}"#);
    let mut server = state_for(&empty_config());
    let reader = FirstRouter {
        handle: Arc::clone(&server.shared.router),
        config: voice_config(upstream.address),
    };
    Arc::get_mut(&mut server)
        .unwrap()
        .model_read_through
        .read_through = Some(Arc::new(reader));
    assert!(server.shared.router.get().is_none());
    let fields = serde_json::from_str(r#"{"model":"voice","session":{}}"#).unwrap();
    let route = Route::ClientSecret.call_type();
    let answer = realtime::send(&server, route, &fields, None).await.unwrap();
    assert_eq!(answer.status, 200);
    assert!(server.shared.router.get().is_some());
    assert!(
        upstream
            .finish()
            .unwrap()
            .head
            .contains("Bearer configured-key")
    );
}

#[tokio::test]
async fn user_model_dispatches_with_environment_credentials() {
    let upstream = answering_upstream(r#"{"value":"direct"}"#);
    let config = empty_config();
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.cli.user_model = Some(String::from("openai/gpt-realtime"));
    shared.live_secrets.environment.lock().await.extend([
        ("OPENAI_API_KEY".to_owned(), "env-key".to_owned()),
        (
            "OPENAI_API_BASE".to_owned(),
            format!("http://{}", upstream.address),
        ),
    ]);
    let server = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    assert!(server.shared.router.get().is_none());
    let fields = serde_json::from_str(r#"{"model":"openai/gpt-realtime","session":{}}"#).unwrap();
    let route = Route::ClientSecret.call_type();
    let answer = realtime::send(&server, route, &fields, None).await.unwrap();
    assert_eq!(answer.status, 200);
    assert!(upstream.finish().unwrap().head.contains("Bearer env-key"));
}

#[tokio::test]
async fn named_credentials_are_loaded_after_startup_without_overriding_the_base() {
    let upstream = answering_upstream(r#"{"value":"temporary"}"#);
    let server = configured("127.0.0.1:1".parse().unwrap());
    let params = format!(
        r#"{{"model":"openai/gpt-realtime","api_base":"http://{}","litellm_credential_name":"session"}}"#,
        upstream.address
    );
    add_deployment(&server, serde_json::from_str(&params).unwrap());
    let item = serde_json::from_str(
        r#"{"credential_name":"session","credential_info":{},"credential_values":{"api_key":"late-key","api_base":"http://127.0.0.1:1"}}"#,
    ).unwrap();
    server.shared.credentials.upsert_credentials(vec![item]);
    let fields = serde_json::from_str(r#"{"model":"fresh","session":{}}"#).unwrap();
    let route = Route::ClientSecret.call_type();
    let answer = realtime::send(&server, route, &fields, None).await.unwrap();
    assert_eq!(answer.status, 200);
    assert!(upstream.finish().unwrap().head.contains("Bearer late-key"));
}

#[test]
fn unmatched_credentials_warn_without_exposing_or_changing_explicit_fields() {
    let server = state_for(&empty_config());
    let mut fields: JsonObject = serde_json::from_str(
        r#"{"litellm_credential_name":"missing-session","api_key":"explicit-key"}"#,
    )
    .unwrap();
    let original = fields.clone();
    let sink = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(Arc::new(sink.reopen().unwrap()))
        .finish();
    with_default(subscriber, || load_credentials(&server, &mut fields));
    assert_eq!(fields, original);
    let events = fs::read_to_string(sink.path()).unwrap();
    assert!(events.contains("WARN"));
    assert!(events.contains("missing-session"));
    assert!(!events.contains("explicit-key"));
}

#[tokio::test]
async fn rate_limited_attempt_cools_before_a_successful_retry() {
    let limited = serve(
        reply(
            "429 Too Many Requests",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"slow down"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let available = answering_upstream(r#"{"value":"ok"}"#);
    let source = retry_group(limited.address, available.address);
    let server = installed(&source);
    let fields = serde_json::from_str(r#"{"model":"voice","session":{}}"#).unwrap();
    let route = Route::ClientSecret.call_type();
    let answer = realtime::send(&server, route, &fields, None).await.unwrap();
    assert_eq!(answer.status, 200);
    assert!(limited.finish().unwrap().head.contains("Bearer first"));
    assert!(available.finish().unwrap().head.contains("Bearer second"));
    let runtime = server.token_limits.as_ref().unwrap();
    let ids = ["limited".to_owned(), "available".to_owned()];
    assert_eq!(
        runtime.cooldowns.local_cooling_ids(&ids).unwrap(),
        vec!["limited"]
    );
}

fn retry_group(limited: SocketAddr, available: SocketAddr) -> String {
    format!(
        "model_list:
  - model_name: voice
    model_info: {{id: limited}}
    litellm_params:
      model: openai/gpt-realtime
      api_key: first
      api_base: http://{}
      weight: 1
  - model_name: voice
    model_info: {{id: available}}
    litellm_params:
      model: openai/gpt-realtime
      api_key: second
      api_base: http://{}
router_settings:
  num_retries: 1
  retry_after: 0
  retry_policy: {{RateLimitErrorRetries: 0}}
  cooldown_time: 120
  allowed_fails: 0
",
        limited, available
    )
}

pub(crate) fn limited_attempts() -> (Arc<ServerState>, Serving<Vec<Request>>) {
    let limited = reply(
        "429 Too Many Requests",
        &[("content-type", "application/json"), ("Retry-After", "37")],
        r#"{"error":{"message":"slow down"}}"#,
    );
    let upstream = serve_each(vec![limited.clone(), limited]).unwrap();
    let source = retry_group(upstream.address, upstream.address);
    let state = state_for(&signed_config(&source));
    assert!(install_router(&state, false));
    (state, upstream)
}

pub(crate) fn assert_provider_cooldown(state: &ServerState) {
    let runtime = state.token_limits.as_ref().unwrap();
    let ids = [String::from("limited")];
    assert_eq!(runtime.cooldowns.local_cooling_ids(&ids).unwrap(), ids);
    let seconds = runtime.cooldowns.local_min_cooldown(&ids).unwrap();
    assert!((36.99_f64..37.01_f64).contains(&seconds), "{seconds}");
}

#[rstest]
#[case::secret("acreate_realtime_client_secret", r#""session":{}"#)]
#[case::transcription(
    "acreate_realtime_transcription_session",
    r#""transcription_session":{}"#
)]
#[case::webrtc(
    "arealtime_calls",
    r#""sdp_body":"dj0wDQo=","openai_ephemeral_key":"ephemeral""#
)]
#[tokio::test]
async fn named_credential_headers_keep_their_written_order(
    #[case] route: &'static str,
    #[case] payload: &str,
) {
    let upstream = answering_upstream("{}");
    let source = format!(
        "credential_list:
  - credential_name: tenant
    credential_info: {{}}
    credential_values:
      extra_headers: {{x-tenant: First, X-Tenant: Second}}
model_list:
  - model_name: voice
    litellm_params:
      model: openai/gpt-realtime
      api_key: configured-key
      api_base: http://{}
      litellm_credential_name: tenant
",
        upstream.address
    );
    let server = installed(&source);
    let fields = serde_json::from_str(&format!(r#"{{"model":"voice",{payload}}}"#)).unwrap();
    let answer = realtime::send(&server, route, &fields, None).await.unwrap();
    assert_eq!(answer.status, 200);
    let head = upstream.finish().unwrap().head;
    let tenants: Vec<_> = head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .filter_map(|(key, value)| key.eq_ignore_ascii_case("x-tenant").then_some(value))
        .collect();
    assert_eq!(tenants, ["First", "Second"]);
}

#[rstest]
#[case::written_first("tenant", &["b", "a", "c"])]
#[case::other_credential("other", &["a", "c", "b"])]
fn credential_headers_follow_the_written_order_then_the_rest(
    #[case] name: &str,
    #[case] expected: &[&str],
) {
    let source = "credential_list:
  - credential_name: tenant
    credential_info: {}
    credential_values:
      extra_headers: {b: two, a: one, gone: none}
";
    let server = state_for(&signed_config(source));
    let values = serde_json::from_str(
        r#"{"api_key":"key","extra_headers":{"a":"one","c":"three","b":"two"}}"#,
    )
    .unwrap();
    let ordered = declared_order(&server, name, values);
    let Some(Json::Object(headers)) = ordered.get("extra_headers") else {
        panic!("the credential keeps its extra_headers");
    };
    let keys: Vec<_> = headers.keys().map(String::as_str).collect();
    assert_eq!(keys, expected);
    assert_eq!(ordered.get("api_key"), Some(&Json::Text("key".to_owned())));
}
