use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::support::json;
use crate::bedrock_llm_route::{
    AGENT_RUNTIME_ROUTES, agent_runtime_disabled, is_agent_runtime_route,
};

fn settings(value: JsonValue) -> BTreeMap<String, JsonValue> {
    let mut general = BTreeMap::new();
    general.insert(
        String::from("disable_bedrock_agent_runtime_passthrough"),
        value,
    );
    general
}

#[test]
fn the_fragment_list_is_lite_llms_list_in_order() {
    assert_eq!(
        AGENT_RUNTIME_ROUTES,
        [
            "agents/",
            "knowledgebases/",
            "flows/",
            "retrieveAndGenerate/",
            "rerank/",
            "generateQuery/",
            "optimize-prompt/",
        ]
    );
}

#[rstest]
#[case::agents("agents/")]
#[case::knowledgebases("knowledgebases/")]
#[case::flows("flows/")]
#[case::retrieve_and_generate("retrieveAndGenerate/")]
#[case::rerank("rerank/")]
#[case::generate_query("generateQuery/")]
#[case::optimize_prompt("optimize-prompt/")]
#[test]
fn every_fragment_anywhere_marks_an_agent_runtime_route(#[case] fragment: &str) {
    let endpoint = format!("/model/test-model/{fragment}request");
    assert!(is_agent_runtime_route(&endpoint), "{endpoint}");
}

#[test]
fn a_plain_model_endpoint_is_not_an_agent_runtime_route() {
    assert!(!is_agent_runtime_route(
        "/model/anthropic.claude-3-5-sonnet-20240620-v1:0/converse"
    ));
}

#[test]
fn the_fragment_match_is_case_sensitive() {
    assert!(!is_agent_runtime_route("/model/test-model/Agents/agent-id"));
    assert!(!is_agent_runtime_route("/model/test-model/FLOWS/flow-id"));
}

#[test]
fn a_fragment_inside_the_model_id_counts() {
    assert!(is_agent_runtime_route("/model/my-flows/model/invoke"));
}

#[rstest]
#[case::bool_true("true", true)]
#[case::string_true(r#""true""#, true)]
#[case::string_true_padded(r#""  TrUe  ""#, true)]
#[case::bool_false("false", false)]
#[case::string_false(r#""false""#, false)]
#[case::string_yes(r#""yes""#, false)]
#[case::empty_string(r#""""#, false)]
#[case::number_one("1", false)]
#[case::null("null", false)]
#[case::empty_array("[]", false)]
#[case::empty_object("{}", false)]
#[test]
fn only_the_bool_true_and_the_string_true_disable_the_passthrough(
    #[case] raw: &str,
    #[case] disabled: bool,
) {
    assert_eq!(
        agent_runtime_disabled(&settings(json(raw))),
        disabled,
        "{raw}"
    );
}

#[test]
fn a_missing_setting_does_not_disable_the_passthrough() {
    assert!(!agent_runtime_disabled(&BTreeMap::new()));
}
