use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_http::error::{HttpError, StreamReadError};
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_models::model_registration::JsonObject;
use betterlite_streaming::stream_chunk_shaping::records::JsonObject as HiddenParams;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamLogging, stamp_usage_cost,
};
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use super::{booted, config, logging_state};
use crate::app::inference::chat_stream::{
    end_of_stream::StreamEnd, logged_request, logging::ChatRequestLogging, snapshot::ChunkLog,
};
use crate::routes::chat::call_hooks::tests::exchanged;
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::streaming::items::UpstreamItems;
use crate::state::ServerState;
use crate::stream_chunks::{StreamChunk, StreamItem};

pub(crate) const EARLY: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"up","#,
    r#""choices":[{"index":0,"delta":{"role":"assistant","content":"paid"}}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"cost":0.0125}}"#,
    "\n\n"
);
pub(crate) const STOP: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"up","#,
    r#""choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
    "\n\n"
);
pub(crate) const UPDATE: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"up","#,
    r#""choices":[],"usage":{"prompt_tokens":4,"completion_tokens":3,"total_tokens":7,"cost":0}}"#
);

#[derive(serde::Deserialize)]
struct Report {
    usage: Usage,
}

struct Calculator;

impl StreamLogging for Calculator {
    fn provider(&self) -> Option<&str> {
        Some("openai")
    }

    fn response_cost(&self, _: &CostInput<'_>) -> Result<Option<Decimal>, CostError> {
        Ok(Some(Decimal::ONE))
    }
}

pub(crate) async fn model_stream(
    bare: bool,
    deployment: &str,
    group: &str,
    request: Request<Body>,
    answer: Vec<u8>,
) -> String {
    let extra = if deployment.starts_with("bedrock/") {
        "      aws_region_name: us-east-1\n"
    } else {
        ""
    };
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let yaml = config(&upstream.address.to_string(), extra)
        .replace("model_name: chat", &format!("model_name: {group}"))
        .replace("openai/gpt-4o-mini", deployment);
    let (app, state) = booted(&yaml).await;
    let router = if bare {
        chat_routes_with_call_id(state.chat_calls().unwrap(), false).unwrap()
    } else {
        app
    };
    let response = exchanged(router, request, upstream).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    response.body
}

pub(crate) fn assert_visible(events: &[String], cost: Option<&str>) {
    let [first, stop, rest @ ..] = events else {
        panic!("{events:?}");
    };
    assert!(first.contains(r#""content":"paid""#), "{events:?}");
    assert!(stop.contains(r#""finish_reason":"stop""#));
    assert!(!first.contains("usage"));
    assert!(!stop.contains("usage"));
    if let Some(price) = cost {
        assert_eq!(events.len(), 3, "{events:?}");
        let closing = &rest[0];
        assert!(
            closing.contains(r#""choices":[{"index":0,"delta":{}}]"#),
            "{closing}"
        );
        let parsed: Report = serde_json::from_str(closing.trim_start_matches("data: ")).unwrap();
        assert_eq!(parsed.usage.cost.unwrap().to_string(), price);
        let input = CostInput {
            model: "chat",
            usage: &parsed.usage,
            hidden_params: &HiddenParams::new(),
        };
        assert_eq!(stamp_usage_cost(&input, Some(&Calculator)).unwrap(), None);
        assert_eq!(closing.matches("usage").count(), 1);
    } else {
        assert_eq!(events.len(), 2, "{events:?}");
    }
}

struct Park;

impl StreamCompletion for Park {
    fn complete(&self, _: ParkedArgs) -> StreamWork {
        Box::pin(async {})
    }
}

pub(crate) fn logged_end(server: &Arc<ServerState>) -> (StreamEnd, Arc<Mutex<LoggingState>>) {
    let mut logging = logging_state();
    logging.parked.on_complete = Some(Arc::new(Park));
    let state = Arc::new(Mutex::new(logging));
    let tracker = TaskTracker::new();
    let chat = (Arc::clone(&server.chat_calls().unwrap().counter), None);
    let end = StreamEnd {
        logging: Arc::new(ChatRequestLogging {
            logged: logged_request(server, Some(&state), Some(chat)).unwrap(),
            tracker: tracker.clone(),
            now: SystemTime::now,
        }),
        log: ChunkLog::default(),
        request_data: JsonObject::new(),
        tracker,
        cache: None,
        failure: None,
    };
    (end, state)
}

pub(crate) fn source_for(
    server: &Arc<ServerState>,
    end: StreamEnd,
    frames: Vec<Result<Vec<u8>, HttpError>>,
) -> UpstreamItems {
    UpstreamItems {
        upstream: stream::iter(frames).map_err(StreamReadError::from).boxed(),
        model: String::from("chat"),
        include_usage: true,
        executor: Arc::clone(&server.executor),
        counter: Arc::clone(&server.chat_calls().unwrap().counter),
        hidden: JsonObject::new(),
        end,
    }
}

pub(crate) fn last_chunk(items: &[StreamItem]) -> &StreamChunk {
    let StreamItem::Chunk(last) = items.last().unwrap() else {
        panic!("missing closing usage");
    };
    last
}

pub(crate) fn assert_fallback_details(usage: &Usage) {
    assert_eq!(usage.prompt_tokens, 0);
    assert_eq!(usage.completion_tokens, 3);
    assert_eq!(usage.total_tokens, 3);
    assert_eq!(usage.cost, Some(Decimal::new(25, 3)));
    let reasoning = usage.completion_tokens_details.as_ref().unwrap();
    assert_eq!(reasoning.reasoning_tokens, Some(1));
    assert_eq!(reasoning.text_tokens, Some(2));
    assert_eq!(
        usage.prompt_tokens_details.as_ref().unwrap().cached_tokens,
        Some(3)
    );
}
