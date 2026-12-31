#![cfg(test)]

mod flow;
mod live_secrets;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_model_patterns::denial::model_denied_client_message;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::realtime_contracts::records::{
    RealtimeClientSecretRequest, TranscriptionSessionRequest,
};
use betterlite_core::api::realtime_ephemeral_ids::prepare::{
    PreparedSession, SessionGrantRequest, SessionModelGrant,
};
use betterlite_core::api::realtime_ephemeral_ids::session::{
    DEFAULT_TRANSCRIPTION_MODEL, RealtimeSessionType,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::Selection;
use betterlite_secrets::secret_codec::{DecryptPolicy, FailureLog, FailureValue, StoredValue};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use crate::app::inference::router_calls::realtime_executors::tests::{
    add_live, assert_header_order, assert_provider_cooldown, configured, header_deployment,
    limited_attempts, retry_upstream,
};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::auth::auth_identity::AuthContext;
use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::cache_settings_read::route::stored_cipher;
use crate::routes::tests::router as application_router;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

use super::call::Chosen;
use super::client_secret;
use super::errors::{Raised, Route};
use super::grants::RouteGrants;
use super::hooks::{JsonObject, PassThroughHooks};
use super::response;
use super::state::RouteState;
use super::transcription;
use super::{CLIENT_SECRETS_PATH, TRANSCRIPTION_SESSIONS_PATH};

const OPEN: DecryptPolicy = DecryptPolicy {
    log: FailureLog::Debug,
    value: FailureValue::Original,
};

const MODELS: &str = "model_list:
  - model_name: legacy-realtime
    litellm_params:
      model: openai/gpt-realtime
      api_key: upstream-key
      api_base: http://127.0.0.1:8
      api_version: legacy-version
  - model_name: gpt-realtime
    litellm_params:
      model: openai/gpt-realtime
      api_key: upstream-key
      api_base: http://127.0.0.1:9
      api_version: right-version
  - model_name: speech-realtime
    litellm_params:
      model: openai/gpt-4o-transcribe
      api_key: upstream-key
      api_base: http://127.0.0.1:9
      api_version: right-version
";

// a deployment with an empty api_base takes the provider default instead of an empty string
const NO_BASE_MODELS: &str = "model_list:
  - model_name: empty-base
    litellm_params:
      model: openai/gpt-realtime
      api_key: upstream-key
      api_base: ''
";

fn config(source: &str) -> Config {
    let mut config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    config.general_settings.cipher.signing_key =
        Some(SecretString::from("b1126-test-key".to_owned()));
    config
}

fn models() -> Config {
    config(MODELS)
}

fn globals_config() -> Config {
    let lookup = BTreeMap::<String, String>::new();
    let mut config = ConfigLoader { lookup }
        .load(
            "litellm_settings:
  api_base: http://global.example
  api_key: configured-key
  openai_key: ''
",
        )
        .unwrap();
    config.general_settings.cipher.signing_key =
        Some(SecretString::from("b1126-test-key".to_owned()));
    config
}

fn caller(fields: &str) -> AuthContext {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap();
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .unwrap();
    principal.source_key = SourceKey(Some(key));
    AuthContext { principal }
}

fn rule_with_key(fields: &str) -> EntityModelRule {
    let context = caller(fields);
    EntityModelRule {
        key: context.principal.source_key.0,
        user: None,
        org: None,
        model: RequestedModels::One(String::from("hinted")),
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        teams: None,
        projects: None,
        member_checks: Arc::new(TeamBudgetRule::default()),
        now: || 0.0_f64,
    }
}

async fn read(response: Response) -> (StatusCode, Vec<u8>) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec())
}

async fn read_json(response: Response) -> (StatusCode, Json) {
    let (status, bytes) = read(response).await;
    (status, serde_json::from_slice::<Json>(&bytes).unwrap())
}

fn at<'value>(root: &'value Json, path: &[&str]) -> &'value Json {
    let mut current = root;
    for key in path {
        let Json::Object(fields) = current else {
            panic!("{key} sits under a non-object");
        };
        current = fields.get(*key).unwrap_or(&Json::Null);
    }
    current
}

