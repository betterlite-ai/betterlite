#![cfg(test)]

use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use serde_json::json;

use crate::routes::tests::{empty_config, state_for};
use crate::utility_routes::local_count::count_local;
use crate::utility_routes::{TokenCountRequest, UtilityRouteError};

#[tokio::test]
async fn db_override_user_url_allowed_hosts_local_count() {
    let state = state_for(&empty_config());
    let server = serve(
        reply("200 OK", &[("content-type", "image/png")], "abc"),
        Duration::ZERO,
    )
    .unwrap();
    let body = format!(
        r#"{{
            "model": "gpt-4",
            "messages": [{{"role":"user", "content":[{{
                "type":"image_url",
                "image_url":{{"url":"http://{}/counter.png", "detail":"high"}}
            }}]}}]
        }}"#,
        server.address
    );
    let request: TokenCountRequest = serde_json::from_str(&body).unwrap();
    assert!(matches!(
        count_local(&state, &request.model, &request).await,
        Err(UtilityRouteError::Internal { message }) if message.contains("user_url_allowed_hosts")
    ));
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_allowed_hosts(json!([server.address.to_string()]))
        .unwrap();
    let counted = count_local(&state, &request.model, &request).await.unwrap();
    // Unknown image dimensions contribute the default 255 tokens plus the message framing.
    assert!(counted.total_tokens > 255);
    assert_eq!(server.finish().unwrap().line, "GET /counter.png HTTP/1.1");
}
