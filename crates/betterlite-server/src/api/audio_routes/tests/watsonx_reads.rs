use std::collections::BTreeMap;

use super::live_calls::{Live, production_calls, reader, transcribe, upstream};

const MODEL: &str = "watsonx/whisper-large-v3-turbo";
const REPLY: &str = r#"{"text":"hello"}"#;

#[tokio::test]
async fn watsonx_reads_a_manager_token_is_sent_as_bearer() {
    let (serving, base) = upstream("application/json", REPLY);
    let recording = reader(&[("WATSONX_TOKEN", "vault-token")]);
    let calls = production_calls(Live {
        model: MODEL,
        api_key: Some("key"),
        api_base: Some(&base),
        recording: &recording,
        hosted: &["WATSONX_TOKEN"],
        map: BTreeMap::new(),
    });
    assert_eq!(
        transcribe(&calls).await.unwrap().response.text.as_deref(),
        Some("hello")
    );
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer vault-token"),
        "{}",
        sent.head
    );
    let reads = recording.reads.lock().unwrap().clone();
    assert_eq!(reads, ["WATSONX_TOKEN"]);
}

#[tokio::test]
async fn watsonx_reads_a_live_map_base_is_where_the_request_goes() {
    let (serving, base) = upstream("application/json", REPLY);
    let recording = reader(&[("WATSONX_TOKEN", "vault-token")]);
    let calls = production_calls(Live {
        model: MODEL,
        api_key: Some("key"),
        api_base: None,
        recording: &recording,
        hosted: &["WATSONX_TOKEN"],
        map: BTreeMap::from([(String::from("WATSONX_URL"), base)]),
    });
    assert_eq!(
        transcribe(&calls).await.unwrap().response.text.as_deref(),
        Some("hello")
    );
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.line
            .starts_with("POST /ml/v1/audio/transcriptions?version="),
        "{}",
        sent.line
    );
}

#[tokio::test]
async fn watsonx_reads_no_project_region_or_space_name() {
    let (serving, base) = upstream("application/json", REPLY);
    let recording = reader(&[("WATSONX_TOKEN", "vault-token"), ("WATSONX_URL", &base)]);
    let calls = production_calls(Live {
        model: MODEL,
        api_key: Some("key"),
        api_base: None,
        recording: &recording,
        hosted: &[
            "WATSONX_TOKEN",
            "WATSONX_ZENAPIKEY",
            "WATSONX_API_BASE",
            "WATSONX_URL",
            "WATSONX_PROJECT_ID",
            "WATSONX_REGION",
            "WATSONX_DEPLOYMENT_SPACE_ID",
        ],
        map: BTreeMap::new(),
    });
    assert_eq!(
        transcribe(&calls).await.unwrap().response.text.as_deref(),
        Some("hello")
    );
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /ml/v1/audio/transcriptions"));
    let reads = recording.reads.lock().unwrap().clone();
    assert_eq!(
        reads,
        [
            "WATSONX_TOKEN",
            "WATSONX_ZENAPIKEY",
            "WATSONX_API_BASE",
            "WATSONX_URL",
        ]
    );
}
