#![cfg(test)]
use super::*;
use crate::provider::credentials::Purpose;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

// the login's token directory and base come from the account the shared runtime loaded, with no self-hosted environment
#[tokio::test]
async fn oauth_chat_reads_the_runtime_account() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("auth.json"),
        br#"{"access_token":"loaded","expires_at":4102444800}"#,
    )
    .unwrap();
    let wire = r#"{"id":"id","model":"grok","object":"chat.completion","created":42,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], wire),
        Duration::ZERO,
    )
    .unwrap();
    let env = BTreeMap::from([
        (
            "XAI_OAUTH_API_BASE".to_owned(),
            format!("http://{}/v1", server.address),
        ),
        (
            "XAI_OAUTH_TOKEN_DIR".to_owned(),
            dir.path().display().to_string(),
        ),
    ]);
    let (config, client, _) = shared_environment(env);
    let mut deployment = listed("xai/grok");
    deployment.api_key = None;
    let subscription = SubscriptionRuntime::new(&config, &client, Arc::default());
    deployment.subscription = Some(Arc::new(subscription));
    let operation = oauth_chat(&deployment);
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    XaiMistral
        .execute(&client, &prepared, &deployment)
        .await
        .unwrap();
    let sent = finish_server(server).await;
    assert!(sent.line.starts_with("POST /v1/chat/completions "));
    assert!(sent.head.contains("Bearer loaded"));
}

// a chat request that asks for the xAI OAuth login
fn oauth_chat(deployment: &Deployment) -> OperationRequest {
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"use_xai_oauth":true}"#,
        )
        .unwrap(),
    };
    OperationRequest::Chat(Box::new(chat))
}

// chat resolves its key without litellm.api_key; only the Responses helpers read the generic key
#[rstest]
#[case::module_key(
    "litellm_settings:\n  api_key: generic\n  xai_key: module\n",
    Some("module")
)]
#[case::generic_only("litellm_settings:\n  api_key: generic\n", None)]
#[tokio::test]
async fn chat_keys_skip_the_generic_key(#[case] yaml: &str, #[case] expected: Option<&str>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    let (_, client, _) = shared_environment(BTreeMap::new());
    let mut deployment = listed("xai/grok");
    deployment.api_key = None;
    let subscription = SubscriptionRuntime::new(&config, &client, Arc::default());
    deployment.subscription = Some(Arc::new(subscription));
    let prepared = target::resolve(&deployment, target::Arm::Xai).unwrap();
    assert!(prepared.api_key.is_none());
    let secrets = environment_secrets(BTreeMap::new());
    let resolved = target::resolve_live(&deployment, target::Arm::Xai, Purpose::Chat, &secrets)
        .await
        .unwrap();
    let key = resolved.api_key.as_ref().map(SecretString::expose_secret);
    assert_eq!(key, expected);
}
