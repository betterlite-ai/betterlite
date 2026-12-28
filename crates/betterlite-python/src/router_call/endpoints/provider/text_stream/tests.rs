#![cfg(test)]

use super::{History, SentCompletion, TextStream};
use futures_util::{StreamExt as _, stream};
use rstest::rstest;

const REPORT: &str =
    r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}}"#;

#[tokio::test]
async fn text_usage_after_full_buffer() {
    let text = "data: {\"choices\":[{\"text\":\"a\"}]}\n\n".repeat(4096);
    let final_frame = format!("data: {REPORT}");
    let reads = stream::iter([
        Ok(text.as_bytes().to_vec()),
        Ok(final_frame.as_bytes().to_vec()),
    ]);
    let history = TextStream::default();
    let SentCompletion::Stream(mut observed) =
        history.observe(SentCompletion::Stream(Box::pin(reads)))
    else {
        panic!("lost provider stream");
    };
    assert_eq!(observed.next().await.unwrap().unwrap(), text.as_bytes());
    assert_eq!(
        observed.next().await.unwrap().unwrap(),
        final_frame.as_bytes()
    );
    assert!(observed.next().await.is_none());
    let usage = history.finish().unwrap();
    assert_eq!(
        (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.total_tokens
        ),
        (3, 9, 12)
    );
}

#[rstest]
#[case::reports(4096, REPORT.len())]
#[case::bytes(2048, 8192)]
fn text_usage_history_limit(#[case] count: usize, #[case] size: usize) {
    let mut history = History::default();
    let mut frame = REPORT.as_bytes().to_vec();
    frame.resize(size, b' ');
    history.record(vec![frame; count], true).unwrap();
    let error = history
        .record(vec![REPORT.as_bytes().to_vec()], true)
        .unwrap_err();
    assert!(error.to_string().contains("4096 chunks or 16 MiB"));
}
