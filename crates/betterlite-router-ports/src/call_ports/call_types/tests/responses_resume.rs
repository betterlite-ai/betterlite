#![cfg(test)]

use super::{EVENT, Feed, response_adapter};
use crate::completion_ports::tests::applied::install_applied;
use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_types::ports::Answer;
use betterlite_sdk::router_generic::ports::{GenericAttempt, MessagesAttempt as _};
use rstest::rstest;
use std::sync::Arc;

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
