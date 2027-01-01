#![cfg(test)]

use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_models::decisions::Json;
use betterlite_router_ports::completion_ports::stream_codec::{Live, stream_items};
use futures_util::{StreamExt as _, stream};
use opentelemetry::{Context, context::FutureExt as _};
use rstest::rstest;

use super::{HttpError, StreamReadError, capture};
use crate::routes::chat::tests::router_calls::config;
use crate::server::chat_setup::chat_executor;
use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, ProviderFailure};
use betterlite_openai::chat::execution::ChatExecutor;
use rand::{SeedableRng as _, rngs::StdRng};
use std::collections::BTreeMap;

fn limited(limit: usize) -> ChatExecutor {
    let source = config("model_list: []");
    let mut executor = chat_executor(&source, &BTreeMap::new(), StdRng::seed_from_u64(7)).unwrap();
    executor.client.limits.body_bytes = limit;
    executor
}

use betterlite_error::error::ErrorClass;

fn answer(pieces: &[&str]) -> ChatStreamAnswer {
    let chunks: Vec<_> = pieces
        .iter()
        .map(|text| Ok(text.as_bytes().to_vec()))
        .collect();
    ChatStreamAnswer {
        body: stream::iter(chunks).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    }
}

#[rstest]
#[case::exact(12_usize, true)]
#[case::one_short(11_usize, false)]
#[tokio::test]
async fn live_reader_enforces_the_attempt_limit_across_reads(
    #[case] limit: usize,
    #[case] accepted: bool,
) {
    let context = Context::current_with_value(Live::default());
    let mut metadata = async { capture(answer(&["data: ", "true\n\n"]), &limited(limit)) }
        .with_context(context.clone())
        .await;
    assert!(metadata.body.next().await.is_none());
    let mut chunks = stream_items(Json::List(Vec::new()), &context);
    let read = chunks.next().await.unwrap();
    if accepted {
        assert_eq!(read.unwrap(), Json::Bool(true));
    } else {
        assert!(read.is_err());
    }
    assert!(chunks.next().await.is_none());
}

#[rstest]
#[case::done("data: false\n\ndata: [DONE]\n\ndata: true\n\n")]
#[case::eof("data: false")]
#[tokio::test]
async fn live_reader_stops_on_done_or_an_unterminated_final_event(#[case] data: &str) {
    let context = Context::current_with_value(Live::default());
    let _metadata = async { capture(answer(&[data]), &limited(data.len())) }
        .with_context(context.clone())
        .await;
    let mut chunks = stream_items(Json::Null, &context);
    assert_eq!(chunks.next().await.unwrap().unwrap(), Json::Bool(false));
    assert!(chunks.next().await.is_none());
    let mut buffered = stream_items(Json::Bool(true), &context);
    assert_eq!(buffered.next().await.unwrap().unwrap(), Json::Bool(true));
}

#[tokio::test]
async fn bare_upstream_is_left_for_its_normal_consumer() {
    let mut upstream = capture(answer(&["data: true\n\n"]), &limited(12));
    assert_eq!(
        upstream.body.next().await.unwrap().unwrap(),
        b"data: true\n\n"
    );
    assert!(upstream.body.next().await.is_none());
}

#[tokio::test]
async fn live_reader_classifies_timeouts_before_the_first_event() {
    let context = Context::current_with_value(Live::default());
    let mut response = answer(&[]);
    response.body = stream::iter([Err(StreamReadError::from(HttpError::Timeout))]).boxed();
    let _metadata = async { capture(response, &limited(100)) }
        .with_context(context.clone())
        .await;
    let mut chunks = stream_items(Json::Null, &context);
    let error = chunks.next().await.unwrap().unwrap_err();
    assert!(matches!(error.error.class, ErrorClass::Timeout(_)));
    assert_eq!(error.error.class.metadata().status_code, 408);
}

#[tokio::test]
async fn live_reader_masks_a_provider_message_before_the_router_records_it() {
    let context = Context::current_with_value(Live::default());
    let secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
    let data = format!("data: {{\"error\":{{\"message\":\"{secret}\",\"code\":429}}}}\n\n");
    let _metadata = async { capture(answer(&[&data]), &limited(data.len())) }
        .with_context(context.clone())
        .await;
    let mut chunks = stream_items(Json::Null, &context);
    let error = chunks.next().await.unwrap().unwrap_err();
    assert!(matches!(error.error.class, ErrorClass::RateLimit(_)));
    assert!(!error.error.to_string().contains(secret));
}

