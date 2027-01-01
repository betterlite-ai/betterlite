use super::{
    Arc, BTreeMap, ConfigLoader, Json, MESSAGE, MessagesExecuteError, PreRequestHook, RequestMap,
    SdkCallbackEntry, ServerState, answer_text, state_for, upstream,
};
use crate::app::inference::sdk_hooks::continuation::Direct;
use crate::routes::anthropic_messages::dispatch_and_routing;
use async_trait::async_trait;
use std::sync::Mutex;

#[derive(Default)]
struct Seen(Mutex<Vec<String>>);

#[async_trait]
impl PreRequestHook for Seen {
    fn callback_name(&self) -> &'static str {
        "observe"
    }
    async fn pre_request(
        &self,
        _model: &str,
        messages: &[Json],
        _kwargs: &mut RequestMap,
    ) -> Result<Option<RequestMap>, MessagesExecuteError> {
        self.0
            .lock()
            .unwrap()
            .push(serde_json::to_string(messages).unwrap());
        Ok(None)
    }
}
fn observe(state: &ServerState) -> Arc<Seen> {
    let seen = Arc::new(Seen::default());
    let hook = SdkCallbackEntry {
        name: "observe".to_owned(),
        pre_request: Some(Arc::<Seen>::clone(&seen)),
        deployment: None,
        agentic: None,
        search: None,
    };
    state.sdk_callbacks.replace("observe", Some(hook)).unwrap();
    seen
}

#[tokio::test]
async fn messages_cache_before_hook() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings: {enable_anthropic_prompt_caching: true}")
    .unwrap();
    let state = state_for(&config);
    let (dispatch, _routing) = dispatch_and_routing(&state);
    let seen = observe(&state);
    let provider = upstream("200 OK", MESSAGE);
    let body = format!(
        r#"{{"model":"anthropic/claude-sonnet-4-5","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"http://{}","api_key":"sk-upstream"}}"#,
        provider.address
    );
    let call = Direct::Native(dispatch.as_ref(), None);
    let answer = call
        .call(&state, serde_json::from_str(&body).unwrap())
        .await;
    assert_eq!(answer_text(answer), "hello");
    let sent = provider.finish().unwrap();
    assert!(sent.body.contains("cache_control"));
    let records = seen.0.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert!(records[0].contains("cache_control"), "{records:?}");
}

pub(super) fn advisor_fixture() -> (Arc<ServerState>, &'static str) {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(
        "model_list:\n  - model_name: executor\n    litellm_params: {model: openai/gpt-4o-mini}\n  - model_name: advisor\n    litellm_params: {model: openai/gpt-4o}\nlitellm_settings: {use_chat_completions_url_for_anthropic_messages: true}",
    ).unwrap();
    let data = r#"{"model":"openai/gpt-4o-mini","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"mock_response":"accepted","tools":[{"type":"advisor_20260301","model":"openai/gpt-4o"}]}"#;
    (state_for(&config), data)
}

#[tokio::test]
async fn messages_direct_advisor() {
    let (state, request) = advisor_fixture();
    let (dispatch, _routing) = dispatch_and_routing(&state);
    let seen = observe(&state);
    let data = serde_json::from_str(request).unwrap();
    let call = Direct::Native(dispatch.as_ref(), None);
    let result = call.call(&state, data).await;
    assert_eq!(answer_text(result), "accepted");
    assert!(!seen.0.lock().unwrap().is_empty());
}
