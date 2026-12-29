#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use betterlite_core::operation::chat::{ChatCall as _, ChatCallInput};
use betterlite_openai::chat::ChatRequest;
use betterlite_sdk::call_setup::RequestMap;
use rstest::rstest;

use super::{CAPACITY, DirectGigachat, upload_key};
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_completion::chat_target::tests::target;
use crate::app::inference::router_completion::tests::state_from;

#[test]
fn direct_gigachat_prepares_gateway_stream_controls() {
    let state = state_from("model_list: []\n", &BTreeMap::new());
    let calls = DirectGigachat::new(&state, state.chat_calls().unwrap());
    let request = ChatRequest::parse(
        br#"{"model":"gigachat/GigaChat-2","messages":[],"stream":true,"stream_chunk_size":8}"#,
    )
    .unwrap();
    assert_eq!(calls.prepare(&request).unwrap().stream_chunk_size, Some(8));
}

#[rstest]
#[case::allowed_mock(true, "mock_response")]
#[case::allowed_without_a_mock(true, "user")]
#[case::stripped_mock(false, "mock_response")]
#[tokio::test]
async fn only_permitted_mocks_bypass_the_direct_uploader(
    #[case] allowed: bool,
    #[case] field: &str,
) {
    let mut state = state_from("model_list: []\n", &BTreeMap::new());
    let server = Arc::get_mut(&mut state).unwrap();
    let executor = Arc::get_mut(&mut server.executor).unwrap();
    executor.mock.permission.allow_client_mock_response = allowed;
    let chat = target(&state);
    let text = format!(
        r#"{{"model":"gigachat/GigaChat-2","messages":[{{"role":"user","content":"hi"}}],"{field}":"ok"}}"#
    );
    let request = ChatRequest::parse(text.as_bytes()).unwrap();
    let params: RequestMap = serde_json::from_str(&text).unwrap();
    let mut call = ChatCallInput {
        request: &request,
        deployment: chat.picker.pick(&params).unwrap(),
        logging: None,
    };
    call.deployment.model_id = "sdk-dispatch".to_owned();
    let selected = chat.gigachat.uploads(&mut call).await.unwrap();
    assert_eq!(selected.is_none(), allowed && field == "mock_response");
    assert_ne!(call.deployment.model_id, "sdk-dispatch");
    let repeated = chat.gigachat.uploads(&mut call).await.unwrap();
    if let Some(first) = selected {
        assert!(Arc::ptr_eq(&first, &repeated.unwrap()));
    }
}

#[test]
fn a_full_uploader_cache_reuses_hits_and_evicts_only_on_a_miss() {
    let state = state_from("model_list: []\n", &BTreeMap::new());
    let calls = state.chat_calls().unwrap();
    let cache = DirectGigachat::new(&state, calls);
    let oldest = Arc::new(OnceLock::new());
    let mut entries = cache.entries.lock().unwrap();
    entries.extend((0..15_u32).map(|index| (index.to_string(), Arc::clone(&oldest))));
    drop(entries);
    let last = cache.slot("last");
    assert!(Arc::ptr_eq(&cache.slot("0"), &oldest));
    assert_eq!(cache.entries.lock().unwrap().len(), CAPACITY);
    let fresh = cache.slot("another");
    assert!(!Arc::ptr_eq(&fresh, &oldest));
    let entries_after = cache.entries.lock().unwrap();
    assert_eq!(entries_after.len(), CAPACITY);
    assert!(!entries_after.contains_key("0"));
    assert!(entries_after.contains_key("1"));
    assert!(Arc::ptr_eq(&last, &entries_after["last"]));
    assert!(Arc::ptr_eq(&fresh, &entries_after["another"]));
}

#[tokio::test]
async fn live_settings_and_explicit_gigachat_credentials_share_the_same_upload_scope() {
    let state = state_from("model_list: []\n", &BTreeMap::new());
    let chat = target(&state);
    let source = r#"{"model":"gigachat/GigaChat-2","api_base":"https://example.test/api/v1","api_key":"fixture"}"#;
    let params = serde_json::from_str(source).unwrap();
    let mut deployment = chat.picker.pick(&params).unwrap();
    let expected = upload_key(&state, &mut deployment).await.unwrap();
    deployment.api_key = None;
    deployment.api_base.clear();
    state.shared.live_secrets.environment.lock().await.extend([
        (
            "GIGACHAT_API_BASE".to_owned(),
            "https://example.test/api/v1".to_owned(),
        ),
        ("GIGACHAT_CREDENTIALS".to_owned(), "fixture".to_owned()),
    ]);
    assert_eq!(upload_key(&state, &mut deployment).await.unwrap(), expected);
    assert_eq!(deployment.api_base, "https://example.test/api/v1");
    assert!(!expected.contains("fixture"));
}
