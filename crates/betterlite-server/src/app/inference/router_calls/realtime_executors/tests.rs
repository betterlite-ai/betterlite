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

use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::chat_target::tests::upsert;
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::state_for;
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
