use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::{JSON_HEADERS, table_routing, upstream};
use crate::app::inference::router_completion::tests::install_router;
use crate::messages_call::outcome::MessagesOutcome;
use crate::routes::tests::state_for;

const CONFIG: &str = "model_list:
  - model_name: gemini-group
    litellm_params:
      model: gemini/gemini-2.5-flash
      api_key: sk-deployment
";
const RESULT: &str = r#"{"id":"job-1","status":"completed"}"#;

#[rstest]
#[case::create(
    "acreate_interaction",
    r#"{"agent":"research","input":"hi","custom_llm_provider":"gemini","litellm_call_id":"route-call"}"#,
    "POST /v1beta/interactions"
)]
#[case::get(
    "aget_interaction",
    r#"{"interaction_id":"job-1","custom_llm_provider":"gemini","litellm_call_id":"route-call"}"#,
    "GET /v1beta/interactions/job-1"
)]
#[case::delete(
    "adelete_interaction",
    r#"{"interaction_id":"job-1","custom_llm_provider":"gemini","litellm_call_id":"route-call"}"#,
    "DELETE /v1beta/interactions/job-1"
)]
#[case::cancel(
    "acancel_interaction",
    r#"{"interaction_id":"job-1","custom_llm_provider":"gemini","litellm_call_id":"route-call"}"#,
    "POST /v1beta/interactions/job-1:cancel"
)]
#[tokio::test]
async fn interaction_route_uses_its_call_type(
    #[case] route: &'static str,
    #[case] body: &str,
    #[case] target: &str,
) {
    let mock = upstream("200 OK", &JSON_HEADERS, RESULT);
    let lookup = BTreeMap::from([
        ("GEMINI_API_KEY".to_owned(), "sk-direct".to_owned()),
        (
            "GEMINI_API_BASE".to_owned(),
            format!("http://{}", mock.address),
        ),
    ]);
    let state = state_for(&ConfigLoader { lookup }.load(CONFIG).unwrap());
    assert!(install_router(&state, false));
    let routing = table_routing(route, &state);
    let data = serde_json::from_str(body).unwrap();
    let outcome = routing.route_call(data, false, None).await.unwrap();
    let MessagesOutcome::Message { body, hidden } = outcome else {
        panic!("a JSON interaction answer is a message");
    };
    assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("job-1"));
    assert!(!body.contains_key("_hidden_params"));
    assert_eq!(
        hidden.get("litellm_call_id").and_then(JsonValue::as_str),
        Some("route-call")
    );
    assert_eq!(mock.finish().unwrap().line, format!("{target} HTTP/1.1"));
}

#[rstest]
#[case::create("acreate_interaction")]
#[case::get("aget_interaction")]
#[case::delete("adelete_interaction")]
#[case::cancel("acancel_interaction")]
fn interaction_call_types_are_rows_of_the_table(#[case] name: &str) {
    assert!(super::super::TABLE_CALL_TYPES.contains(&(name, name)));
}
