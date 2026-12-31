#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::{PassthroughCallArgs, PassthroughCallError};
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_core::dispatch::llm_passthrough::ports::PassthroughCallPort;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use rstest::rstest;
use tokio::task::spawn_blocking;

use super::CallerRouters;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::user_router::UserRouterSource;
use crate::auth_context::testing::master_caller;

const ANSWER: &str = r#"{"id":"user-answer","choices":[]}"#;
const USER_ROW: &str = r#"{"model_list":[{"model_name":"vllm-group","litellm_params":{"model":"hosted_vllm/user-model","api_key":"sk-user"}}]}"#;

fn upstream() -> Serving {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    serve(answer, Duration::ZERO).unwrap()
}

// config.yaml's vllm-group on the proxy's upstream, and the hosted vLLM base a row without one falls back to on the user's
fn source_for(proxy: SocketAddr, user: SocketAddr) -> CallerRouters {
    let config = format!(
        "model_list:\n  - model_name: vllm-group\n    litellm_params:\n      model: hosted_vllm/config-model\n      api_base: http://{proxy}/v1\n      api_key: sk-config\n"
    );
    let environment = BTreeMap::from([(
        "HOSTED_VLLM_API_BASE".to_owned(),
        format!("http://{user}/v1"),
    )]);
    let state = state_from(&config, &environment);
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    CallerRouters {
        source: Arc::new(UserRouterSource { state }),
        caller: Arc::new(master_caller().principal.source_key.0.unwrap()),
    }
}

async fn port_for(
    source: &CallerRouters,
    document: &str,
) -> Result<Arc<dyn PassthroughCallPort>, UserConfigRefusal> {
    let config: Json = serde_json::from_str(document).unwrap();
    UserRouterPorts::<dyn PassthroughCallPort>::for_config(source, config).await
}

fn args(model: &str) -> PassthroughCallArgs {
    let body = format!(r#"{{"model":"{model}","messages":[]}}"#);
    let mut extra = Object::new();
    extra.insert("stream".to_owned(), JsonValue::Bool(false));
    PassthroughCallArgs {
        method: "POST".to_owned(),
        endpoint: "chat/completions".to_owned(),
        model: model.to_owned(),
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
        request_query_params: None,
        request_headers: None,
        content: None,
        data: None,
        files: None,
        json: Some(serde_json::from_str(&body).unwrap()),
        params: None,
        cookies: None,
        client: None,
        extra,
    }
}

#[tokio::test]
async fn passthrough_port_reaches_the_users_row() {
    let user = upstream();
    let proxy = upstream();
    let source = source_for(proxy.address, user.address);
    let port = port_for(&source, USER_ROW).await.unwrap();
    let reply = port.call(args("vllm-group")).await.unwrap();
    assert_eq!(reply.status, 200);
    let sent = spawn_blocking(move || user.finish())
        .await
        .unwrap()
        .unwrap();
    assert!(
        sent.line.starts_with("POST /v1/chat/completions"),
        "{}",
        sent.line
    );
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer sk-user"), "{head}");
    assert!(sent.body.contains("user-model"), "{}", sent.body);
    assert!(matches!(
        spawn_blocking(move || proxy.finish()).await.unwrap(),
        Err(FixtureError::NoRequest)
    ));
}

#[tokio::test]
async fn passthrough_port_sends_an_unlisted_model_once() {
    let user = upstream();
    let proxy = upstream();
    let source = source_for(proxy.address, user.address);
    let port = port_for(&source, USER_ROW).await.unwrap();
    let answer = port.call(args("hosted_vllm/direct-model")).await;
    assert!(
        !matches!(answer, Err(PassthroughCallError::Routing { .. })),
        "the user router knows allm_passthrough_route"
    );
    assert_eq!(answer.unwrap().status, 200);
    let sent = spawn_blocking(move || user.finish())
        .await
        .unwrap()
        .unwrap();
    assert!(
        sent.line.starts_with("POST /v1/chat/completions"),
        "{}",
        sent.line
    );
    assert!(sent.body.contains("direct-model"), "{}", sent.body);
    assert!(matches!(
        spawn_blocking(move || proxy.finish()).await.unwrap(),
        Err(FixtureError::NoRequest)
    ));
}

#[rstest]
#[case::list("[]", "user_config")]
#[case::text(r#""model_list""#, "user_config")]
#[case::deployment_auth(
    r#"{"model_list":[{"model_name":"primary","litellm_params":{"model":"gigachat/GigaChat-2","gigachat_auth_url":"https://example.invalid"}}]}"#,
    "gigachat_auth_url"
)]
#[case::default_auth(
    r#"{"default_litellm_params":{"gigachat_auth_url":"https://example.invalid"}}"#,
    "gigachat_auth_url"
)]
#[case::fallback_auth(
    r#"{"fallbacks":[{"primary":[{"model":"backup","gigachat_auth_url":"https://example.invalid"}]}]}"#,
    "gigachat_auth_url"
)]
#[case::vertex_path(
    r#"{"default_litellm_params":{"vertex_ai_credentials":"account.json"}}"#,
    "vertex_ai_credentials"
)]
#[case::destination(
    r#"{"model_list":[{"model_name":"vllm-group","litellm_params":{"model":"hosted_vllm/user-model","api_base":"http://127.0.0.1:1/v1"}}]}"#,
    "api_base"
)]
#[tokio::test]
async fn passthrough_port_refuses_a_bad_config(#[case] document: &str, #[case] named: &str) {
    let user = upstream();
    let proxy = upstream();
    let source = source_for(proxy.address, user.address);
    let refusal = port_for(&source, document).await.err().unwrap();
    let UserConfigRefusal::Invalid { param, .. } = refusal else {
        panic!("a bad user_config is the caller's fault");
    };
    assert_eq!(param.as_deref(), Some(named));
    assert!(matches!(
        spawn_blocking(move || user.finish()).await.unwrap(),
        Err(FixtureError::NoRequest)
    ));
    assert!(matches!(
        spawn_blocking(move || proxy.finish()).await.unwrap(),
        Err(FixtureError::NoRequest)
    ));
}
