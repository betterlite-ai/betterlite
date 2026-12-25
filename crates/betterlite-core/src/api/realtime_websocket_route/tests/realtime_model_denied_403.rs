use rstest::rstest;

use super::support::{entries, recorded};
use crate::api::realtime_websocket_route::{Rejection, reject_session};

// e.message[:120] counts characters, so a multibyte denial keeps 120 of them, and a short one stays whole
#[rstest]
#[case::ascii("x".repeat(130), "x".repeat(120))]
#[case::multibyte("\u{e9}".repeat(130), "\u{e9}".repeat(120))]
#[case::at_the_limit("x".repeat(120), "x".repeat(120))]
#[case::short(String::from("denied"), String::from("denied"))]
#[tokio::test]
async fn the_denial_closes_1008_with_the_first_120_characters(
    #[case] message: String,
    #[case] reason: String,
) {
    let (mut socket, releases, journal) = recorded();
    let denial = Rejection::ModelDenied { message: &message };
    reject_session(&mut socket, &releases, denial)
        .await
        .unwrap();
    assert_eq!(
        entries(&journal),
        [
            format!("close 1008 {reason}"),
            String::from("budget"),
            String::from("parallel"),
        ]
    );
}
