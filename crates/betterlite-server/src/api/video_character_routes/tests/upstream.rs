#![cfg(test)]

use async_trait::async_trait;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use betterlite_core::dispatch::video_create_character::execute;
use betterlite_core::operation::video_create_character::{Routing, VideoCreateCharacterRequest};
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_video::{GenericDispatch, RouterVideo};
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use std::sync::Mutex;
use std::time::SystemTime;
use uuid::Uuid;

use super::{
    JsonValue, Object, character_fixture, character_model, check_upstream, mounted_character, sdk,
    send,
};
use crate::app::inference::user_router::video::video_ports;
use crate::app::inference::video_runtime::VideoRuntime;
use crate::app::pass_through::llm_pipeline::views::RouteViews;
use crate::routes::tests::empty_config;
use axum::http::StatusCode;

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
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::task::JoinSet;

use super::HERO;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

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
    use super::{CREATE, form, request};
    use crate::routes::tests::state_in;
    use axum::body::Body;
    use axum::http::Method;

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

#[rstest]
#[case::changed_base("https://old.example")]
#[case::removed_token("")]
#[tokio::test]
async fn changed_azure_destination(#[case] initial: &str) {
    use super::{GET, request};
    use axum::http::Method;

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
    let base = format!("http://{}", upstream.address);
    let original = if initial.is_empty() {
        base.as_str()
    } else {
        initial
    };
    let config = loader
        .load(&source.replace("https://old.example", original))
        .unwrap();
    let replacement = loader
        .load(
            &source
                .replace("https://old.example", &base)
                .replace(", azure_ad_token: stored", ""),
        )
        .unwrap();
    let server = state_for(&config);
    *server.shared.live_secrets.environment.try_lock().unwrap() = loader.lookup;
    let app = application(Arc::clone(&server));
    let current = server.shared.router.get().unwrap();
    *current.catalog.write().unwrap() = video_router(&replacement).catalog_snapshot();
    let _answer = send(app, request(Method::GET, GET), StatusCode::OK).await;
    let wire = finish(upstream).await.unwrap();
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer ambient")
    );
    assert!(!wire.head.contains("stored"));
}

struct SelectionFlag;

#[async_trait]
impl GenericDispatch for SelectionFlag {
    async fn dispatch(
        &self,
        kind: VideoCallKind,
        request: RequestMap,
        _scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError> {
        assert_eq!(kind, VideoCallKind::CreateCharacter);
        let selected = request.get("specific_deployment");
        Ok(GenericOutcome::Json(Json::Bool(
            selected == Some(&Json::Bool(true)),
        )))
    }
}

// Observe the argument where RouterVideo hands the production dispatch to generic selection.
pub(super) async fn specific_flag(runtime: &VideoRuntime, model: &str) -> bool {
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let mut fields = Object::new();
    fields.insert("model".to_owned(), JsonValue::from(model));
    let server = state_for(&empty_config());
    let request = VideoCreateCharacterRequest {
        args: VideoCallArgs {
            fields,
            uploads: Vec::new(),
            specific_deployment: false,
        },
        team_id: None,
        admin: true,
        user_model: None,
        direct: Arc::new(sdk::Calls {
            server: Arc::clone(&server),
            logging: Mutex::new(None),
        }),
        routing: Some(Routing {
            view: Arc::<RouteViews>::clone(&runtime.view),
            calls: Arc::new(RouterVideo::new(Arc::new(SelectionFlag))),
        }),
        users: video_ports(&server, &master_caller().principal.source_key.0.unwrap()),
    };
    let VideoReply::Json(JsonValue::Bool(flag)) = execute(request, &context).await.unwrap() else {
        panic!("character dispatch did not reach selection")
    };
    flag
}

fn sibling_routes(second_team: &str) -> (Router, Serving) {
    let (mut config, upstream) = character_fixture();
    let mut sibling = config.model_list.first().unwrap().clone();
    sibling.model_name = "m2".to_owned();
    sibling.model_info.id = Some("dep2".to_owned());
    config.model_list.push(sibling);
    let server = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let [first, second] = parts.entries.as_mut_slice() else {
        panic!("expected both internal groups")
    };
    first
        .litellm_params
        .insert("api_key".to_owned(), Json::Text("paused".to_owned()));
    first
        .model_info
        .insert("blocked".to_owned(), Json::Bool(true));
    for (row, team) in [(first, "owner"), (second, second_team)] {
        row.model_info
            .insert("team_id".to_owned(), Json::Text(team.to_owned()));
        row.model_info.insert(
            "team_public_model_name".to_owned(),
            Json::Text("public".to_owned()),
        );
    }
    let (app, _runtime) = mounted_character(server, parts);
    (app, upstream)
}

#[rstest]
#[case::owner(r#"{"team_id":"owner"}"#, "owner")]
#[case::admin(r#"{"user_role":"proxy_admin"}"#, "owner")]
#[case::scoped(r#"{"team_id":"other"}"#, "other")]
#[case::scoped_admin(r#"{"team_id":"other","user_role":"proxy_admin"}"#, "other")]
#[tokio::test]
async fn healthy_sibling(#[case] caller: &str, #[case] second_team: &str) {
    let (app, upstream) = sibling_routes(second_team);
    let mut call = character_model("public");
    call.extensions_mut()
        .insert(caller_through_key_stage(caller));
    let _response = send(app, call, StatusCode::OK).await;
    check_upstream(upstream, "POST /videos/characters", true).await;
}

#[tokio::test]
async fn ambiguous_public_name() {
    let (app, upstream) = sibling_routes("other");
    let mut call = character_model("public");
    call.extensions_mut()
        .insert(caller_through_key_stage(r#"{"user_role":"proxy_admin"}"#));
    let (_headers, body) = send(app, call, StatusCode::BAD_REQUEST).await;
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "invalid_request_error"
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(body.pointer("/error/code").unwrap(), "400");
    assert!(
        body.pointer("/error/message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("multiple teams")
    );
    assert!(matches!(
        finish(upstream).await,
        Err(FixtureError::NoRequest)
    ));
}
