#![cfg(test)]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_stream_driver::source::{
    PayloadSource as _, PrefetchedSource, SourceFailure,
};
use rstest::rstest;

use super::BoundedSource;

#[rstest]
#[case::function("response.function_call_arguments.delta")]
#[case::custom("response.custom_tool_call_input.delta")]
#[case::mcp("response.mcp_call_arguments.delta")]
#[tokio::test]
async fn rejects_repeated_argument_deltas_past_the_combined_byte_limit(#[case] kind: &str) {
    let argument = format!(
        r#"{{"type":"{kind}","sequence_number":1,"item_id":"i","output_index":0,"delta":"\u00e9\u00e9"}}"#
    )
    .into_bytes();
    let text = br#"{"type":"response.output_text.delta","sequence_number":0,"item_id":"i","output_index":0,"content_index":0,"delta":"!"}"#.to_vec();
    let items = vec![
        Ok(text.clone()),
        Ok(argument.clone()),
        Ok(argument.clone()),
        Ok(argument.clone()),
    ];
    let mut source = BoundedSource {
        source: Box::new(PrefetchedSource::new(items)),
        retained: 0,
        limits: ApiLimits {
            max_json_bytes: 9,
            max_event_bytes: 512,
            max_items: 10,
        },
    };
    assert_eq!(source.next_payload().await.unwrap().unwrap(), text);
    assert_eq!(source.next_payload().await.unwrap().unwrap(), argument);
    assert_eq!(source.next_payload().await.unwrap().unwrap(), argument);
    assert!(matches!(
        source.next_payload().await,
        Some(Err(SourceFailure::Decode(_)))
    ));
    assert_eq!(source.retained, 9);
}
