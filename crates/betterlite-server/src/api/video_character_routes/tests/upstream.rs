#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::app::inference::video_runtime::tests::video_router;
use axum::Router;
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::task::JoinSet;

use super::HERO;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::router;
use crate::routes::tests::{empty_config, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

pub(super) struct Routes {
    pub(super) server: Arc<ServerState>,
    pub(super) standby: Option<Arc<ProxyRouter>>,
}

pub(super) fn for_test(parts: Option<RouterParts>) -> Routes {
    let standby = parts.map(|config| Arc::new(ProxyRouter::build(config).unwrap()));
    Routes {
        server: state_for(&empty_config()),
        standby,
    }
}

pub(super) fn gateway(status: &str, body: &str) -> (Router, Serving) {
    deployment_gateway(status, body, "openai/sora-2", "/v1")
}

pub(super) fn deployment_gateway(
    status: &str,
    body: &str,
    model: &str,
    suffix: &str,
) -> (Router, Serving) {
    configured_gateway(status, body, model, suffix, "api_key: sk-upstream")
}

pub(super) fn configured_gateway(
    status: &str,
    body: &str,
    model: &str,
    suffix: &str,
    credential: &str,
) -> (Router, Serving) {
    let upstream = serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-test, completion_model: m1}}
router_settings: {{num_retries: 0}}
model_list:
  - model_name: m1
    litellm_params: {{model: {model}, api_base: 'http://{}{suffix}', {credential}}}
    model_info: {{id: dep1}}",
        upstream.address
    );
    let mut lookup = BTreeMap::new();
    if credential == "api_key: null" {
        lookup.insert("AZURE_AD_TOKEN".to_owned(), "ambient".to_owned());
    }
    let loader = ConfigLoader { lookup };
    let config = loader.load(&source).unwrap();
    let server = state_for(&config);
    *server.shared.live_secrets.environment.try_lock().unwrap() = loader.lookup;
    (application(server), upstream)
}

pub(super) fn unresolved_gateway(model: &str) -> (Router, Serving) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], HERO),
        Duration::ZERO,
    )
    .unwrap();
    // Admission can identify a deployment by API base even when the generic call cannot infer its model.
    let source = format!(
        "general_settings: {{master_key: sk-test, completion_model: m1}}
router_settings: {{num_retries: 0}}
model_list:
  - model_name: m1
    litellm_params: {{model: {model}, api_base: 'https://api.groq.com/openai/v1', api_key: sk-upstream}}
    model_info: {{id: dep1}}"
    );
    let lookup = BTreeMap::<String, String>::new();
    let mut config = ConfigLoader { lookup }.load(&source).unwrap();
    let mut executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let deployment = executor.deployments.first_mut().unwrap();
    deployment
        .override_base(&format!("http://{}/v1", upstream.address))
        .unwrap();
    config
        .model_list
        .first_mut()
        .unwrap()
        .litellm_params
        .api_base = Some(deployment.api_base.clone());
    let model_cost = Arc::clone(&executor.model_cost);
    let runtime = shared(model_cost, executor.client.clone(), BTreeMap::new()).unwrap();
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(runtime));
    (application(Arc::new(state)), upstream)
}

pub(super) fn install(server: &ServerState) {
    assert!(server.shared.router.install(video_router(&server.config)));
}

fn application(server: Arc<ServerState>) -> Router {
    install(&server);
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_headers(BTreeMap::from([
        ("x-character-hook".to_owned(), "ran".to_owned()),
        ("content-length".to_owned(), "1".to_owned()),
    ]));
    install_hooks_service(&server.shared.proxy_logging, hooks);
    router(server, Router::new(), Router::new())
}

pub(super) async fn finish(server: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

#[tokio::test]
async fn direct_character_key() {
    use super::{CREATE, form, request, send};
    use crate::routes::tests::state_in;
    use axum::body::Body;
    use axum::http::{Method, StatusCode};

    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], HERO),
        Duration::ZERO,
    )
    .unwrap();
    let lookup = BTreeMap::from([
        (
            "HOSTED_VLLM_API_BASE".to_owned(),
            format!("http://{}", upstream.address),
        ),
        ("HOSTED_VLLM_API_KEY".to_owned(), "server-key".to_owned()),
    ]);
    let loader = ConfigLoader { lookup };
    let config = loader
        .load("general_settings: {master_key: sk-test}")
        .unwrap();
    let server = state_in(&config, loader.lookup);
    assert!(server.shared.router.get().is_none());
    let app = router(server, Router::new(), Router::new());
    let mut call = request(Method::POST, CREATE);
    call.headers_mut()
        .insert("custom-llm-provider", "hosted_vllm".parse().unwrap());
    *call.body_mut() = Body::from(form(&[("name", "hero"), ("api_key", "caller-key")], true));
    let _answer = send(app, call, StatusCode::OK).await;
    let wire = finish(upstream).await.unwrap();
    assert_eq!(wire.line, "POST /v1/videos/characters HTTP/1.1");
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer caller-key")
    );
    assert!(!wire.head.contains("server-key"));
}

#[tokio::test]
async fn changed_azure_destination() {
    use super::{GET, request, send};
    use axum::http::{Method, StatusCode};

    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], HERO),
        Duration::ZERO,
    )
    .unwrap();
    let source = "general_settings: {master_key: sk-test, completion_model: m1}
model_list:
  - model_name: m1
    litellm_params: {model: azure/sora-2, api_base: 'https://old.example', azure_ad_token: stored}
    model_info: {id: dep1}";
    let loader = ConfigLoader {
        lookup: BTreeMap::from([("AZURE_AD_TOKEN".to_owned(), "ambient".to_owned())]),
    };
    let mut config = loader.load(source).unwrap();
    let server = state_for(&config);
    *server.shared.live_secrets.environment.try_lock().unwrap() = loader.lookup;
    let app = application(Arc::clone(&server));
    let params = &mut config.model_list.first_mut().unwrap().litellm_params;
    params.api_base = Some(format!("http://{}", upstream.address));
    let current = server.shared.router.get().unwrap();
    *current.catalog.write().unwrap() = video_router(&config).catalog_snapshot();
    let _answer = send(app, request(Method::GET, GET), StatusCode::OK).await;
    let wire = finish(upstream).await.unwrap();
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer ambient")
    );
    assert!(!wire.head.contains("stored"));
}
