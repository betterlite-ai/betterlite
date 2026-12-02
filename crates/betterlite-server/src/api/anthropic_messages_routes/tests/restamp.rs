use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::support::message_body;
use crate::api::anthropic_messages_routes::restamp::override_model;

#[rstest]
#[case::ordinary("{}", "alias", "alias")]
#[case::selected(r#"{"azure_model_router_selected_model":"chat"}"#, "alias", "upstream")]
#[case::empty_selection(r#"{"azure_model_router_selected_model":""}"#, "alias", "alias")]
#[case::null_selection(r#"{"azure_model_router_selected_model":null}"#, "alias", "alias")]
#[case::deployment(r#"{"litellm_model_name":"azure/model_router"}"#, "alias", "upstream")]
#[case::hidden_model(r#"{"model":"azure/model-router"}"#, "alias", "upstream")]
#[case::client_model("{}", "azure/model_router", "upstream")]
#[case::deployment_priority(
    r#"{"litellm_model_name":"chat","model":"azure/model_router"}"#,
    "alias",
    "alias"
)]
#[case::empty_deployment(
    r#"{"litellm_model_name":"","model":"azure/model_router"}"#,
    "alias",
    "upstream"
)]
#[case::null_deployment(
    r#"{"litellm_model_name":null,"model":"azure/model_router"}"#,
    "alias",
    "upstream"
)]
#[case::absent_winner(r#"{"fastest_response_batch_completion":true}"#, "alias", "upstream")]
#[case::empty_winner(r#"{"fastest_response_batch_completion":true,"additional_headers":{"x-litellm-model-group":""}}"#, "alias", "upstream")]
#[case::winner(r#"{"fastest_response_batch_completion":true,"additional_headers":{"x-litellm-model-group":"winner"}}"#, "alias", "winner")]
#[case::fallback(
    r#"{"additional_headers":{"x-litellm-attempted-fallbacks":1}}"#,
    "alias",
    "upstream"
)]
#[case::zero_fallbacks(
    r#"{"additional_headers":{"x-litellm-attempted-fallbacks":0}}"#,
    "alias",
    "alias"
)]
#[case::negative_fallbacks(
    r#"{"additional_headers":{"x-litellm-attempted-fallbacks":-1}}"#,
    "alias",
    "alias"
)]
#[case::empty_client("{}", "", "upstream")]
fn hidden_metadata_controls_restamping(
    #[case] encoded: &str,
    #[case] client: &str,
    #[case] expected: &str,
) {
    let hidden: JsonMap = serde_json::from_str(encoded).unwrap();
    let mut body = message_body("upstream");
    override_model(&mut body, &hidden, &JsonMap::new(), Some(client));
    assert_eq!(body["model"], expected);
}

#[rstest]
#[case::null("null", "alias")]
#[case::false_flag("false", "alias")]
#[case::true_flag("true", "winner")]
#[case::zero("0", "alias")]
#[case::positive("1", "winner")]
#[case::negative("-1", "winner")]
#[case::empty_string(r#""""#, "alias")]
#[case::string(r#""enabled""#, "winner")]
#[case::empty_list("[]", "alias")]
#[case::list("[1]", "winner")]
#[case::empty_object("{}", "alias")]
#[case::object(r#"{"enabled":true}"#, "winner")]
fn fastest_response_selects_the_winner(#[case] encoded: &str, #[case] expected: &str) {
    let mut hidden: JsonMap =
        serde_json::from_str(r#"{"additional_headers":{"x-litellm-model-group":"winner"}}"#)
            .unwrap();
    hidden.insert(
        "fastest_response_batch_completion".to_owned(),
        serde_json::from_str(encoded).unwrap(),
    );
    let mut body = message_body("upstream");
    override_model(&mut body, &hidden, &JsonMap::new(), Some("alias"));
    assert_eq!(body["model"], expected);
}
