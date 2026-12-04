use std::io;
use std::thread::scope;

use async_trait::async_trait;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use rust_decimal::Decimal;
use tokio::runtime::Builder;
use tokio::task::yield_now;

use crate::api::responses_stream_events::base_stream_state;
use crate::api::responses_stream_hooks::ports::Dispatch;

use super::*;

struct YieldingTokenization;

#[async_trait]
impl UsageTokenization for YieldingTokenization {
    type Error = io::Error;

    async fn messages(&self, _request: &EstimateRequest<'_>) -> Result<Vec<Json>, Self::Error> {
        yield_now().await;
        Ok(Vec::new())
    }

    async fn count(&self, request: TokenCountRequest<'_>) -> Result<i64, Self::Error> {
        yield_now().await;
        Ok(if request.messages.is_some() { 3 } else { 4 })
    }
}

struct YieldingCalculator;

#[async_trait]
impl ResponsesCostCalculator for YieldingCalculator {
    type Error = io::Error;

    async fn response_cost(
        &self,
        _target: &CostTarget<'_>,
    ) -> Result<Option<Decimal>, Self::Error> {
        yield_now().await;
        Ok(Some(Decimal::new(25, 2)))
    }
}

fn base_state<'run>(fixture: &'run Fixture) -> BaseStreamStateInput<'run> {
    BaseStreamStateInput {
        model: "gpt-4o",
        custom_llm_provider: Some("openai"),
        litellm_metadata: None,
        request_data: None,
        call_type: Some("responses"),
        logging: LoggingSnapshot::read(&fixture.logging),
        headers: &fixture.headers,
        api_base: &fixture.api_base,
        times: StreamTimes {
            now: timestamp(START),
            created_timestamp: CREATED_AT,
        },
        max_streaming_duration_seconds: None,
    }
}

fn assert_stamped_usage(completed: &Event) {
    let serialized = serde_json::to_value(completed).expect("the completed event serializes");
    let usage = &serialized["response"]["usage"];
    assert_eq!(usage["input_tokens"].as_i64(), Some(3));
    assert_eq!(usage["output_tokens"].as_i64(), Some(4));
    assert_eq!(usage["total_tokens"].as_i64(), Some(7));
    assert_eq!(usage["cost"].to_string(), "0.25");
}

fn response_with_usage() -> ResponsesApiResponse {
    serde_json::from_str(
        r#"{"id":"resp_a","created_at":1700000000,"status":"completed","output":[{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hi","annotations":[],"logprobs":null}]}],"usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}}"#,
    )
    .expect("the response fixture decodes")
}

#[test]
fn live_stream_bills_on_a_second_thread() {
    let fixture = Fixture::new(Ports::default(), fixed_clock());
    let hooks = fixture.hooks();
    let tokenization = YieldingTokenization;
    let calculator = YieldingCalculator;
    let mut stream = LiveStream::new(
        StreamEngine {
            transform: Some(&fixture.transform),
            tokenization: Some(&tokenization),
            calculator: Some(&calculator),
            hooks: &hooks,
            logging: &fixture.logging,
            details: IndexMap::new(),
            limits: &fixture.limits,
        },
        &base_state(&fixture),
        prefetched(vec![
            Ok(payload(DELTA)),
            Ok(payload(COMPLETED)),
            Ok(payload(DONE)),
        ]),
    );
    let drain = async move {
        let mut completed_event = None;
        while let Some(event) = stream.next_event().await.expect("the stream yields") {
            if event_type(&event) == "response.completed" {
                completed_event = Some(event);
            }
        }
        completed_event.expect("the completed event is yielded")
    };
    let completed = scope(|scope| {
        scope
            .spawn(move || {
                Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("the runtime builds")
                    .block_on(drain)
            })
            .join()
            .expect("the stream thread finishes")
    });
    assert_stamped_usage(&completed);
}

#[tokio::test]
async fn synthetic_stream_stamps_with_a_pending_calculator() {
    let fixture = Fixture::new(Ports::default(), fixed_clock());
    let hooks = fixture.hooks();
    let calculator = YieldingCalculator;
    let mut stream = SyntheticStream::build(
        response_with_usage(),
        SyntheticSetup {
            state: base_stream_state(&base_state(&fixture)),
            hooks: &hooks,
            cache_hit: None,
            persist_before_logging: false,
        },
        Some(&calculator),
    )
    .await
    .expect("the synthetic events build");
    let mut completed_event = None;
    while let Some(event) = stream
        .advance(Dispatch::Inline)
        .await
        .expect("the synthetic event yields")
    {
        if event_type(&event) == "response.completed" {
            completed_event = Some(event);
        }
    }
    let completed = completed_event.expect("the completed event is yielded");
    assert_stamped_usage(&completed);
}

#[test]
fn synthetic_build_runs_on_a_second_thread() {
    let fixture = Fixture::new(Ports::default(), fixed_clock());
    let hooks = fixture.hooks();
    let calculator = YieldingCalculator;
    let build = SyntheticStream::build(
        response_with_usage(),
        SyntheticSetup {
            state: base_stream_state(&base_state(&fixture)),
            hooks: &hooks,
            cache_hit: None,
            persist_before_logging: false,
        },
        Some(&calculator),
    );
    let built = scope(|scope| {
        scope
            .spawn(move || {
                Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("the runtime builds")
                    .block_on(build)
            })
            .join()
            .expect("the build thread finishes")
    });
    let stream = built.expect("the synthetic events build");
    let completed = stream.events.last().expect("the completed event is last");
    assert_eq!(event_type(completed), "response.completed");
    assert_stamped_usage(completed);
}
