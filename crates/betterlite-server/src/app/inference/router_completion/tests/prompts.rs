use super::{assembled, environment, install_router, json_request, stand_in, state_from};

#[tokio::test]
async fn assembled_agent_resolves_its_underlying_group() {
    let source = "model_list:\n  - model_name: agent\n    litellm_params: {model: litellm_agent/target, custom_llm_provider: openai, api_key: local, api_base: 'http://127.0.0.1:1/v1'}\n  - model_name: target\n    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: local}\n";
    let state = state_from(source, &environment());
    assert!(install_router(&state, false));
    let target = stand_in(None);
    let router = assembled(&state, &target);
    assert!(router.parts.prompts.is_prompt_management_model("agent"));
    let request =
        json_request(r#"{"model":"agent","messages":[{"role":"user","content":"hello"}]}"#);
    let _answer = router.acompletion(request, None, None).await.unwrap();
    assert_eq!(target.seen_models(), ["openai/gpt-4o"]);
}
