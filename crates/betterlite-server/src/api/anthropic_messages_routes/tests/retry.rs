#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::support::{DispatchReply, harness, hidden, message_body, messages_body};
use crate::app::inference::router_routing::user_config::user_config_router;
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::route_read_through::ModelReadThrough;

struct ReadThrough {
    calls: AtomicUsize,
    available: bool,
}

#[async_trait]
impl ModelReadThrough for ReadThrough {
    async fn attempt_model(&self, _model: &str) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.available
    }
}

#[rstest]
#[case::missing(None, false)]
#[case::null(Some(JsonValue::Null), false)]
#[case::empty(Some(JsonValue::String(String::new())), false)]
#[case::mock_rejected(Some(JsonValue::String("messages-test".to_owned())), true)]
#[tokio::test]
async fn read_through_skips_ineligible_calls(
    #[case] model: Option<JsonValue>,
    #[case] gated: bool,
) {
    let fixture = harness(DispatchReply::Message {
        body: message_body("messages-test"),
        hidden: hidden(),
    });
    let reader = Arc::new(ReadThrough {
        calls: AtomicUsize::new(0),
        available: true,
    });
    let read_through = Arc::clone(&reader);
    let dispatch = Arc::clone(&fixture.dispatch);
    let steps = MessagesCallSteps::new(
        "anthropic_messages",
        MessagesCallParts {
            dispatch,
            routing: None,
            read_through: Some(read_through),
            mock: MockTestingParams { allowed: false },
            user_model: None,
            user_config: user_config_router(&fixture.server, None),
        },
    );
    let mut data = messages_body(None);
    data.remove("model");
    if let Some(value) = model {
        data.insert("model".to_owned(), value);
    }
    if gated {
        data.insert("mock_timeout".to_owned(), JsonValue::Null);
    }
    let error = steps.call(data, false, None).await.err().unwrap();
    assert_eq!(error.status(), 400);
    assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
    assert!(fixture.dispatch.calls().is_empty());
}
