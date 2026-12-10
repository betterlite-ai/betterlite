#![cfg(test)]

use axum::http::StatusCode;
use betterlite_core::agents::card::AgentCard;
use betterlite_core::agents::json::AgentJson;
use rstest::rstest;

use super::build_merged_agent_card;
use super::merged_agent_card;

const PROXY_BASE: &str = "https://proxy.example.com";

fn card(fields: &str) -> AgentCard {
    serde_json::from_str(fields).unwrap()
}

fn merged(fields: &str, agent_name: &str) -> AgentJson {
    let card = merged_agent_card(&card(fields), "agent-1", PROXY_BASE, agent_name).unwrap();
    serde_json::to_value(&card).unwrap()
}

fn text(value: &AgentJson, pointer: &str) -> String {
    value
        .pointer(pointer)
        .and_then(AgentJson::as_str)
        .unwrap()
        .to_owned()
}

#[rstest]
#[case("2.0")]
#[case("one")]
#[test]
fn an_unsupported_version_answers_the_litellm_message(#[case] version: &str) {
    let fields = format!(r#"{{"protocolVersion":"{version}","url":"http://upstream.test/"}}"#);
    let error =
        build_merged_agent_card(&card(&fields), "agent-1", PROXY_BASE, "agent-name").unwrap_err();
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        error.to_string(),
        format!("Unsupported protocolVersion '{version}'. Supported versions: 0.3, 1.0.")
    );
}

#[test]
fn a_full_semver_version_is_served_as_its_major_minor() {
    let value = merged(
        r#"{"protocolVersion":"0.3.0-rc1","url":"http://upstream.test/"}"#,
        "agent-name",
    );
    assert_eq!(text(&value, "/protocolVersion"), "0.3");
}

#[test]
fn a_missing_version_is_served_as_one_zero() {
    let value = merged(r#"{"url":"http://upstream.test/"}"#, "agent-name");
    assert_eq!(text(&value, "/protocolVersion"), "1.0");
}

#[test]
fn the_proxy_url_is_built_from_the_base_and_the_agent_id() {
    let value = merged(
        r#"{"protocolVersion":"1.0","url":"http://upstream.test/"}"#,
        "agent-name",
    );
    assert_eq!(
        text(&value, "/supportedInterfaces/0/url"),
        "https://proxy.example.com/a2a/agent-1"
    );
    assert_eq!(
        text(&value, "/supportedInterfaces/0/protocolBinding"),
        "JSONRPC"
    );
    assert_eq!(
        text(&value, "/supportedInterfaces/0/protocolVersion"),
        "1.0"
    );
}

#[rstest]
#[case(
    r#"{"protocolVersion":"1.0","name":"Card Agent","url":"http://upstream.test/"}"#,
    "Card Agent"
)]
#[case(
    r#"{"protocolVersion":"1.0","name":"","url":"http://upstream.test/"}"#,
    "agent-name"
)]
#[case(
    r#"{"protocolVersion":"1.0","url":"http://upstream.test/"}"#,
    "agent-name"
)]
#[test]
fn the_card_name_wins_and_an_empty_name_falls_back_to_the_agent_name(
    #[case] fields: &str,
    #[case] expected: &str,
) {
    let value = merged(fields, "agent-name");
    assert_eq!(text(&value, "/name"), expected);
}

#[test]
fn the_core_card_keeps_the_upstream_url_and_drops_supported_interfaces() {
    let core_card = build_merged_agent_card(
        &card(r#"{"protocolVersion":"1.0","name":"Card Agent","url":"http://upstream.test/"}"#),
        "agent-1",
        PROXY_BASE,
        "agent-name",
    )
    .unwrap();
    let value = serde_json::to_value(&core_card).unwrap();
    assert_eq!(text(&value, "/url"), "http://upstream.test/");
    assert!(value.get("supportedInterfaces").is_none());
    assert_eq!(text(&value, "/securitySchemes/LiteLLMKey/type"), "http");
    assert_eq!(text(&value, "/securitySchemes/LiteLLMKey/scheme"), "bearer");
    assert_eq!(text(&value, "/provider/url"), PROXY_BASE);
}
