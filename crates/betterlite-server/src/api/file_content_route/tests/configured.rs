use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::file_routing_ids::RoutingIdType;
use betterlite_core::api::file_routing_ids::routing::encode_file_id_with_model;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use super::support;
use crate::routes::file_content::routes;
use crate::routes::tests::state_for;

#[derive(Clone, Copy)]
enum ModelReference {
    Name,
    GeneratedId,
}

#[rstest::rstest]
#[case::group(ModelReference::Name, "files", StatusCode::OK)]
#[case::denied(ModelReference::Name, "other", StatusCode::FORBIDDEN)]
#[case::generated_id(ModelReference::GeneratedId, "*", StatusCode::OK)]
#[tokio::test]
async fn configured_model_content(
    #[case] reference: ModelReference,
    #[case] grant: &str,
    #[case] expected: StatusCode,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: model-secret, timeout: 1}}\n    model_info: {{access_groups: [files]}}\n",
        listener.local_addr().unwrap()
    );
    let (app, request) = configured_request(&source, reference, grant);
    let stop = CancellationToken::new();
    let upstream = axum::serve(
        listener,
        Router::new().route("/v1/files/file-7/content", get(content)),
    )
    .with_graceful_shutdown(stop.clone().cancelled_owned());
    let exchange = async {
        let response = app.oneshot(request).await.unwrap();
        let (status, _, body) = support::read(response).await;
        stop.cancel();
        assert_eq!(
            status,
            expected,
            "{}",
            String::from_utf8(body.clone()).unwrap()
        );
        if expected == StatusCode::OK {
            assert_eq!(body, b"configured content");
        } else {
            assert_eq!(support::error_body(&body)["error"]["param"], "model");
        }
    };
    let (_, served) = timeout(Duration::from_secs(5), async {
        tokio::join!(exchange, async { upstream.await })
    })
    .await
    .unwrap();
    served.unwrap();
}

fn configured_request(
    source: &str,
    reference: ModelReference,
    grant: &str,
) -> (Router, Request<Body>) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let parts = RouterParts::from_config(&config, false);
    let original = &parts.entries[0];
    let model = match reference {
        ModelReference::Name => original.model_name.clone(),
        ModelReference::GeneratedId => {
            generate_model_id(&original.model_name, &original.litellm_params)
        }
    };
    let encoded = encode_file_id_with_model("file-7", &model, RoutingIdType::File);
    let state = state_for(&config);
    let app = routes(&state);
    let mut request = support::request(
        "GET",
        &format!("/v1/files/{encoded}/content"),
        Some(&format!(r#"{{"models":["{grant}"]}}"#)),
        &[],
        None,
    );
    request.extensions_mut().insert(state);
    (app, request)
}

async fn content(headers: HeaderMap) -> (StatusCode, &'static str) {
    if headers.get("authorization").unwrap().as_bytes() == b"Bearer model-secret" {
        (StatusCode::OK, "configured content")
    } else {
        (StatusCode::UNAUTHORIZED, "wrong model key")
    }
}
