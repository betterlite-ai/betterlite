#![cfg(test)]

use super::{EVENT, Feed, category_failure, response_adapter, startup_chains};
use crate::completion_ports::tests::applied::install_applied;
use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_types::ports::Answer;
use betterlite_sdk::router_generic::ports::{GenericAttempt, MessagesAttempt as _};
use rstest::rstest;
use std::sync::{Arc, Mutex};

struct Interrupted;
#[async_trait]
impl GenericAttempt for Interrupted {
    async fn call(&self, request: RequestMap) -> Answer {
        assert!(!request.contains_key("_mid_stream_fallback_controls"));
        let frame = match &request["model"] {
            Json::Text(group) if group == "a" => {
                assert_eq!(request["input"], Json::Text(String::from("hello")));
                b"interrupted".to_vec()
            }
            Json::Text(group) if group == "b" => {
                let Json::List(items) = &request["input"] else {
                    panic!("no continuation")
                };
                assert_eq!(items.len(), 3);
                b"interrupted".to_vec()
            }
            Json::Text(group) if group == "c" => {
                let Json::List(items) = &request["input"] else {
                    panic!("no continuation")
                };
                assert_eq!(items.len(), 5);
                assert_eq!(items[2], items[4]);
                EVENT.to_vec()
            }
            Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::List(_)
            | Json::Object(_) => panic!("unexpected group"),
        };
        Ok(GenericOutcome::Stream(Box::new(Feed(Some(frame)))))
    }
}

#[rstest]
#[case::live(r#"[{"a":["b","c"]}]"#, r#"{"num_retries":0}"#)]
#[case::override_live(
    r#"[{"a":["wrong"]}]"#,
    r#"{"num_retries":0,"fallbacks":[{"a":["b","c"]}]}"#
)]
#[tokio::test]
async fn responses_resume_after_two_stream_failures(#[case] live: &str, #[case] controls: &str) {
    let adapter = response_adapter();
    let router = adapter.source.current().unwrap();
    install_applied(&router, &[("fallbacks", live)]);
    let mut request: RequestMap =
        serde_json::from_str(r#"{"input":"hello","model":"a","stream":true}"#).unwrap();
    request.insert(
        String::from("_mid_stream_fallback_controls"),
        serde_json::from_str(controls).unwrap(),
    );
    let result = adapter
        .attempt(request, Arc::new(Interrupted))
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = result else {
        panic!("missing stream")
    };
    assert_eq!(stream.next_chunk().await.unwrap().as_deref(), Some(EVENT));
    assert!(stream.next_chunk().await.unwrap().is_none());
}

#[derive(Default)]
struct WindowRecovery(Mutex<Vec<String>>);

#[async_trait]
impl GenericAttempt for WindowRecovery {
    async fn call(&self, request: RequestMap) -> Answer {
        let Json::Text(model) = &request["model"] else {
            panic!("expected a model name")
        };
        self.0.lock().unwrap().push(model.clone());
        let frame = if model == "bare" {
            b"window".to_vec()
        } else if model == "primary" {
            if request.contains_key("max_output_tokens") {
                assert!(matches!(request["input"], Json::List(_)));
                return Err(GenericError::from(category_failure(
                    "context_window_fallbacks",
                )));
            }
            b"interrupted".to_vec()
        } else {
            assert_eq!(model, "large");
            EVENT.to_vec()
        };
        Ok(GenericOutcome::Stream(Box::new(Feed(Some(frame)))))
    }
}

const WINDOW: &str = r#"[{"primary":["large"]}]"#;

#[rstest]
#[case::startup(WINDOW, None)]
#[case::live(r#"[{"primary":["stale"]}]"#, Some(WINDOW))]
#[tokio::test]
async fn responses_resume_uses_window_chain(#[case] startup: &str, #[case] live: Option<&str>) {
    let mut adapter = response_adapter();
    // Only a MidStreamFallback starts recovery. The primary rejects the longer continuation on re-entry.
    let ordinary = r#"[{"primary":[{"model":"primary","max_output_tokens":16}]}]"#;
    adapter.settings = startup_chains(ordinary, startup);
    if let Some(chain) = live {
        let router = adapter.source.current().unwrap();
        install_applied(&router, &[("context_window_fallbacks", chain)]);
    }
    let request = serde_json::from_str(
        r#"{"input":"hello","model":"primary","stream":true,"num_retries":0}"#,
    )
    .unwrap();
    let calls = Arc::new(WindowRecovery::default());
    let attempt = Arc::clone(&calls);
    let result = adapter.attempt(request, attempt).await.unwrap();
    let GenericOutcome::Stream(mut stream) = result else {
        panic!("missing response stream")
    };
    assert_eq!(stream.next_chunk().await.unwrap().as_deref(), Some(EVENT));
    assert!(stream.next_chunk().await.unwrap().is_none());
    assert_eq!(
        calls.0.lock().unwrap().as_slice(),
        ["primary", "primary", "large"]
    );
}

#[tokio::test]
async fn responses_propagate_bare_window_error() {
    let adapter = response_adapter();
    let router = adapter.source.current().unwrap();
    install_applied(
        &router,
        &[("context_window_fallbacks", r#"[{"bare":["large"]}]"#)],
    );
    let request = serde_json::from_str(r#"{"model":"bare","stream":true}"#).unwrap();
    let calls = Arc::new(WindowRecovery::default());
    let attempt = Arc::clone(&calls);
    let result = adapter.attempt(request, attempt).await.unwrap();
    let GenericOutcome::Stream(mut stream) = result else {
        panic!("missing response stream")
    };
    let error = stream.next_chunk().await.unwrap_err();
    assert!(matches!(
        error.class(),
        ErrorClass::ContextWindowExceeded(_)
    ));
    assert_eq!(calls.0.lock().unwrap().as_slice(), ["bare"]);
}
