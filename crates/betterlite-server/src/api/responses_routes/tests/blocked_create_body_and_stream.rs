use crate::api::responses_read_routes::{processor::ProviderFailure, state::ResponsesReadState};
use crate::api::responses_routes::{
    blocked::{BlockedRequest, CreateGuardrail, FailureDispatch},
    handler::{CreateState, create},
    stream::StreamState,
};
use crate::app::inference::route_pre_call::tests::standalone::Admission;
use crate::routes::chat::streaming::ChatCalls;
use crate::routes::tests::state_for;
use crate::shared_stream::passthrough::PassThroughHooks;
use crate::sse_data_generator::types::SseDataGenerator;
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
    routing::post,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use indexmap::IndexMap;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;
use tower::ServiceExt as _;

pub(super) fn services(config: &Config) -> CreateState {
    let server = state_for(config);
    let read = ResponsesReadState::from_server(&server);
    let chat = ChatCalls::new(&server.config, Arc::clone(&server.executor), &server)
        .map(Arc::new)
        .map_err(Arc::new);
    CreateState {
        pre_call: Arc::new(Admission(Arc::clone(&read.pre_call))),
        read,
        server,
        guardrail: None,
        failure: None,
        chat,
        cache: Arc::new(OnceCell::new()),
        failures: Arc::new(OnceCell::new()),
        generator: Arc::new(SseDataGenerator {
            hooks: Arc::new(PassThroughHooks),
            error_state: Arc::new(StreamState),
            cleanup: Arc::new(StreamState),
            router: None,
            global_keepalive: None,
            expose_fallback_errors: false,
            is_model_router: |_model| false,
        }),
    }
}

pub(super) struct Block;
#[async_trait]
impl CreateGuardrail for Block {
    async fn check(&self, _data: &Object) -> Result<(), Box<ModifyResponseFailure>> {
        Err(Box::new(ModifyResponseFailure {
            message: String::from("blocked"),
            model: String::from("gpt-4o"),
            request_data: serde_json::from_str(r#"{"from_exception":"yes"}"#).unwrap(),
            original_response: Some(
                serde_json::from_str(
                    r#"{"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#,
                )
                .unwrap(),
            ),
            guardrail_name: None,
            detection_info: BTreeMap::new(),
        }))
    }
}
struct Failure {
    calls: AtomicUsize,
    data: Mutex<Option<Json>>,
    fail: bool,
}
#[async_trait]
impl FailureDispatch for Failure {
    async fn report(
        &self,
        error: &ModifyResponseFailure,
        _request: BlockedRequest<'_>,
    ) -> Result<(), ProviderFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.data.lock().unwrap() = Some(
            serde_json::from_slice(&serde_json::to_vec(&error.request_data).unwrap()).unwrap(),
        );
        if self.fail {
            Err(ProviderFailure::status(
                429,
                String::from("failure hook refused"),
            ))
        } else {
            Ok(())
        }
    }
}

#[rstest]
#[case::body("false", false)]
#[case::stream("true", false)]
#[case::integer_is_not_true("1", false)]
#[case::failure_hook("true", true)]
#[tokio::test]
async fn blocked_create_body_and_stream(#[case] stream: &str, #[case] fail: bool) {
    let (app, failure) = blocked_app(fail);
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"model":"gpt-4o","input":"hello","stream":{stream}}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), if fail { 429 } else { 200 });
    assert_eq!(failure.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        failure.data.lock().unwrap().as_ref(),
        Some(&serde_json::from_str::<Json>(r#"{"from_exception":"yes"}"#).unwrap())
    );
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    if fail {
        assert!(text.contains("failure hook refused"));
        assert!(!text.contains("response.completed"));
        return;
    }
    if stream == "true" {
        assert_blocked_stream(&text);
    } else {
        assert_blocked_body(&text);
    }
}

fn blocked_app(fail: bool) -> (Router, Arc<Failure>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let mut state = services(&config);
    state.guardrail = Some(Arc::new(Block));
    let failure = Arc::new(Failure {
        calls: AtomicUsize::new(0),
        data: Mutex::new(None),
        fail,
    });
    state.failure = Some(Arc::<Failure>::clone(&failure));
    let app = Router::new()
        .route("/v1/responses", post(create))
        .with_state(Arc::new(state));
    (app, failure)
}

fn assert_blocked_stream(text: &str) {
    assert_eq!(text.matches("data: [DONE]\n\n").count(), 1);
    let kinds: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|payload| *payload != "[DONE]")
        .map(|payload| response_object(payload).get("type").cloned().unwrap())
        .collect();
    let expected = [
        "response.created",
        "response.in_progress",
        "response.output_item.added",
        "response.content_part.added",
        "response.output_text.delta",
        "response.output_text.done",
        "response.content_part.done",
        "response.output_item.done",
        "response.completed",
    ];
    assert_eq!(kinds, expected.map(|kind| Json::Text(kind.to_owned())));
}

fn assert_blocked_body(text: &str) {
    let fields = response_object(text);
    assert_eq!(
        fields.get("status"),
        Some(&Json::Text(String::from("completed")))
    );
    assert_eq!(
        fields.get("usage"),
        Some(
            &serde_json::from_str::<Json>(
                r#"{"input_tokens":2,"output_tokens":3,"total_tokens":5}"#
            )
            .unwrap()
        )
    );
    assert!(text.contains("blocked"));
    assert!(!text.contains("[DONE]"));
}

fn response_object(payload: &str) -> IndexMap<String, Json> {
    let Json::Object(fields) = serde_json::from_str::<Json>(payload).unwrap() else {
        panic!("expected response or event object")
    };
    fields
}
