use super::live_secrets::{Live, authorization};

const WATSONX: &str = "watsonx/cross-encoder/ms-marco-minilm-l-12-v2";
const REPLY: &str = r#"{"id":"rerank-fixture","results":[{"index":0,"score":0.75},{"index":1,"score":0.25}],"input_token_count":3}"#;
const ALL_NAMES: [&str; 20] = [
    "WATSONX_IAM_URL",
    "WX_API_KEY",
    "WATSONX_API_KEY",
    "WATSONX_APIKEY",
    "WATSONX_ZENAPIKEY",
    "WATSONX_TOKEN",
    "WATSONX_API_BASE",
    "WATSONX_URL",
    "WX_URL",
    "WML_URL",
    "WATSONX_PROJECT_ID",
    "WX_PROJECT_ID",
    "PROJECT_ID",
    "WATSONX_REGION",
    "WX_REGION",
    "REGION",
    "WATSONX_DEPLOYMENT_SPACE_ID",
    "WATSONX_SPACE_ID",
    "WX_SPACE_ID",
    "SPACE_ID",
];

// WATSONX_TOKEN comes from the reader, and the key and project from the live map
async fn token_in_the_manager(token: &str) -> Live {
    let live = Live::new(
        "model_list: []\n",
        &[("WATSONX_TOKEN", token)],
        &["WATSONX_TOKEN"],
    );
    let mut map = live.map.lock().await;
    map.insert(String::from("WATSONX_APIKEY"), String::from("map-key"));
    map.insert(
        String::from("WATSONX_PROJECT_ID"),
        String::from("map-project"),
    );
    drop(map);
    live
}

#[tokio::test]
async fn watsonx_reads_a_manager_token_is_sent_as_bearer_with_no_iam_call() {
    let live = token_in_the_manager("vault-token").await;
    let serving = live.upstream("WATSONX_URL", REPLY).await;
    assert_eq!(live.rerank(WATSONX, "").await.0, 200);
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.line.starts_with("POST /ml/v1/text/rerank?version="),
        "{}",
        sent.line
    );
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer vault-token"),
        "{}",
        sent.head
    );
    assert_eq!(live.reads(), ["WATSONX_TOKEN"]);
}

#[tokio::test]
async fn watsonx_reads_a_changed_token_reaches_the_next_call() {
    let live = token_in_the_manager("first-token").await;
    let first = live.upstream("WATSONX_URL", REPLY).await;
    assert_eq!(live.rerank(WATSONX, "").await.0, 200);
    assert_eq!(authorization(first).as_deref(), Some("Bearer first-token"));
    live.recording
        .answers
        .lock()
        .unwrap()
        .insert(String::from("WATSONX_TOKEN"), String::from("rotated-token"));
    let second = live.upstream("WATSONX_URL", REPLY).await;
    assert_eq!(live.rerank(WATSONX, "").await.0, 200);
    assert_eq!(
        authorization(second).as_deref(),
        Some("Bearer rotated-token")
    );
}

#[tokio::test]
async fn watsonx_reads_only_the_names_litellm_reaches_in_its_order() {
    let live = Live::new(
        "model_list: []\n",
        &[
            ("WATSONX_APIKEY", "vault-key"),
            ("WATSONX_TOKEN", "vault-token"),
        ],
        &ALL_NAMES,
    );
    let serving = live.upstream("WATSONX_URL", REPLY).await;
    let base = format!("http://{}", serving.address);
    live.recording
        .answers
        .lock()
        .unwrap()
        .insert(String::from("WATSONX_URL"), base);
    let extra = r#","project_id":"p-1","space_id":"s-1""#;
    assert_eq!(live.rerank(WATSONX, extra).await.0, 200);
    assert_eq!(
        authorization(serving).as_deref(),
        Some("Bearer vault-token")
    );
    assert_eq!(
        live.reads(),
        [
            "WATSONX_APIKEY",
            "WATSONX_API_BASE",
            "WATSONX_URL",
            "WATSONX_TOKEN",
            "WATSONX_ZENAPIKEY",
            "WATSONX_REGION",
            "WX_REGION",
            "REGION",
        ]
    );
}
