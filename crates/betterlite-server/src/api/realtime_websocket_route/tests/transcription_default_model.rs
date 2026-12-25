use indexmap::IndexMap;
use rstest::rstest;

use super::support::{Setup, harness};

// a transcription intent stands in gpt-realtime-whisper for authorization and the pre-call, but only the client's own keys go upstream
#[rstest]
#[case::default_model("/v1/realtime?intent=transcription", "gpt-realtime-whisper", &[("intent", "transcription")])]
#[case::explicit_model(
    "/v1/realtime?model=realtime-a&intent=transcription",
    "realtime-a",
    &[("model", "realtime-a"), ("intent", "transcription")]
)]
#[tokio::test]
async fn transcription_default_model_routes_without_inserting_it(
    #[case] path: &str,
    #[case] routed: &str,
    #[case] upstream: &[(&str, &str)],
) {
    let route = harness(Setup::default());
    route.handshake(path, &[]).await;
    assert_eq!(route.entries()[0], format!("authorize {routed}"));
    assert_eq!(route.pre_calls()[0].model.as_deref(), Some(routed));
    let sessions = route.sessions();
    assert_eq!(sessions[0].model, routed);
    let expected: IndexMap<String, String> = upstream
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    assert_eq!(sessions[0].query_params, expected);
}
