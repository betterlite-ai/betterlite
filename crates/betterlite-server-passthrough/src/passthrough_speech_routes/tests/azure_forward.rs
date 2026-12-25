use axum::body::Bytes;
use axum::http::{HeaderValue, StatusCode};
use betterlite_server_base::auth_context::testing::master_caller;

use super::support::{AZURE_ENV, harness, header_pairs, member, request, send};

#[tokio::test]
async fn the_forward_takes_the_cleaned_path_and_three_headers() {
    let harness = harness(&[
        (
            "AZURE_SPEECH_API_BASE",
            "https://speech.custom.example/base",
        ),
        ("AZURE_SPEECH_API_KEY", "azure-key"),
        ("AZURE_SPEECH_REGION", "westus"),
    ]);
    let uri = "/azure_speech/speech/./recognition//v1?language=en-US";
    let mut call = request("POST", uri, "RIFF-audio", member());
    let headers = call.headers_mut();
    headers.insert("content-type", HeaderValue::from_static("audio/wav"));
    headers.insert("accept", HeaderValue::from_static("application/json"));
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer sk-litellm"),
    );
    headers.insert("x-api-key", HeaderValue::from_static("sk-other"));
    let answer = send(&harness, call).await;
    let relayed = harness.relay.calls();
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(relayed[0].endpoint, "speech/./recognition//v1");
    assert_eq!(
        relayed[0].target,
        "https://speech.custom.example/base/speech/recognition/v1"
    );
    assert_eq!(
        header_pairs(&relayed[0].headers),
        [
            ("content-type", "audio/wav"),
            ("accept", "application/json"),
            ("ocp-apim-subscription-key", "azure-key"),
        ]
    );
    assert!(!relayed[0].streaming);
    assert_eq!(relayed[0].provider.as_deref(), Some("azure_speech"));
    assert_eq!(relayed[0].custom_body, None);
    assert_eq!(relayed[0].raw_body, Bytes::from_static(b"RIFF-audio"));
    assert_eq!(harness.bodies.reads(), ["raw"]);
}

#[tokio::test]
async fn the_region_host_gets_only_the_key_header() {
    let harness = harness(AZURE_ENV);
    let uri = "/azure_speech/speechtotext/v3.2/transcriptions/";
    let answer = send(&harness, request("GET", uri, "", master_caller())).await;
    let relayed = harness.relay.calls();
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(
        relayed[0].target,
        "https://westus.api.cognitive.microsoft.com/speechtotext/v3.2/transcriptions/"
    );
    assert_eq!(
        header_pairs(&relayed[0].headers),
        [("ocp-apim-subscription-key", "azure-key")]
    );
    assert_eq!(relayed[0].raw_body, Bytes::new());
}
