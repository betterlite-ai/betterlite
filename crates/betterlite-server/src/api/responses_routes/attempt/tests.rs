#![cfg(test)]

use super::events::Events;
use betterlite_core::api::responses_create_http::service::{CreateLive, StreamSetup};
use betterlite_core::api::responses_stream_driver::errors::{TransportFailure, TransportKind};
use betterlite_core::api::responses_stream_driver::source::{PrefetchedSource, SourceFailure};
use betterlite_error::error::ErrorClass;
use betterlite_sdk::router_call_contract::GenericStream as _;
use rstest::rstest;

#[rstest]
#[case::before_output("response.created", TransportKind::ReadError, Some(true))]
#[case::after_output("response.output_text.delta", TransportKind::ReadError, Some(false))]
#[case::terminal("response.completed", TransportKind::RemoteProtocolError, None)]
#[case::terminal_http("response.completed", TransportKind::HttpError, Some(false))]
#[case::lifecycle_http("response.in_progress", TransportKind::HttpError, Some(false))]
#[tokio::test]
async fn stream_retries_transport_only_before_output(
    #[case] event: &str,
    #[case] kind: TransportKind,
    #[case] fallback: Option<bool>,
) {
    let transport = TransportFailure {
        kind,
        message: "interrupted".to_owned(),
    };
    let payload = format!(r#"{{"type":"{event}"}}"#).into_bytes();
    let source = PrefetchedSource::new(vec![
        Ok(payload.clone()),
        Err(SourceFailure::Transport(transport)),
        Ok(payload.clone()),
    ]);
    let setup = StreamSetup {
        model: "gpt-4o".to_owned(),
        custom_llm_provider: "openai".to_owned(),
        request_data: None,
        litellm_metadata: None,
        call_type: None,
    };
    let mut events = Events::from(CreateLive {
        setup,
        source: Box::new(source),
    });
    assert_eq!(events.model().as_deref(), Some("gpt-4o"));
    assert!(!events.has_buffered_provider_output());
    assert_eq!(events.next_chunk().await.unwrap(), Some(payload));
    assert_eq!(
        events.has_buffered_provider_output(),
        matches!(event, "response.completed" | "response.output_text.delta")
    );
    let result = events.next_chunk().await;
    match fallback {
        None => assert!(result.unwrap().is_none()),
        Some(expected) => assert_eq!(
            matches!(
                result.unwrap_err().class(),
                ErrorClass::MidStreamFallback(_)
            ),
            expected
        ),
    }
    events.close().await;
    assert!(events.next_chunk().await.unwrap().is_none());
}
