use rstest::rstest;

use super::support::{Setup, harness};

// the first nonempty offer is echoed even when it carries the credential, and no allowlist filters it
#[rstest]
#[case::credential_last("realtime,openai-insecure-api-key.sk-test", "realtime")]
#[case::credential_first(
    "openai-insecure-api-key.sk-test, realtime",
    "openai-insecure-api-key.sk-test"
)]
#[case::leading_blank(" , second", "second")]
#[tokio::test]
async fn auth_invalid_protocol_offers_echo_the_first_token(
    #[case] offered: &str,
    #[case] selected: &str,
) {
    let route = harness(Setup::default());
    route
        .handshake(
            "/v1/realtime?model=realtime-a",
            &[("sec-websocket-protocol", offered)],
        )
        .await;
    assert_eq!(route.entries()[1], format!("accept Some({selected:?})"));
}

// a protocol header of only commas and spaces selects no subprotocol
#[tokio::test]
async fn auth_invalid_blank_protocol_list_selects_none() {
    let route = harness(Setup::default());
    route
        .handshake(
            "/v1/realtime?model=realtime-a",
            &[("sec-websocket-protocol", " , ")],
        )
        .await;
    assert_eq!(route.entries()[1], "accept None");
}
