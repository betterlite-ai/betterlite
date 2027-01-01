#![cfg(test)]

use super::*;

#[derive(Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderChatRequest {
    messages: Vec<ProviderChatMessage>,
    model: String,
    max_tokens: u32,
}

#[derive(Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderChatMessage {
    role: String,
    content: String,
}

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

    let body = answer_of(dispatch.dispatch(data, None).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/chat/completions"));
    let authorization_values: Vec<_> = request
        .head
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("authorization")
                .then_some(value.trim())
        })
        .collect();
    assert!(authorization_values.contains(&"Basic cm91dGVyOnNlY3JldA=="));
    assert!(
        !authorization_values
            .iter()
            .any(|value| value.starts_with("Bearer "))
    );
    assert!(!request.body.contains("sk-routed"));
}

#[tokio::test]
async fn routed_chat_bridge_sends_only_the_provider_completion_fields() {
    let upstream = answering(COMPLETION);
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#", "api_base":"{api_base}","api_key":"sk-upstream","litellm_call_id":"call-id-123",
        "weights":{{}},"_router_weights":{{}},"router_settings_override":{{}},
        "proxy_server_request":{{"x":1}},"secret_fields":{{"forged":"x"}},
        "litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}},
        "provider_specific_header":{{"extra_headers":{{"anthropic-version":"2023-06-01"}}}},
        "litellm_trace_id":"trace","allow_client_keepalive_override":false,
        "merge_reasoning_content_in_choices":false,"use_in_pass_through":false,
        "use_litellm_proxy":false,"use_xai_oauth":false"#
    ));

    let body = answer_of(dispatch.dispatch(data, None).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    let provider_request: ProviderChatRequest =
        serde_json::from_slice(request.body.as_bytes()).unwrap();
    assert_eq!(
        provider_request,
        ProviderChatRequest {
            messages: vec![ProviderChatMessage {
                role: String::from("user"),
                content: String::from("hello"),
            }],
            model: String::from("gpt-4o-mini"),
            max_tokens: 16_u32,
        }
    );
}

#[tokio::test]
async fn the_gateway_takes_the_server_chat_calls() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let chat = dispatch.parts.chat.as_ref().unwrap();
    assert!(Arc::ptr_eq(&chat.calls, &state.chat_calls().unwrap()));
}

// no startup row serves the request's model, so the call dials the request's own endpoint with its own key
#[tokio::test]
async fn the_chat_bridge_falls_back_to_the_litellm_model_without_metadata() {
    let upstream = answering(COMPLETION);
    let api_base = format!("http://{}/v1", upstream.address);
    let config = load(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: openai/other-model\n      api_base: http://127.0.0.1:1/v1\n      api_key: config-key\n",
    );
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#","api_base":"{api_base}","api_key":"sk-request""#
    ));
    let body = answer_of(dispatch.dispatch(data, None).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/chat/completions"));
    let head = request.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer sk-request"), "{head}");
    assert!(!head.contains("config-key"), "{head}");
}
