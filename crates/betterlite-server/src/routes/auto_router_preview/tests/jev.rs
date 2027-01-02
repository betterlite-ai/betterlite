#![cfg(test)]

use super::{ADMIN, Json, Ordering, empty_config, object, register, rstest, send, state_for};
use crate::app::inference::{evals::tests::capture, router_completion::tests::state_from};
use betterlite_http_fixture::{reply::reply, server::serve};
use std::{collections::BTreeMap, time::Duration};

#[tokio::test]
async fn auto_router_preview_behaviors() {
    let verdict = r#"{"model":"jev-latest","answers":{"tier":{"type":"choice","choice":"MEDIUM","confidence":0.9,"probabilities":{"SIMPLE":0.1,"MEDIUM":0.9}}},"usage":{"input_tokens":30,"output_tokens":1}}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], verdict);
    let provider = serve(answer, Duration::ZERO).unwrap();
    let environment = BTreeMap::from([
        ("TYPESAFE_API_KEY".to_owned(), "sk-typesafe".to_owned()),
        (
            "TYPESAFE_API_BASE".to_owned(),
            format!("http://{}", provider.address),
        ),
    ]);
    let state = state_from("", &environment);
    let judge = register(&state, false).await;
    let config = r#"{"classifier_type":"jev","jev_classifier_config":{"model":"jev-latest"},"tiers":{"SIMPLE":"small","MEDIUM":"large"}}"#;
    let (status, response) = send(&state, ADMIN, config).await;
    assert_eq!(status, 200, "{response:?}");
    let sent = capture(provider).await.unwrap();
    assert_eq!(sent.line, "POST /v1/systemone HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-typesafe")
    );
    assert!(sent.body.contains("what is 2+2"));
    assert_eq!(response["routed_model"], Json::Text("large".to_owned()));
    let decision = object(response.get("routing_decision")).unwrap();
    assert_eq!(decision["tier"], Json::Text("MEDIUM".to_owned()));
    assert_eq!(decision["cause"], Json::Text("jev_classifier".to_owned()));
    assert_eq!(judge.calls.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::missing_key("{}", 400)]
#[case::inline_destination(r#"{"api_base":"https://untrusted.invalid","api_key":"fixture"}"#, 422)]
#[tokio::test]
async fn auto_router_preview_boundaries(#[case] connection: &str, #[case] expected: u16) {
    let state = state_for(&empty_config());
    let judge = register(&state, false).await;
    let config = format!(
        r#"{{"classifier_type":"jev","jev_classifier_config":{connection},"tiers":{{"SIMPLE":"small","MEDIUM":"large"}}}}"#
    );
    let (status, response) = send(&state, ADMIN, &config).await;
    assert_eq!(status, expected);
    assert_eq!(judge.calls.load(Ordering::Relaxed), 0);
    if status == 400 {
        let detail = object(response.get("detail")).unwrap();
        let message = "Could not route this prompt: jev_classifier_config.api_key or TYPESAFE_API_KEY is required for classifier_type 'jev'";
        assert_eq!(detail["error"], Json::Text(message.to_owned()));
    } else {
        let issues: Json = serde_json::from_str(r#"[{"type":"value_error","loc":["body","complexity_router_config","jev_classifier_config","api_base"],"msg":"Invalid classifier settings"}]"#).unwrap();
        assert_eq!(response["detail"], issues);
    }
}