fn text(value: &Json) -> Option<&str> {
    match value {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn number(value: &Json) -> Option<i64> {
    match value {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn open_token(cipher: &DbCipher, token: &str) -> Json {
    let stored = StoredValue::<()>::Text(SecretString::from(token.to_owned()));
    let opened = cipher
        .decrypt_value(stored, "value", OPEN)
        .expect("the sealed token opens");
    let StoredValue::Text(plain) = opened else {
        panic!("a sealed token opens as text");
    };
    serde_json::from_str(plain.expose_secret()).unwrap()
}

fn upstream_answer(
    body: &'static [u8],
    model: &str,
    session_type: RealtimeSessionType,
) -> response::UpstreamAnswer {
    response::UpstreamAnswer {
        status: 200,
        body: body.to_vec(),
        model: model.to_owned(),
        session_type,
    }
}

async fn wrapped_answer(
    state: &RouteState,
    auth: &AuthContext,
    answer: response::UpstreamAnswer,
    route: Route,
) -> Json {
    let (status, body) = read_json(response::answer(state, auth, answer, route)).await;
    assert_eq!(status, StatusCode::OK);
    body
}

// B1012's authorization over the key's allowlist, through both entry points
#[tokio::test]
async fn secret_authorized_models() {
    let auth = caller(r#"{"models":["gpt-realtime"]}"#);
    let rule = rule_with_key(r#"{"models":["gpt-realtime"]}"#);
    let grants = RouteGrants {
        rule: Some(&rule),
        token: None,
        max_recurse_depth: 5,
    };
    grants.authorize_model("gpt-realtime").await.unwrap();
    let denied = grants.authorize_model("speech-realtime").await.unwrap_err();
    assert_eq!(denied.error_type, "key_model_access_denied");
    assert_eq!(denied.param.as_deref(), Some("model"));
    assert_eq!(denied.code, "403");
    assert_eq!(
        denied.message,
        model_denied_client_message("speech-realtime")
    );
    let grant_request = SessionGrantRequest {
        model: "speech-realtime",
        llm_model_list: None,
        principal: &auth.principal,
        router: None::<&()>,
    };
    let denied_by_trait =
        <RouteGrants<'_> as SessionModelGrant<()>>::authorize(&grants, &grant_request)
            .await
            .unwrap_err();
    assert_eq!(denied_by_trait.code, "403");
    let unrouted = RouteGrants {
        rule: None,
        token: None,
        max_recurse_depth: 5,
    };
    unrouted.authorize_model("speech-realtime").await.unwrap();
}

#[rstest]
#[case::realtime(
    MODELS,
    "gpt-realtime",
    "openai/gpt-realtime",
    Some("http://127.0.0.1:9"),
    Some("right-version")
)]
#[case::transcription(
    MODELS,
    "speech-realtime",
    "openai/gpt-4o-transcribe",
    Some("http://127.0.0.1:9"),
    Some("right-version")
)]
#[case::default_base(NO_BASE_MODELS, "empty-base", "openai/gpt-realtime", None, None)]
#[tokio::test]
async fn routing_picks_the_configured_deployment(
    #[case] source: &str,
    #[case] model: &str,
    #[case] expected_model: &str,
    #[case] base: Option<&str>,
    #[case] version: Option<&str>,
) {
    let server = state_for(&config(source));
    assert!(install_router(&server, false));
    let calls = router_calls(&server).unwrap();
    let row = calls
        .completion
        .parts
        .routing
        .select(&Selection(
            model,
            &Json::Null,
            None,
            &RequestMap::new(),
            None,
            None,
        ))
        .await
        .unwrap();
    let chosen = Chosen::try_from(&row.litellm_params).unwrap();
    assert_eq!(chosen.litellm_model, expected_model);
    assert_eq!(chosen.api_base.as_deref(), base);
    assert_eq!(chosen.api_version.as_deref(), version);
}

#[rstest]
#[case::client_secret(CLIENT_SECRETS_PATH)]
#[case::transcription(TRANSCRIPTION_SESSIONS_PATH)]
#[tokio::test]
async fn router_rejects_unknown_session_model(#[case] path: &str) {
    let server = state_for(&models());
    assert!(install_router(&server, false));
    let (status, body) = request_session(&server, path, "no-such-model").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        text(at(&body, &["error", "message"]))
            .unwrap()
            .contains("Invalid model name passed in model=no-such-model")
    );
}

async fn request_session(server: &Arc<ServerState>, path: &str, model: &str) -> (StatusCode, Json) {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .extension(Arc::clone(server))
        .extension(caller(r#"{"user_id":"caller"}"#))
        .body(Body::from(format!(r#"{{"model":"{model}"}}"#)))
        .unwrap();
    let response = super::mount_with_hooks(server, Arc::new(PassThroughHooks))
        .oneshot(request)
        .await
        .unwrap();
    if response.status().is_client_error() {
        assert!(!response.headers().contains_key("x-litellm-version"));
        assert!(!response.headers().contains_key("x-litellm-response-cost"));
        assert!(!response.headers().contains_key("x-litellm-model-id"));
    }
    read_json(response).await
}

const SECRET_REPLY: &str = r#"{"value":"temporary","expires_at":1234}"#;

#[rstest]
#[case::secret(CLIENT_SECRETS_PATH, SECRET_REPLY)]
#[case::transcription(TRANSCRIPTION_SESSIONS_PATH, r#"{"id":"transcribed"}"#)]
#[tokio::test]
async fn router_session_preserves_case_variant_headers(#[case] path: &str, #[case] body: &str) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let server = configured("127.0.0.1:1".parse().unwrap());
    let media = "application/custom+json";
    header_deployment(&server, upstream.address, media);
    let (status, _) = request_session(&server, path, "fresh").await;
    assert_eq!(status, StatusCode::OK);
    assert_header_order(&upstream.finish().unwrap(), media);
}

#[rstest]
#[case::secret(CLIENT_SECRETS_PATH)]
#[case::transcription(TRANSCRIPTION_SESSIONS_PATH)]
#[tokio::test]
async fn router_exhausted_session_429_uses_the_provider_cooldown(#[case] path: &str) {
    let (server, upstream) = limited_attempts();
    let (status, body) = request_session(&server, path, "voice").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        text(at(&body, &["error", "type"])),
        Some("rate_limit_error")
    );
    let requests = upstream.finish().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.first().unwrap().head.contains("Bearer first"));
    assert!(requests.last().unwrap().head.contains("Bearer second"));
    assert_provider_cooldown(&server);
}

#[tokio::test]
async fn router_retries_client_secret() {
    let upstream = retry_upstream("application/json", SECRET_REPLY);
    let server = configured(upstream.address);
    let (status, body) = request_session(&server, CLIENT_SECRETS_PATH, "voice").await;
    assert_eq!(status, StatusCode::OK);
    let cipher = stored_cipher(server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, text(at(&body, &["value"])).unwrap());
    assert_eq!(text(at(&payload, &["model_id"])), Some("voice"));
    assert_eq!(text(at(&payload, &["ephemeral_key"])), Some("temporary"));
    let requests = upstream.finish().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request.head.contains("Bearer configured-key")
                && request.head.to_lowercase().contains("x-tenant: voice")
                && request.body.contains("gpt-4o-realtime-preview"))
    );
}

#[tokio::test]
async fn router_client_secret_uses_live_credentials() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            SECRET_REPLY,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let server = configured("127.0.0.1:1".parse().unwrap());
    add_live(&server, upstream.address, "openai/gpt-realtime");
    let (status, body) = request_session(&server, CLIENT_SECRETS_PATH, "fresh").await;
    assert_eq!(status, StatusCode::OK);
    let cipher = stored_cipher(server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, text(at(&body, &["value"])).unwrap());
    assert_eq!(text(at(&payload, &["model_id"])), Some("fresh"));
    let request = upstream.finish().unwrap();
    assert!(request.head.contains("Bearer live-key"));
    assert!(request.line.contains("/v1/realtime/client_secrets"));
    assert!(request.body.contains("gpt-realtime"));
}

// The client-secrets handler's data defaults: no session without a root model, null expiry fields dropped
#[test]
fn client_secret_data_defaults() {
    let prepared = PreparedSession {
        model: String::from("gpt-realtime"),
        session: None,
        session_type: RealtimeSessionType::Realtime,
    };
    let root: RealtimeClientSecretRequest =
        serde_json::from_str(r#"{"model":"gpt-realtime"}"#).unwrap();
    assert_eq!(
        Json::Object(client_secret::data(&root, &prepared)),
        serde_json::from_str::<Json>(
            r#"{"model":"gpt-realtime","session":{"type":"realtime","model":"gpt-realtime"}}"#
        )
        .unwrap()
    );
    let bare: RealtimeClientSecretRequest = serde_json::from_str("{}").unwrap();
    assert!(!client_secret::data(&bare, &prepared).contains_key("session"));
    let blank: RealtimeClientSecretRequest = serde_json::from_str(r#"{"model":""}"#).unwrap();
    assert!(!client_secret::data(&blank, &prepared).contains_key("session"));
    let expiry: RealtimeClientSecretRequest =
        serde_json::from_str(r#"{"expires_after":{"anchor":null,"seconds":10}}"#).unwrap();
    assert_eq!(
        Json::Object(client_secret::data(&expiry, &prepared)),
        serde_json::from_str::<Json>(r#"{"model":"gpt-realtime","expires_after":{"seconds":10}}"#)
            .unwrap()
    );
}

// The client-secrets 200 answer seals the provider value with the routing payload
#[tokio::test]
async fn client_secret_token_wrapping() {
    let state = RouteState::new(&state_for(&models()), Arc::new(PassThroughHooks));
    let auth = caller(r#"{"user_id":"u1","team_id":"t1"}"#);
    let wrapped = wrapped_answer(
        &state,
        &auth,
        upstream_answer(
            br#"{"value":"eph_abc","expires_at":1234,"session":{"type":"realtime","client_secret":{"value":"eph_abc","expires_at":1234}}}"#,
            "gpt-realtime",
            RealtimeSessionType::Realtime,
        ),
        Route::ClientSecret,
    )
    .await;
    assert_eq!(number(at(&wrapped, &["expires_at"])), Some(1234));
    let wrapped_token = text(at(&wrapped, &["value"])).unwrap();
    assert_ne!(wrapped_token, "eph_abc");
    assert_eq!(
        text(at(&wrapped, &["session", "client_secret", "value"])),
        Some(wrapped_token)
    );
    let cipher = stored_cipher(state.server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, wrapped_token);
    assert_eq!(text(at(&payload, &["ephemeral_key"])), Some("eph_abc"));
    assert_eq!(text(at(&payload, &["model_id"])), Some("gpt-realtime"));
    assert_eq!(text(at(&payload, &["user_id"])), Some("u1"));
    assert_eq!(text(at(&payload, &["team_id"])), Some("t1"));
    assert_eq!(number(at(&payload, &["expires_at"])), Some(1234));
    assert_eq!(text(at(&payload, &["session_type"])), Some("realtime"));
}

// A bool or integral float public expiry is coerced, while the payload keeps the source value
#[tokio::test]
async fn client_secret_expiry_coercion() {
    let state = RouteState::new(&state_for(&models()), Arc::new(PassThroughHooks));
    let auth = caller("{}");
    let cipher = stored_cipher(state.server.config.general_settings.cipher.clone());
    let boolean = wrapped_answer(
        &state,
        &auth,
        upstream_answer(
            br#"{"value":"eph_b","expires_at":true}"#,
            "gpt-realtime",
            RealtimeSessionType::Realtime,
        ),
        Route::ClientSecret,
    )
    .await;
    assert_eq!(number(at(&boolean, &["expires_at"])), Some(1));
    let bool_payload = open_token(&cipher, text(at(&boolean, &["value"])).unwrap());
    assert_eq!(at(&bool_payload, &["expires_at"]), &Json::Bool(true));
    let float = wrapped_answer(
        &state,
        &auth,
        upstream_answer(
            br#"{"value":"eph_f","expires_at":2.0}"#,
            "gpt-realtime",
            RealtimeSessionType::Realtime,
        ),
        Route::ClientSecret,
    )
    .await;
    assert_eq!(number(at(&float, &["expires_at"])), Some(2));
    let float_payload = open_token(&cipher, text(at(&float, &["value"])).unwrap());
    assert_eq!(at(&float_payload, &["expires_at"]), &Json::Null);
}

// A negative integer expiry passes through the payload, and a numeric string only coerces publicly
#[tokio::test]
async fn client_secret_integer_expiry_forms() {
    let state = RouteState::new(&state_for(&models()), Arc::new(PassThroughHooks));
    let auth = caller("{}");
    let cipher = stored_cipher(state.server.config.general_settings.cipher.clone());
    let negative = wrapped_answer(
        &state,
        &auth,
        upstream_answer(
            br#"{"value":"eph_n","expires_at":-5}"#,
            "gpt-realtime",
            RealtimeSessionType::Realtime,
        ),
        Route::ClientSecret,
    )
    .await;
    assert_eq!(number(at(&negative, &["expires_at"])), Some(-5));
    let negative_payload = open_token(&cipher, text(at(&negative, &["value"])).unwrap());
    assert_eq!(number(at(&negative_payload, &["expires_at"])), Some(-5));
    let absent = wrapped_answer(
        &state,
        &auth,
        upstream_answer(
            br#"{"expires_at":"77"}"#,
            "gpt-realtime",
            RealtimeSessionType::Realtime,
        ),
        Route::ClientSecret,
    )
    .await;
    assert_eq!(number(at(&absent, &["expires_at"])), Some(77));
    let absent_payload = open_token(&cipher, text(at(&absent, &["value"])).unwrap());
    assert_eq!(text(at(&absent_payload, &["ephemeral_key"])), Some(""));
}

// LiteLLM seals whatever the provider gave under value, so a non-text key is kept in the payload
#[tokio::test]
async fn client_secret_non_text_value_is_sealed() {
    let state = RouteState::new(&state_for(&models()), Arc::new(PassThroughHooks));
    let auth = caller("{}");
    let wrapped = wrapped_answer(
        &state,
        &auth,
        upstream_answer(
            br#"{"value":5}"#,
            "gpt-realtime",
            RealtimeSessionType::Realtime,
        ),
        Route::ClientSecret,
    )
    .await;
    let wrapped_token = text(at(&wrapped, &["value"])).unwrap();
    assert_ne!(wrapped_token, "5");
    let cipher = stored_cipher(state.server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, wrapped_token);
    assert_eq!(number(at(&payload, &["ephemeral_key"])), Some(5));
}

// The transcription handler forwards the body minus its root model, keeping unknown fields
#[test]
fn transcription_data_forwarding() {
    let forwarded: JsonObject = serde_json::from_str(
        r#"{"model":"speech-realtime","input_audio_transcription":{"model":"gpt-4o-transcribe","language":"en"},"unknown_field":{"nested":true}}"#,
    )
    .unwrap();
    let data = transcription::data(&forwarded, DEFAULT_TRANSCRIPTION_MODEL);
    assert_eq!(
        Json::Object(data),
        serde_json::from_str::<Json>(&format!(
            "{{\"model\":\"{DEFAULT_TRANSCRIPTION_MODEL}\",\"transcription_session\":{{\"input_audio_transcription\":{{\"model\":\"gpt-4o-transcribe\",\"language\":\"en\"}},\"unknown_field\":{{\"nested\":true}}}}}}"
        ))
        .unwrap()
    );
    let record: TranscriptionSessionRequest =
        serde_json::from_str(r#"{"input_audio_transcription":{"model":"gpt-4o-transcribe"}}"#)
            .unwrap();
    assert_eq!(record.resolved_model(), Some("gpt-4o-transcribe"));
    let empty: TranscriptionSessionRequest = serde_json::from_str("{}").unwrap();
    assert_eq!(empty.resolved_model(), None);
}

// The transcription 200 answer seals an object client_secret that has a value and keeps extras
#[tokio::test]
async fn transcription_token_wrapping() {
    let state = RouteState::new(&state_for(&models()), Arc::new(PassThroughHooks));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let wrapped = wrapped_answer(
        &state,
        &auth,
        upstream_answer(
            br#"{"client_secret":{"value":"eph_tr","expires_at":99},"unknown":"kept"}"#,
            DEFAULT_TRANSCRIPTION_MODEL,
            RealtimeSessionType::Transcription,
        ),
        Route::Transcription,
    )
    .await;
    assert_eq!(text(at(&wrapped, &["unknown"])), Some("kept"));
    let cipher = stored_cipher(state.server.config.general_settings.cipher.clone());
    let payload = open_token(
        &cipher,
        text(at(&wrapped, &["client_secret", "value"])).unwrap(),
    );
    assert_eq!(text(at(&payload, &["ephemeral_key"])), Some("eph_tr"));
    assert_eq!(
        text(at(&payload, &["model_id"])),
        Some(DEFAULT_TRANSCRIPTION_MODEL)
    );
    assert_eq!(number(at(&payload, &["expires_at"])), Some(99));
    assert_eq!(text(at(&payload, &["session_type"])), Some("transcription"));
    assert_eq!(text(at(&payload, &["user_id"])), Some("u1"));
    assert_eq!(text(at(&payload, &["team_id"])), Some(""));
    let secretless = wrapped_answer(
        &state,
        &auth,
        upstream_answer(
            b"{\"client_secret\":null}",
            DEFAULT_TRANSCRIPTION_MODEL,
            RealtimeSessionType::Transcription,
        ),
        Route::Transcription,
    )
    .await;
    assert_eq!(at(&secretless, &["client_secret"]), &Json::Null);
}

// The configured globals and the empty values left unset; the provider names are read per call
#[tokio::test]
async fn http_settings_keep_only_non_empty_values() {
    let server = state_for(&globals_config());
    let route_state = RouteState::new(&server, Arc::new(PassThroughHooks));
    let http = &route_state.http;
    assert_eq!(http.api_base.as_deref(), Some("http://global.example"));
    let configured_key = http.api_key.as_ref().unwrap();
    assert_eq!(configured_key.expose_secret(), "configured-key");
    assert!(http.openai_key.is_none());
    let bare = RouteState::new(&state_for(&empty_config()), Arc::new(PassThroughHooks));
    assert!(bare.http.api_base.is_none());
    assert!(bare.http.api_key.is_none());
}

// The application's router mounts every alias through its routes module
#[rstest]
#[case::v1_client_secrets("/v1/realtime/client_secrets")]
#[case::alias_client_secrets("/realtime/client_secrets")]
#[case::openai_client_secrets("/openai/v1/realtime/client_secrets")]
#[case::v1_transcription_sessions("/v1/realtime/transcription_sessions")]
#[case::alias_transcription_sessions("/realtime/transcription_sessions")]
#[case::openai_transcription_sessions("/openai/v1/realtime/transcription_sessions")]
#[tokio::test]
async fn secret_paths_are_mounted_in_the_application(#[case] path: &str) {
    let server = state_for(&empty_config());
    let application = application_router(Arc::clone(&server), Router::new(), Router::new());
    let response = application
        .oneshot(Request::post(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND, "{path}");
}

// The router routes by the non-empty text model B1103 leaves in the data
#[test]
fn routing_model_needs_non_empty_text() {
    let mut data = JsonObject::new();
    assert!(matches!(
        super::wire::routing_model(&data),
        Err(Raised::Other { .. })
    ));
    data.insert(String::from("model"), Json::Null);
    assert!(matches!(
        super::wire::routing_model(&data),
        Err(Raised::Other { .. })
    ));
    data.insert(String::from("model"), Json::Text(String::new()));
    assert!(matches!(
        super::wire::routing_model(&data),
        Err(Raised::Other { .. })
    ));
    data.insert(
        String::from("model"),
        Json::Text(String::from("gpt-realtime")),
    );
    assert_eq!(super::wire::routing_model(&data).unwrap(), "gpt-realtime");
}

// B1004's decode limit is the 16 MiB the realtime contract check reads with
#[test]
fn decode_limits_match_the_contract() {
    assert_eq!(super::wire::DECODE_LIMITS.max_bytes, 16 * 1024 * 1024);
}
