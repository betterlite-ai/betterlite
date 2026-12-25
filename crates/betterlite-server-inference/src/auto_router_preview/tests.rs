#![cfg(test)]

use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use rstest::rstest;

use super::RoutingTest;

// wire_body: messages, system and tools reach the hook as sent, beside the slots the serving path starts from
#[rstest]
#[case::prompt(
    r#"{"prompt": "hi", "complexity_router_config": {}}"#,
    r#"{"messages": [{"role": "user", "content": "hi"}], "metadata": {}, "proxy_server_request": {"body": null}}"#
)]
#[case::system_text(
    r#"{"messages": [{"role": "user", "content": "hi"}], "system": "be brief", "complexity_router_config": {}}"#,
    r#"{"messages": [{"role": "user", "content": "hi"}], "system": "be brief", "metadata": {}, "proxy_server_request": {"body": null}}"#
)]
#[case::system_blocks_and_tools(
    r#"{"messages": [{"role": "user", "content": "hi"}], "system": [{"type": "text", "text": "be brief"}], "tools": [{"name": "Bash"}], "complexity_router_config": {}}"#,
    r#"{"messages": [{"role": "user", "content": "hi"}], "system": [{"type": "text", "text": "be brief"}], "tools": [{"name": "Bash"}], "metadata": {}, "proxy_server_request": {"body": null}}"#
)]
fn auto_router_preview_behaviors(#[case] body: &str, #[case] kwargs: &str) {
    let test: RoutingTest = serde_json::from_str(body).unwrap();
    let messages = test.messages().unwrap();
    let expected: JsonObject = serde_json::from_str(kwargs).unwrap();
    assert_eq!(test.request_kwargs(&messages), expected);
}

// _resolve_saved_routing_test: a missing or blocked deployment, another team's router, and the name the access check reads
#[rstest]
#[case::missing(None, false, Err("Saved auto router is unavailable"))]
#[case::blocked(
    Some(r#"{"blocked": true, "team_id": "team-a"}"#),
    true,
    Err("Saved auto router is unavailable")
)]
#[case::foreign_team(
    Some(r#"{"blocked": false, "team_id": "team-b"}"#),
    false,
    Err("Saved auto router belongs to a different team")
)]
#[case::no_team(
    Some("{}"),
    false,
    Err("Saved auto router belongs to a different team")
)]
#[case::admin_any_team(Some(r#"{"team_id": "team-b"}"#), true, Ok("saved-router"))]
#[case::own_team(Some(r#"{"team_id": "team-a"}"#), false, Ok("saved-router"))]
#[case::public_name(
    Some(r#"{"team_id": "team-a", "team_public_model_name": "public-router"}"#),
    false,
    Ok("public-router")
)]
fn auto_router_preview_boundaries(
    #[case] model_info: Option<&str>,
    #[case] admin: bool,
    #[case] expected: Result<&str, &str>,
) {
    let body = r#"{"prompt": "hi", "complexity_router_config": {}, "team_id": "team-a"}"#;
    let test: RoutingTest = serde_json::from_str(body).unwrap();
    let saved = model_info.map(|info| DeploymentSpec {
        model_name: "saved-router".to_owned(),
        litellm_params: JsonObject::new(),
        model_info: serde_json::from_str(info).unwrap(),
        extra: JsonObject::new(),
    });
    let named = test.saved_name(saved.as_ref(), admin);
    let refusal = named.map_err(|error| error.to_string());
    assert_eq!(refusal, expected.map_err(str::to_owned));
}
