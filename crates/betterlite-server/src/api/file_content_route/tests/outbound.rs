use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use super::support;
use crate::routes::file_content::routes;
use crate::routes::tests::state_for;

#[tokio::test]
async fn provider_only_stream_uses_team_key_with_global_wildcard() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let source = format!(
        "model_list:\n  - model_name: '*'\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: wildcard-secret}}\n  - model_name: team-model\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}/v1', api_key: team-secret, timeout: 1}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_for(&config);
    let app = routes(&state);
    let mut request = support::request(
        "GET",
        "/v1/files/file-1/content",
        Some(r#"{"team_id":"team","models":["team-model"]}"#),
        &[],
        None,
    );
    request.extensions_mut().insert(state);
    let stop = CancellationToken::new();
    let provider = axum::serve(
        listener,
        Router::new().route("/v1/files/file-1/content", get(team_content)),
    )
    .with_graceful_shutdown(stop.clone().cancelled_owned());
    let exchange = async {
        let response = app.oneshot(request).await.unwrap();
        let (status, _, body) = support::read(response).await;
        stop.cancel();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"team content");
    };
    let (_, served) = timeout(Duration::from_secs(5), async {
        tokio::join!(exchange, async { provider.await })
    })
    .await
    .unwrap();
    served.unwrap();
}

async fn team_content(headers: HeaderMap) -> (StatusCode, &'static str) {
    if headers.get("authorization").unwrap().as_bytes() == b"Bearer team-secret" {
        (StatusCode::OK, "team content")
    } else {
        (StatusCode::UNAUTHORIZED, "wrong deployment key")
    }
}