// exception_type's openai branch keeps a status outside its named arms as APIError with that status
#[rstest]
#[case::first_event("")]
#[case::after_content("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n")]
#[tokio::test]
async fn live_reader_keeps_a_409_stream_error_status(#[case] before: &str) {
    let context = Context::current_with_value(Live::default());
    let data = format!("{before}data: {{\"error\":{{\"message\":\"conflict\",\"code\":409}}}}\n\n");
    let _metadata = async { capture(answer(&[&data]), &limited(data.len())) }
        .with_context(context.clone())
        .await;
    let items: Vec<_> = stream_items(Json::Null, &context).collect().await;
    let error = items.into_iter().find_map(Result::err).unwrap();
    assert!(
        matches!(error.error.class, ErrorClass::Api(_)),
        "{}",
        error.error
    );
    assert_eq!(error.error.class.metadata().status_code, 409);
    assert_eq!(error.original_status, Some(409));
}

const CONTENT: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";

// exception_type checks its timeout phrases before the openai branch, and the event's own status stays beside the mapped class
#[rstest]
#[case::timeout_first("", "Request timed out", 500_u16, 408_u16)]
#[case::timeout_after_content(CONTENT, "Request timed out", 500_u16, 408_u16)]
#[case::too_large(CONTENT, "Request too large", 413_u16, 429_u16)]
#[tokio::test]
async fn live_reader_maps_a_stream_error_through_exception_type(
    #[case] before: &str,
    #[case] message: &str,
    #[case] sent: u16,
    #[case] mapped: u16,
) {
    let context = Context::current_with_value(Live::default());
    let data =
        format!("{before}data: {{\"error\":{{\"message\":\"{message}\",\"code\":{sent}}}}}\n\n");
    let _metadata = async { capture(answer(&[&data]), &limited(data.len())) }
        .with_context(context.clone())
        .await;
    let items: Vec<_> = stream_items(Json::Null, &context).collect().await;
    assert_eq!(items.first().unwrap().is_ok(), !before.is_empty());
    let error = items.into_iter().find_map(Result::err).unwrap();
    assert_eq!(error.error.class.metadata().status_code, mapped);
    assert_eq!(
        mapped == 408,
        matches!(error.error.class, ErrorClass::Timeout(_))
    );
    assert_eq!(error.original_status, Some(sent));
}

fn provider(status: Option<u16>, message: &str) -> StreamReadError {
    StreamReadError::Provider(Box::new(ProviderFailure {
        status,
        code: None,
        error_type: WireField::MISSING,
        param: WireField::MISSING,
        message: message.to_owned(),
        mapping: FailureMapping::Raw,
    }))
}

// the body's own failure after a content chunk: a provider failure keeps its sent status, a broken or local read has none
#[rstest]
#[case::provider_rate_limit(
    provider(Some(429), "slow down"),
    Some(429_u16),
    |class: &ErrorClass| matches!(class, ErrorClass::RateLimit(_))
)]
#[case::provider_timeout(
    provider(Some(500), "Request timed out"),
    Some(500_u16),
    |class: &ErrorClass| matches!(class, ErrorClass::Timeout(_))
)]
#[case::read_timeout(
    StreamReadError::from(HttpError::Timeout),
    None,
    |class: &ErrorClass| matches!(class, ErrorClass::Timeout(_))
)]
#[case::local_read(
    StreamReadError::Unsupported("seek"),
    None,
    |class: &ErrorClass| matches!(class, ErrorClass::ApiConnection(_))
)]
#[tokio::test]
async fn live_reader_maps_each_body_failure(
    #[case] failed: StreamReadError,
    #[case] original: Option<u16>,
    #[case] expected: fn(&ErrorClass) -> bool,
) {
    let context = Context::current_with_value(Live::default());
    let mut response = answer(&[]);
    response.body = stream::iter([Ok(CONTENT.as_bytes().to_vec()), Err(failed)]).boxed();
    let _metadata = async { capture(response, &limited(100)) }
        .with_context(context.clone())
        .await;
    let items: Vec<_> = stream_items(Json::Null, &context).collect().await;
    assert!(items.first().unwrap().is_ok());
    let error = items.into_iter().find_map(Result::err).unwrap();
    assert!(expected(&error.error.class), "{}", error.error);
    assert_eq!(error.original_status, original);
}
