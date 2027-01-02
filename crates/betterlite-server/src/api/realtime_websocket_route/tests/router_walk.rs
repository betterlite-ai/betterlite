use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use futures_util::FutureExt as _;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::super::attempt::tests::completed;
use super::{CloseCode, Gateway, KEY, LIMIT, refusal};
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::state_in;

const PATH: &str = "/v1/realtime?model=primary";

fn gateway_source(model: &str, retries: u32, via_bedrock: bool, address: SocketAddr) -> String {
    let params = if model.starts_with("bedrock/") {
        "aws_region_name: us-east-1".to_owned()
    } else {
        format!("api_base: http://{address}, api_key: sk-first")
    };
    let (targets, extra) = if via_bedrock {
        (
            "middle, backup",
            "
  - model_name: middle
    model_info: {id: middle-id}
    litellm_params: {model: bedrock/amazon.nova-sonic-v1:0, aws_region_name: us-east-1}",
        )
    } else {
        ("backup", "")
    };
    format!(
        "general_settings: {{master_key: sk-test}}
router_settings: {{num_retries: {retries}, fallbacks: [{{primary: [{targets}]}}]}}
model_list:
  - model_name: primary
    model_info: {{id: first}}
    litellm_params: {{model: {model}, {params}}}{extra}
  - model_name: backup
    litellm_params: {{model: openai/realtime-a, api_base: http://{address}, api_key: sk-provider}}"
    )
}

async fn gateway(model: &str, retries: u32, via_bedrock: bool) -> Gateway {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = provider.local_addr().unwrap();
    let source = gateway_source(model, retries, via_bedrock, address);
    let environment = BTreeMap::from([
        ("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned()),
        ("AWS_CONFIG_FILE".to_owned(), "/dev/null".to_owned()),
        (
            "AWS_SHARED_CREDENTIALS_FILE".to_owned(),
            "/dev/null".to_owned(),
        ),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let state = state_in(&config, environment);
    assert!(install_router(&state, false));
    Gateway::mounted(provider, state, None, None).await
}

#[tokio::test]
async fn walk_fallback_after_raise() {
    let gateway = gateway("anthropic/claude-3-haiku-20240307", 0, false).await;
    timeout(LIMIT, gateway.relay(PATH, &[KEY], None, "model=realtime-a"))
        .await
        .unwrap();
}

#[tokio::test]
async fn walk_status_cools() {
    let gateway = gateway("bedrock/amazon.nova-sonic-v1:0", 0, false).await;
    let state = Arc::clone(&gateway.state);
    timeout(LIMIT, gateway.relay(PATH, &[KEY], None, "model=realtime-a"))
        .await
        .unwrap();
    let runtime = state.token_limits.as_ref().unwrap();
    let ids = ["first".to_owned()];
    assert_eq!(runtime.cooldowns.local_cooling_ids(&ids).unwrap(), ids);
    assert_eq!(runtime.counters.failures_for_minute("first"), 1);
}

#[tokio::test]
async fn walk_fallback_target_cools() {
    let gateway = gateway("anthropic/claude-3-haiku-20240307", 0, true).await;
    let state = Arc::clone(&gateway.state);
    timeout(LIMIT, gateway.relay(PATH, &[KEY], None, "model=realtime-a"))
        .await
        .unwrap();
    let runtime = state.token_limits.as_ref().unwrap();
    let ids = ["first".to_owned(), "middle-id".to_owned()];
    let cooling = runtime.cooldowns.local_cooling_ids(&ids).unwrap();
    assert_eq!(cooling, ["middle-id".to_owned()]);
    assert_eq!(runtime.counters.failures_for_minute("middle-id"), 1);
}

#[tokio::test]
async fn walk_refusal_not_retried() {
    let gateway = gateway("openai/realtime-a", 2, false).await;
    refusal(&gateway, PATH, 429, CloseCode::Again).await;
    completed(&gateway.state, "openai/realtime-a", 1).await;
    assert!(gateway.provider.accept().now_or_never().is_none());
}

#[tokio::test]
async fn walk_deployment_retries() {
    let gateway = gateway(
        "anthropic/claude-3-haiku-20240307, num_retries: 0",
        2,
        false,
    )
    .await;
    let state = Arc::clone(&gateway.state);
    timeout(LIMIT, gateway.relay(PATH, &[KEY], None, "model=realtime-a"))
        .await
        .unwrap();
    let calls = state.shared.router_calls.get().unwrap();
    let counters = calls.completion.counters.lock().unwrap();
    assert_eq!(
        counters
            .get("anthropic/claude-3-haiku-20240307")
            .unwrap()
            .total,
        1
    );
    assert_eq!(counters.get("primary").unwrap().fail, 1);
    assert_eq!(counters.get("openai/realtime-a").unwrap().total, 1);
}
