#![cfg(test)]
use std::sync::{Arc, Mutex};

use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::registry::PolicyRegistry;

use super::ProxyLoggingHooks;
use crate::mcp::tool_precheck::hooks::McpGuardrailHooks as _;
use crate::proxy_logging::testing;

#[tokio::test]
async fn pre_call_runs_the_proxy_pre_call_hook() {
    let harness = testing::proxy_logging().unwrap();
    let hooks = ProxyLoggingHooks {
        logging: Arc::clone(&harness.logging),
        policies: Arc::new(Mutex::new(PolicyRegistry::default())),
        premium_user: false,
    };
    let mut data = JsonMap::new();
    hooks.pre_call(None, &mut data).await.unwrap();
    assert_eq!(harness.hooks.calls().pre_calls, 1_usize);
}

#[tokio::test]
async fn during_call_runs_the_proxy_during_hook_as_an_mcp_tool_call() {
    let harness = testing::proxy_logging().unwrap();
    let hooks = ProxyLoggingHooks {
        logging: Arc::clone(&harness.logging),
        policies: Arc::new(Mutex::new(PolicyRegistry::default())),
        premium_user: false,
    };
    let mut data = JsonMap::new();
    hooks.during_call(None, &mut data).await.unwrap();
    assert_eq!(harness.hooks.calls().during, vec![CallType::CallMcpTool]);
}
