use rstest::rstest;

use crate::passthrough_openai_routes::openai_websocket_target;

#[rstest]
#[case::https_to_wss(
    "https://api.openai.com/",
    "v1/realtime",
    "model=x",
    "wss://api.openai.com/v1/realtime?model=x"
)]
#[case::http_to_ws(
    "http://localhost:9000/proxy",
    "v1/realtime",
    "",
    "ws://localhost:9000/proxy/v1/realtime"
)]
#[case::query_joined_to_base_query(
    "https://api.openai.com/?a=1",
    "v1/realtime",
    "model=x",
    "wss://api.openai.com/v1/realtime?a=1&model=x"
)]
#[case::other_scheme_kept(
    "ws://localhost:9000",
    "v1/realtime",
    "a=1",
    "ws://localhost:9000/v1/realtime?a=1"
)]
#[case::leading_slash_kept(
    "https://api.openai.com/",
    "/v1/realtime",
    "",
    "wss://api.openai.com/v1/realtime"
)]
#[case::query_and_fragment_dropped(
    "https://api.openai.com/",
    "v1/realtime?x=1#fragment",
    "",
    "wss://api.openai.com/v1/realtime"
)]
fn ws_target(
    #[case] base: &str,
    #[case] endpoint: &str,
    #[case] query: &str,
    #[case] expected: &str,
) {
    assert_eq!(
        openai_websocket_target(base, endpoint, query).expect("the target builds"),
        expected
    );
}
