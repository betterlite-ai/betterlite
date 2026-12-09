#![cfg(test)]

mod flow;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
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
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::{DecryptPolicy, FailureLog, FailureValue, StoredValue};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::cache_settings_read::route::stored_cipher;
use crate::routes::router as application_router;
use crate::routes::tests::{empty_config, state_for};

use super::client_secret;
use super::errors::{Raised, Route};
use super::grants::RouteGrants;
use super::hooks::{JsonObject, PassThroughHooks};
use super::response;
use super::state::RouteState;
use super::transcription;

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

// a deployment without an api_base keeps its empty string, which the route reads as unset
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

fn environment_config() -> Config {
    let mut lookup = BTreeMap::<String, String>::new();
    lookup.insert(String::from("OPENAI_API_KEY"), String::from("env-key"));
    lookup.insert(
        String::from("OPENAI_API_BASE"),
        String::from("http://openai.example"),
    );
    lookup.insert(
        String::from("AZURE_API_BASE"),
        String::from("http://azure.example"),
    );
    lookup.insert(
        String::from("AZURE_API_VERSION"),
        String::from("2024-10-01"),
    );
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

// B1012's authorization and B014's model pick over the configured groups
#[tokio::test]
async fn secret_authorized_models() {
    let server = state_for(&models());
    let auth = caller(r#"{"models":["gpt-realtime"]}"#);
    let rule = rule_with_key(r#"{"models":["gpt-realtime"]}"#);
    let grants = RouteGrants {
        rule: Some(&rule),
        token: None,
        max_recurse_depth: 5,
    };
    grants.authorize_model("gpt-realtime").await.unwrap();
    let denied = grants.authorize_model("speech-realtime").await.unwrap_err();
    assert_eq!(denied.error_type, "permission_error");
    assert_eq!(denied.param.as_deref(), Some("model"));
    assert_eq!(denied.message, "model is not allowed");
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
    assert_eq!(denied_by_trait.param.as_deref(), Some("model"));
    let unrouted = RouteGrants {
        rule: None,
        token: None,
        max_recurse_depth: 5,
    };
    unrouted.authorize_model("speech-realtime").await.unwrap();
    let route_state = RouteState::new(&server, Arc::new(PassThroughHooks));
    let chosen = super::call::choose(
        &route_state,
        "gpt-realtime",
        "acreate_realtime_client_secret",
    )
    .unwrap();
    assert_eq!(chosen.litellm_model, "openai/gpt-realtime");
    assert_eq!(chosen.api_base.as_deref(), Some("http://127.0.0.1:9"));
    assert_eq!(chosen.api_version.as_deref(), Some("right-version"));
    let unknown = super::call::choose(
        &route_state,
        "speech-realtime",
        "acreate_realtime_transcription_session",
    )
    .unwrap();
    assert_eq!(unknown.litellm_model, "openai/gpt-4o-transcribe");
    let plain_state = RouteState::new(
        &state_for(&config(NO_BASE_MODELS)),
        Arc::new(PassThroughHooks),
    );
    let plain =
        super::call::choose(&plain_state, "empty-base", "acreate_realtime_client_secret").unwrap();
    assert_eq!(plain.api_base, None);
    let Err(absent) = super::call::choose(
        &route_state,
        "no-such-model",
        "acreate_realtime_client_secret",
    ) else {
        panic!("a missing deployment is the route_request answer");
    };
    let Raised::Other { message, status } = absent else {
        panic!("a missing deployment is the route_request answer");
    };
    assert!(message.contains("Invalid model name passed in model=no-such-model"));
    assert_eq!(status, Some(400_u16));
}

// The client-secrets handler's data defaults and the sealed token payload of its 200 answer
#[tokio::test]
async fn client_secret_token_wrapping() {
    let server = state_for(&models());
    let route_state = RouteState::new(&server, Arc::new(PassThroughHooks));
    let auth = caller(r#"{"user_id":"u1","team_id":"t1"}"#);

    let root_model: RealtimeClientSecretRequest =
        serde_json::from_value(json!({"model": "gpt-realtime"})).unwrap();
    let prepared = PreparedSession {
        model: String::from("gpt-realtime"),
        session: None,
        session_type: RealtimeSessionType::Realtime,
    };
    let data = client_secret::data(&root_model, &prepared);
    assert_eq!(
        serde_json::to_value(Json::Object(data)).unwrap(),
        json!({"model":"gpt-realtime","session":{"type":"realtime","model":"gpt-realtime"}})
    );
    let bare: RealtimeClientSecretRequest = serde_json::from_str("{}").unwrap();
    let empty = client_secret::data(&bare, &prepared);
    assert!(!empty.contains_key("session"));
    let empty_model: RealtimeClientSecretRequest = serde_json::from_str(r#"{"model":""}"#).unwrap();
    let blank = client_secret::data(&empty_model, &prepared);
    assert!(!blank.contains_key("session"));
    let expiry: RealtimeClientSecretRequest =
        serde_json::from_str(r#"{"expires_after":{"anchor":null,"seconds":10}}"#).unwrap();
    let expiring = client_secret::data(&expiry, &prepared);
    assert_eq!(
        serde_json::to_value(Json::Object(expiring)).unwrap(),
        json!({"model":"gpt-realtime","expires_after":{"seconds":10}})
    );

    let answer = response::UpstreamAnswer {
        status: 200,
        body: serde_json::to_vec(&json!({
            "value": "eph_abc",
            "expires_at": 1234,
            "session": {"type":"realtime","client_secret":{"value":"eph_abc","expires_at":1234}}
        }))
        .unwrap(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (wrapped_status, wrapped_body) = read_json(response::answer(
        &route_state,
        &auth,
        answer,
        Route::ClientSecret,
    ))
    .await;
    assert_eq!(wrapped_status, StatusCode::OK);
    assert_eq!(number(at(&wrapped_body, &["expires_at"])), Some(1234));
    let wrapped_token = text(at(&wrapped_body, &["value"])).unwrap();
    assert_ne!(wrapped_token, "eph_abc");
    assert_eq!(
        text(at(&wrapped_body, &["session", "client_secret", "value"])),
        Some(wrapped_token)
    );
    let cipher = stored_cipher(route_state.server.config.general_settings.cipher.clone());
    let wrapped_payload = open_token(&cipher, wrapped_token);
    assert_eq!(
        text(at(&wrapped_payload, &["ephemeral_key"])),
        Some("eph_abc")
    );
    assert_eq!(
        text(at(&wrapped_payload, &["model_id"])),
        Some("gpt-realtime")
    );
    assert_eq!(text(at(&wrapped_payload, &["user_id"])), Some("u1"));
    assert_eq!(text(at(&wrapped_payload, &["team_id"])), Some("t1"));
    assert_eq!(number(at(&wrapped_payload, &["expires_at"])), Some(1234));
    assert_eq!(
        text(at(&wrapped_payload, &["session_type"])),
        Some("realtime")
    );

    let bool_expiry = response::UpstreamAnswer {
        status: 200,
        body: serde_json::to_vec(&json!({"value":"eph_b","expires_at":true})).unwrap(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (bool_status, bool_body) = read_json(response::answer(
        &route_state,
        &auth,
        bool_expiry,
        Route::ClientSecret,
    ))
    .await;
    assert_eq!(bool_status, StatusCode::OK);
    assert_eq!(number(at(&bool_body, &["expires_at"])), Some(1));
    let bool_payload = open_token(&cipher, text(at(&bool_body, &["value"])).unwrap());
    assert_eq!(at(&bool_payload, &["expires_at"]), &Json::Bool(true));

    let float_expiry = response::UpstreamAnswer {
        status: 200,
        body: serde_json::to_vec(&json!({"value":"eph_f","expires_at":2.0})).unwrap(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (float_status, float_body) = read_json(response::answer(
        &route_state,
        &auth,
        float_expiry,
        Route::ClientSecret,
    ))
    .await;
    assert_eq!(float_status, StatusCode::OK);
    assert_eq!(number(at(&float_body, &["expires_at"])), Some(2));
    let float_payload = open_token(&cipher, text(at(&float_body, &["value"])).unwrap());
    assert_eq!(at(&float_payload, &["expires_at"]), &Json::Null);

    let negative_expiry = response::UpstreamAnswer {
        status: 200,
        body: b"{\"value\":\"eph_n\",\"expires_at\":-5}".to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (negative_status, negative_body) = read_json(response::answer(
        &route_state,
        &auth,
        negative_expiry,
        Route::ClientSecret,
    ))
    .await;
    assert_eq!(negative_status, StatusCode::OK);
    assert_eq!(number(at(&negative_body, &["expires_at"])), Some(-5));
    let negative_payload = open_token(&cipher, text(at(&negative_body, &["value"])).unwrap());
    assert_eq!(number(at(&negative_payload, &["expires_at"])), Some(-5));

    let absent_value = response::UpstreamAnswer {
        status: 200,
        body: b"{\"expires_at\":\"77\"}".to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (absent_status, absent_body) = read_json(response::answer(
        &route_state,
        &auth,
        absent_value,
        Route::ClientSecret,
    ))
    .await;
    assert_eq!(absent_status, StatusCode::OK);
    assert_eq!(number(at(&absent_body, &["expires_at"])), Some(77));
    let absent_payload = open_token(&cipher, text(at(&absent_body, &["value"])).unwrap());
    assert_eq!(text(at(&absent_payload, &["ephemeral_key"])), Some(""));

    // LiteLLM seals whatever the provider gave under value, so a non-text key is kept in the payload
    let non_text = response::UpstreamAnswer {
        status: 200,
        body: serde_json::to_vec(&json!({"value": 5})).unwrap(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (non_text_status, non_text_body) = read_json(response::answer(
        &route_state,
        &auth,
        non_text,
        Route::ClientSecret,
    ))
    .await;
    assert_eq!(non_text_status, StatusCode::OK);
    let non_text_token = text(at(&non_text_body, &["value"])).unwrap();
    assert_ne!(non_text_token, "5");
    let non_text_payload = open_token(&cipher, non_text_token);
    assert_eq!(number(at(&non_text_payload, &["ephemeral_key"])), Some(5));
}

// The transcription data forwarding and the sealed token the provider answer is answered with
#[tokio::test]
async fn transcription_token_wrapping() {
    let server = state_for(&models());
    let route_state = RouteState::new(&server, Arc::new(PassThroughHooks));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let forwarded: JsonObject = serde_json::from_value(json!({
        "model": "speech-realtime",
        "input_audio_transcription": {"model":"gpt-4o-transcribe","language":"en"},
        "unknown_field": {"nested": true}
    }))
    .unwrap();
    let data = transcription::data(&forwarded, DEFAULT_TRANSCRIPTION_MODEL);
    assert_eq!(
        serde_json::to_value(Json::Object(data)).unwrap(),
        json!({
            "model": DEFAULT_TRANSCRIPTION_MODEL,
            "transcription_session": {
                "input_audio_transcription": {"model":"gpt-4o-transcribe","language":"en"},
                "unknown_field": {"nested": true}
            }
        })
    );
    let record: TranscriptionSessionRequest =
        serde_json::from_value(json!({"input_audio_transcription":{"model":"gpt-4o-transcribe"}}))
            .unwrap();
    assert_eq!(record.resolved_model(), Some("gpt-4o-transcribe"));
    let empty: TranscriptionSessionRequest = serde_json::from_str("{}").unwrap();
    assert_eq!(empty.resolved_model(), None);

    let answer = response::UpstreamAnswer {
        status: 200,
        body: serde_json::to_vec(&json!({
            "client_secret": {"value":"eph_tr","expires_at":99},
            "unknown": "kept"
        }))
        .unwrap(),
        model: String::from(DEFAULT_TRANSCRIPTION_MODEL),
        session_type: RealtimeSessionType::Transcription,
    };
    let (wrap_status, wrap_body) = read_json(response::answer(
        &route_state,
        &auth,
        answer,
        Route::Transcription,
    ))
    .await;
    assert_eq!(wrap_status, StatusCode::OK);
    assert_eq!(text(at(&wrap_body, &["unknown"])), Some("kept"));
    let wrap_token = text(at(&wrap_body, &["client_secret", "value"])).unwrap();
    let cipher = stored_cipher(route_state.server.config.general_settings.cipher.clone());
    let wrap_payload = open_token(&cipher, wrap_token);
    assert_eq!(text(at(&wrap_payload, &["ephemeral_key"])), Some("eph_tr"));
    assert_eq!(
        text(at(&wrap_payload, &["model_id"])),
        Some(DEFAULT_TRANSCRIPTION_MODEL)
    );
    assert_eq!(number(at(&wrap_payload, &["expires_at"])), Some(99));
    assert_eq!(
        text(at(&wrap_payload, &["session_type"])),
        Some("transcription")
    );
    assert_eq!(text(at(&wrap_payload, &["user_id"])), Some("u1"));
    assert_eq!(text(at(&wrap_payload, &["team_id"])), Some(""));

    let secretless = response::UpstreamAnswer {
        status: 200,
        body: b"{\"client_secret\":null}".to_vec(),
        model: String::from(DEFAULT_TRANSCRIPTION_MODEL),
        session_type: RealtimeSessionType::Transcription,
    };
    let (secretless_status, secretless_body) = read_json(response::answer(
        &route_state,
        &auth,
        secretless,
        Route::Transcription,
    ))
    .await;
    assert_eq!(secretless_status, StatusCode::OK);
    assert_eq!(at(&secretless_body, &["client_secret"]), &Json::Null);
}

// The configured globals, the environment bases and keys, and the empty values left unset
#[tokio::test]
async fn http_settings_keep_only_non_empty_values() {
    let server = state_for(&environment_config());
    let route_state = RouteState::new(&server, Arc::new(PassThroughHooks));
    let http = &route_state.http;
    assert_eq!(http.api_base.as_deref(), Some("http://global.example"));
    let configured_key = http.api_key.as_ref().unwrap();
    assert_eq!(configured_key.expose_secret(), "configured-key");
    assert!(http.openai_key.is_none());
    assert_eq!(
        http.openai_api_base.as_deref(),
        Some("http://openai.example")
    );
    let environment_key = http.openai_api_key.as_ref().unwrap();
    assert_eq!(environment_key.expose_secret(), "env-key");
    assert_eq!(http.azure_api_base.as_deref(), Some("http://azure.example"));
    assert_eq!(http.azure_api_version.as_deref(), Some("2024-10-01"));
    assert!(http.azure_api_key.is_none());
    let bare = RouteState::new(&state_for(&empty_config()), Arc::new(PassThroughHooks));
    assert!(bare.http.api_base.is_none());
    assert!(bare.http.api_key.is_none());
    assert!(bare.http.openai_api_base.is_none());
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
    let application = application_router(
        Arc::clone(&server),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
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
