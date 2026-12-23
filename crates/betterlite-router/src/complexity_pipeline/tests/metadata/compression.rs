use super::surface::Routes;
use super::{Json, JsonMap, Mode, messages, setup};
use betterlite_openai::chat::ChatMessage;
use rand::{SeedableRng as _, rngs::StdRng};

#[tokio::test]
async fn complexity_pipeline_behaviors() {
    let scene = setup();
    let body = messages("force LITELLM ESCALATE");
    let resolved: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let answer = scene
        .run(
            &body,
            Some(&resolved),
            &mut JsonMap::new(),
            &mut StdRng::seed_from_u64(2),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.response.model, "fast");
    assert_eq!(answer.response.messages, Some(body));
}

#[tokio::test]
async fn complexity_pipeline_boundaries() {
    let mut scene = setup();
    scene.mode = Mode::Filtered;
    scene.translations = Some(&Routes);
    scene.default_model = Some("blocked".to_owned());
    let original = "force LITELLM ESCALATE";
    let resolved: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let answer = scene
        .run(
            &messages(original),
            Some(&resolved),
            &mut JsonMap::new(),
            &mut StdRng::seed_from_u64(2),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.response.model, "base");
    let captured = scene.classification.lock().unwrap();
    let classifier = captured.as_ref().unwrap();
    assert_eq!(
        classifier.raw_messages.first().unwrap()["content"],
        Json::Text(original.to_owned())
    );
    assert_eq!(classifier.structured_messages, classifier.raw_messages);
    let filtered = scene.policy.lock().unwrap();
    let policy = filtered.as_ref().unwrap();
    assert_eq!(policy.raw_messages, classifier.raw_messages);
    assert_eq!(
        policy.structured_messages.first().unwrap()["content"],
        Json::Text("hello".to_owned())
    );
}
