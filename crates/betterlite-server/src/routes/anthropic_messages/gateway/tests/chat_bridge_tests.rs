#![cfg(test)]

use super::*;

#[tokio::test]
async fn routed_chat_bridge_preserves_url_userinfo_authentication() {
    let upstream = answering(COMPLETION);
    let projected_base = format!("http://{}/v1", upstream.address);
    let configured_base = format!("http://router:secret@{}/v1", upstream.address);
    let state = state_for(&chat_config(&configured_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#", "api_base":"{projected_base}","api_key":"sk-routed","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}}"#
    ));

    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/chat/completions"));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("authorization: basic cm91dGVyOnNlY3JldA==")
    );
    assert!(
        !request
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer")
    );
    assert!(!request.body.contains("sk-routed"));
}
