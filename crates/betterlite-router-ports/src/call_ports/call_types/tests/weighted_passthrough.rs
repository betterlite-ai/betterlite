#![cfg(test)]

use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_types::ports::Executor;
use betterlite_sdk::router_generic::RouterGeneric;

use super::{RetryTool, services};
use crate::completion_ports::tests::applied::install_applied;
use crate::completion_ports::tests::support::{entry, parts, text};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

#[tokio::test]
async fn applied_flags_weighted_passthrough_consumes_exclusions() {
    let mut blocked = entry("chat", "dep-b", "openai/gpt-4o-mini");
    blocked
        .model_info
        .insert("blocked".to_owned(), Json::Bool(true));
    let entries = vec![entry("chat", "dep-a", "openai/gpt-4o"), blocked];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    install_applied(
        &router,
        &[("enable_weighted_failover", "true"), ("num_retries", "0")],
    );
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let generic = RouterGeneric::new(services(router, &source), Vec::new()).unwrap();
    let recorder = Arc::new(RetryTool::default());
    let executor: Executor = Arc::<RetryTool>::clone(&recorder);
    let request = GenericRequest {
        call_type: String::from("acreate_container"),
        args: RequestMap::from([
            (String::from("model"), text("chat")),
            (
                String::from("passthrough_on_no_deployment"),
                Json::Bool(true),
            ),
        ]),
        logging: None,
        caller: None,
    };
    generic
        .generic_call_with_fallbacks(executor, None, request)
        .await
        .unwrap();
    let calls = recorder.0.lock().unwrap();
    let [first, retry] = calls.as_slice() else {
        panic!("expected the selected attempt and the passthrough retry");
    };
    assert_eq!(first.args.get("model"), Some(&text("openai/gpt-4o")));
    assert_eq!(retry.args.get("model"), Some(&text("chat")));
    assert!(!retry.args.contains_key("_excluded_deployment_ids"));
}
