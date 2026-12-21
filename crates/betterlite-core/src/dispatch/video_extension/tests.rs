#![cfg(test)]

use crate::dispatch::video_edit::tests::exercise;
use rstest::rstest;

#[rstest]
#[case::empty_model(Some(""))]
#[case::model(Some("named"))]
#[case::absent(None)]
#[tokio::test]
async fn video_entry_behavior(#[case] model: Option<&str>) {
    exercise("extension", model).await;
}
