#![cfg(test)]

use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::Answering;
use super::stream::stream_answer;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::json_tail::TailCall;
use crate::app::inference::router_routing::batch::tests::{
    chunk, scripted, throttled, unreachable_groups,
};
use crate::app::inference::router_routing::completion::completion_outcome;
use crate::messages_call::outcome::MessagesOutcome;

// create_response reads the first frame, so a 429 the router stream raises first answers as its JSON error
#[tokio::test]
async fn a_router_stream_that_raises_a_429_first_answers_the_429_error() {
    let server = unreachable_groups();
    let handle = logging(0.0_f64);
    let fields = serde_json::from_str("{}").unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let (parts, ()) = Request::new(()).into_parts();
    let answering = Answering {
        tail: TailCall {
            state: &server,
            key: &key,
            request: &parts,
            call_id: Some("batch-call"),
            version: "0.0.0",
        },
        server: &server,
        logging: &handle.state,
        client_model: Some("alpha,beta"),
        call_id: "batch-call",
        include: false,
    };
    let (answer, _closed) = scripted(vec![Err(throttled()), chunk(r#"{"id":"never"}"#)]);
    let tasks = &server.shared.http.tracker;
    let outcome = completion_outcome(answer, tasks, &server.redactor).unwrap();
    let MessagesOutcome::Stream { source, hidden } = outcome else {
        panic!("a router stream answers a stream");
    };
    let data = JsonMap::new();
    let Ok(response) = stream_answer(&answering, &data, source.items, hidden).await else {
        panic!("the stream answers before its first frame");
    };
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    let error = &body["error"];
    assert_eq!(error["type"], "throttling_error", "{body}");
    assert_eq!(error["param"], JsonValue::Null, "{body}");
    assert_eq!(error["code"], "429", "{body}");
}
