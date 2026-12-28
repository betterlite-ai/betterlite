use axum::http::{Method, StatusCode};
use betterlite_a2a::version_convert::JsonObject;

use super::support::{CARD, Harness, PROXY_URL, agent, json, request};
use crate::agent_endpoints::a2a_routes::card::point_first_interface;

const FULL_CARD: &str = r#"{"name":"helper","description":"d","version":"1","url":"http://agent.test/a2a","capabilities":{},"defaultInputModes":["text"],"defaultOutputModes":["text"],"skills":[]}"#;

#[tokio::test]
async fn card_unknown_agent_answers_404() {
    let harness = Harness::new(None);
    let (status, answer) = harness.answer(request(Method::GET, CARD, "", &[])).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(answer, json(r#"{"detail":"Agent 'agent-1' not found"}"#));
}

#[tokio::test]
async fn card_denied_access_answers_403() {
    let mut harness = Harness::with_agent();
    harness.allowed = false;
    let (status, answer) = harness.answer(request(Method::GET, CARD, "", &[])).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let detail =
        "Agent 'agent-1' is not allowed for your key/team. Contact proxy admin for access.";
    assert_eq!(answer["detail"], json(&format!("\"{detail}\"")));
}

#[tokio::test]
async fn card_missing_card_answers_404() {
    let harness = Harness::new(Some(agent("{}", "")));
    let (status, answer) = harness.answer(request(Method::GET, CARD, "", &[])).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let expected = r#"{"detail":"Agent 'agent-1' has no agent card configured"}"#;
    assert_eq!(answer, json(expected));
}

#[tokio::test]
async fn card_points_its_url_at_the_proxy() {
    let card = r#"{"name":"helper","url":"http://agent.test/a2a","protocolVersion":"0.3"}"#;
    let harness = Harness::new(Some(agent(card, "")));
    let (status, answer) = harness.answer(request(Method::GET, CARD, "", &[])).await;
    assert_eq!(status, StatusCode::OK);
    let expected = format!(r#"{{"name":"helper","url":"{PROXY_URL}","protocolVersion":"0.3"}}"#);
    assert_eq!(answer, json(&expected));
}

#[tokio::test]
async fn card_converts_to_the_version_the_caller_asks_for() {
    let harness = Harness::new(Some(agent(FULL_CARD, "")));
    let headers = [("a2a-version", "1.0")];
    let (status, answer) = harness
        .answer(request(Method::GET, CARD, "", &headers))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answer["supportedInterfaces"][0]["url"],
        json(&format!("\"{PROXY_URL}\""))
    );
    assert!(answer.get("url").is_none(), "{answer}");
}

#[tokio::test]
async fn card_stays_at_03_without_a_version_signal() {
    let harness = Harness::new(Some(agent(FULL_CARD, "")));
    let (status, answer) = harness.answer(request(Method::GET, CARD, "", &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["url"], json(&format!("\"{PROXY_URL}\"")));
    assert!(answer.get("supportedInterfaces").is_none(), "{answer}");
}

#[test]
fn card_first_interface_takes_the_proxy_url() {
    let mut card: JsonObject = serde_json::from_str(
        r#"{"supportedInterfaces":[{"url":"http://agent.test/a2a"},{"url":"http://agent.test/grpc"}]}"#,
    )
    .unwrap();
    point_first_interface(&mut card, PROXY_URL);
    let expected: JsonObject = serde_json::from_str(&format!(
        r#"{{"supportedInterfaces":[{{"url":"{PROXY_URL}"}},{{"url":"http://agent.test/grpc"}}]}}"#
    ))
    .unwrap();
    assert_eq!(card, expected);
}
