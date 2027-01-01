use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{Fixture, bare_request, parse, state};
use crate::logging_state::LoggingState;
use crate::logging_success::prepare::prepare;
use crate::logging_success::recognized::is_recognized_call_type;
use crate::logging_success::types::SuccessResult;

const IMAGE: &str = r#"{"created": 1, "data": [{"url": "https://images.example/1.png"}],
  "_hidden_params": {"response_cost": 0.04, "model_id": "deployment-7", "api_base": "https://api.openai.com/v1"}}"#;

fn logged(result: SuccessResult) -> (Fixture, LoggingState) {
    let fixture = Fixture::new();
    let mut log = state(Some(false));
    "aimage_generation".clone_into(&mut log.call_type);
    prepare(&fixture.handler(), &mut log, &bare_request(result)).unwrap();
    (fixture, log)
}

fn hidden_params(log: &LoggingState) -> Option<&Json> {
    match log.litellm_params.get("metadata") {
        Some(Json::Object(metadata)) => metadata.get("hidden_params"),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

#[rstest]
#[case::image_generation("aimage_generation")]
#[case::transcription("atranscription")]
#[case::unknown_call_type("not_a_call")]
fn typed_result_is_recognized_for_every_call_type(#[case] call_type: &str) {
    let result = SuccessResult::Typed(parse(IMAGE));
    assert!(is_recognized_call_type(&result, call_type));
}

#[test]
fn typed_result_builds_a_payload_and_takes_its_hidden_cost() {
    let (fixture, log) = logged(SuccessResult::Typed(parse(IMAGE)));
    assert_eq!(fixture.builder.builds(), 1);
    assert_eq!(
        log.model_call_details.get("response_cost"),
        Some(&parse("0.04"))
    );
}

#[test]
fn typed_result_hands_its_model_id_and_api_base_to_the_payload_hidden_params() {
    let (_fixture, log) = logged(SuccessResult::Typed(parse(IMAGE)));
    let Some(Json::Object(hidden)) = hidden_params(&log) else {
        panic!("a typed result's hidden params reach the metadata");
    };
    assert_eq!(
        hidden.get("model_id"),
        Some(&Json::Text("deployment-7".to_owned()))
    );
    assert_eq!(
        hidden.get("api_base"),
        Some(&Json::Text("https://api.openai.com/v1".to_owned()))
    );
}

// DeleteResponseResult is a pydantic model LiteLLM neither recognizes nor reads as a dict
#[rstest]
#[case::async_delete("adelete_responses")]
#[case::sync_delete("delete_responses")]
fn delete_result_builds_no_standard_payload(#[case] call_type: &str) {
    let fixture = Fixture::new();
    let mut log = state(Some(false));
    call_type.clone_into(&mut log.call_type);
    let deleted = parse(r#"{"id": "resp_1", "object": "response", "deleted": true}"#);
    let request = bare_request(SuccessResult::Other(deleted));
    prepare(&fixture.handler(), &mut log, &request).unwrap();
    assert_eq!(fixture.builder.builds(), 0);
    assert!(
        !log.model_call_details
            .contains_key("standard_logging_object")
    );
    assert_eq!(
        log.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}

#[test]
fn typed_json_logged_as_other_builds_no_hidden_params() {
    let (fixture, log) = logged(SuccessResult::Other(parse(IMAGE)));
    assert_eq!(fixture.builder.builds(), 1);
    assert!(hidden_params(&log).is_none());
    assert_eq!(
        log.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}
