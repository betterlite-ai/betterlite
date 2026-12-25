use indexmap::IndexMap;
use rstest::rstest;

use super::support::{Setup, harness};

// FastAPI keeps the last of a repeated model, explicit empty values stay, and unrelated keys never reach the session
#[rstest]
#[case::last_model("/v1/realtime?model=a&model=b&other=1", "b", &[("model", "b")])]
#[case::empty_model("/v1/realtime?model=", "", &[("model", "")])]
#[case::empty_intent("/v1/realtime?model=a&intent=", "a", &[("model", "a"), ("intent", "")])]
#[tokio::test]
async fn realtime_query_projection_cache_projects_the_explicit_keys(
    #[case] path: &str,
    #[case] model: &str,
    #[case] upstream: &[(&str, &str)],
) {
    let route = harness(Setup::default());
    route.handshake(path, &[]).await;
    assert_eq!(route.entries()[0], format!("authorize {model}"));
    let expected: IndexMap<String, String> = upstream
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    assert_eq!(route.sessions()[0].query_params, expected);
}

// a second connection with the same pair gets its own copy of the cached projection
#[tokio::test]
async fn realtime_query_projection_cache_hands_each_connection_a_copy() {
    let route = harness(Setup::default());
    route.handshake("/v1/realtime?model=a&intent=x", &[]).await;
    route.handshake("/v1/realtime?model=a&intent=x", &[]).await;
    let sessions = route.sessions();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].query_params, sessions[1].query_params);
}
