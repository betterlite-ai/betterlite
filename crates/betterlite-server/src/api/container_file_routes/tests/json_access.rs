use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::{HeaderValue, Method, StatusCode};
use rstest::rstest;

use super::{Fixture, request};
use crate::api::container_file_requests::ContainerRequestData;
use crate::api::container_file_requests::tests::support::{
    FakeProcessing, bytes_reply, json_reply,
};

#[rstest]
#[case::header("azure", "azure")]
#[case::empty_header("", "last")]
#[tokio::test]
async fn json_access(#[case] header: &str, #[case] chosen: &str) {
    let mut fixture = Fixture::new(FakeProcessing::replying(json_reply()));
    fixture.catalog[2].query_params =
        ["file_id", "container_id", "custom_llm_provider", "model_id"]
            .map(str::to_owned)
            .to_vec();
    let access = Arc::get_mut(&mut fixture.access).unwrap();
    access.identity.custom_llm_provider = "resolved".to_owned();
    access.forwarding.model_id = Some("deployment".to_owned());
    let path = "/containers/box/files/doc?custom_llm_provider=first&custom_llm_provider=last&container_id=x&file_id=y&model_id=z";
    let mut call = request(Method::GET, path, "");
    call.headers_mut().insert(
        "custom-llm-provider",
        HeaderValue::from_str(header).unwrap(),
    );
    assert_eq!(fixture.send(call).await.status(), StatusCode::OK);
    assert_eq!(
        fixture.access.events(),
        [
            format!("check:box:alice:{chosen}"),
            "forward:box:cntr-upstream:resolved".to_owned(),
        ]
    );
    let calls = fixture.processing.processed();
    let ContainerRequestData::Json(data) = &calls[0].data else {
        panic!("expected JSON");
    };
    assert_eq!(data["container_id"].as_str(), Some("cntr-upstream"));
    assert_eq!(data["file_id"].as_str(), Some("doc"));
    assert_eq!(data["custom_llm_provider"].as_str(), Some("openai"));
    assert_eq!(data["model_id"].as_str(), Some("deployment"));
    assert_eq!(calls[0].model, None);
}

#[tokio::test]
async fn no_params_picks_provider() {
    let mut fixture = Fixture::new(FakeProcessing::replying(json_reply()));
    let entry = &mut fixture.catalog[0];
    entry.path = "/unbound".to_owned();
    entry.path_params.clear();
    let call = request(Method::GET, "/unbound?custom_llm_provider=azure", "");
    assert_eq!(fixture.send(call).await.status(), StatusCode::OK);
    assert!(fixture.access.events().is_empty());
    let expected =
        r#"{"query_params":{"custom_llm_provider":"azure"},"custom_llm_provider":"azure"}"#;
    assert_eq!(
        fixture.processing.processed()[0].data,
        ContainerRequestData::Json(serde_json::from_str(expected).unwrap())
    );
}

#[tokio::test]
async fn passes_through_reply() {
    let fixture = Fixture::new(FakeProcessing::replying(bytes_reply(b"raw reply")));
    let response = fixture
        .send(request(Method::GET, "/containers/box/files", ""))
        .await;
    assert_eq!(response.headers()["x-litellm-call-id"], "call-1");
    assert_eq!(
        to_bytes(response.into_body(), 100).await.unwrap().as_ref(),
        b"raw reply"
    );
}
