use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_passthrough::passthrough_reply::hooks::{ReplyHooks as _, UpstreamView};
use serde_json::json;

use crate::app::pass_through::llm_pipeline::hooks::ReplyHooksAdapter;
use crate::proxy_logging::testing::proxy_logging;

fn key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

#[tokio::test]
async fn ports_reply_hooks_answer_the_response_headers_hook() {
    let harness = proxy_logging().unwrap();
    let added = BTreeMap::from([("x-guardrail".to_owned(), "checked".to_owned())]);
    harness.hooks.set_headers(added.clone());
    let adapter = ReplyHooksAdapter {
        proxy_logging: Arc::clone(&harness.logging),
    };
    let upstream_headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    let upstream = UpstreamView {
        status: 200,
        headers: &upstream_headers,
    };
    let headers = adapter
        .response_headers(&JsonMap::new(), &key(), upstream, &BTreeMap::new())
        .await;
    assert_eq!(headers, added);
    assert_eq!(harness.hooks.calls().headers, 1);
}

#[tokio::test]
async fn ports_reply_hooks_run_the_success_hook_on_the_parsed_body() {
    let harness = proxy_logging().unwrap();
    harness
        .hooks
        .set_success(Ok(json!({"choices": [], "masked": true})));
    let adapter = ReplyHooksAdapter {
        proxy_logging: Arc::clone(&harness.logging),
    };
    let answer = adapter
        .success_json(&JsonMap::new(), &key(), json!({"choices": []}))
        .await
        .unwrap();
    assert_eq!(answer, json!({"choices": [], "masked": true}));
    assert_eq!(harness.hooks.calls().successes, 1);
}
