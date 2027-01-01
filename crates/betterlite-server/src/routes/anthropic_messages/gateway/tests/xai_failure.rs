#![cfg(test)]

use super::*;
use crate::routes::tests::xai_failure::{assert_posted, rejecting, step_state, xai_config};

// the messages bridge hands the route's state to its chat call, so the xAI except block posts on that state
#[tokio::test]
async fn messages_xai_failure_posts_on_the_given_state() {
    let upstream = rejecting();
    let state = state_for(&xai_config(&format!("http://{}/v1", upstream.address)));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(&format!(
        r#"{{"model":"xai/grok-4","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}}}}"#
    ));
    let logging = step_state();
    let failure = error_of(dispatch.dispatch(data, Some(Arc::clone(&logging))).await);
    assert_eq!(failure.status(), 400_u16, "{failure}");
    let sent = upstream.finish().unwrap();
    assert!(sent.line.contains("/v1/chat/completions"), "{}", sent.line);
    assert_posted(&logging);
}
