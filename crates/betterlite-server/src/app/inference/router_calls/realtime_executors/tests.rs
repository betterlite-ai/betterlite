#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve_each};
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use secrecy::SecretString;

use super::super::tests::{answering_upstream, failing_upstream, fallback_config, installed};
use crate::api::realtime_secret_routes::errors::Route;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::chat_target::tests::upsert;
use crate::app::inference::router_completion::tests::install_router;
use crate::app::inference::router_routing::realtime;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

pub(crate) fn configured(address: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        "model_list:
  - model_name: voice
    litellm_params:
      model: openai/gpt-4o-realtime-preview
      api_key: configured-key
      api_base: http://{address}
router_settings:
  retry_after: 0
  num_retries: 1
"
    );
    let mut config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    config.general_settings.cipher.signing_key =
        Some(SecretString::from("realtime-test".to_owned()));
    let state = state_for(&config);
    assert!(install_router(&state, false));
    router_calls(&state).unwrap();
    state
}

pub(crate) fn add_live(state: &ServerState, address: SocketAddr, model: &str) {
    let params =
        format!(r#"{{"model":"{model}","api_key":"live-key","api_base":"http://{address}"}}"#);
    upsert(
        &state.shared.router,
        DeploymentSpec {
            model_name: String::from("fresh"),
            litellm_params: serde_json::from_str(&params).unwrap(),
            model_info: serde_json::from_str(r#"{"id":"live-deployment"}"#).unwrap(),
            extra: JsonObject::new(),
        },
    );
}

pub(crate) fn retry_upstream(media: &str, body: &str) -> Serving<Vec<Request>> {
    serve_each(vec![
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"retry"}}"#,
        ),
        reply("200 OK", &[("content-type", media)], body),
    ])
    .unwrap()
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
