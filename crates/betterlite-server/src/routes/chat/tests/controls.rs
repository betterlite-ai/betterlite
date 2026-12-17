use super::{ANSWER, NO_DELAY, exchange};

#[tokio::test]
async fn router_controls_never_reach_the_chat_provider() {
    let answered = exchange(
        "/v1/chat/completions",
        r#"{"model":"g","messages":[],"weights":{"g":{"dep-1":1}},"_router_weights":{"g":{"dep-1":1}},"router_settings_override":{},"proxy_server_request":{"x":1},"keep_extra":"kept"}"#,
        "router-controls",
        (200, ANSWER),
        (NO_DELAY, "30"),
    )
    .await;
    assert_eq!(answered.status, 200);
    assert!(answered.sent.contains("keep_extra"), "{}", answered.sent);
    assert!(!answered.sent.contains("\"weights\""), "{}", answered.sent);
    assert!(
        !answered.sent.contains("\"_router_weights\""),
        "{}",
        answered.sent
    );
    assert!(
        !answered.sent.contains("\"router_settings_override\""),
        "{}",
        answered.sent
    );
    assert!(
        !answered.sent.contains("\"proxy_server_request\""),
        "{}",
        answered.sent
    );
}
