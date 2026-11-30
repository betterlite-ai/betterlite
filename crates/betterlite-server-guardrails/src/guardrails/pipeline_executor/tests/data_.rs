use std::collections::BTreeMap;
use std::iter::once;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, ModifyResponseFailure};
use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::pipeline::{PipelineAction, StepOutcome};
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Number;

use super::support::{object, step, text};
use crate::guardrails::pipeline_executor::data::{
    RECORDS_KEY, SharedInformation, action_for_outcome, allow_result, append_guardrail_information,
    carry_guardrail_records, extract_error_message, metadata_key, policy_json, policy_object,
    recorded_guardrail_information, response_data, restore_request_guardrails, set_step_guardrails,
};
use crate::guardrails::pipeline_executor::error::PipelineExecError;

fn with_metadata(entries: Vec<(&str, GuardrailValue)>) -> RequestData {
    RequestData::from([("metadata".to_owned(), object(entries))])
}

fn with_records(entries: Vec<GuardrailValue>) -> RequestData {
    with_metadata(vec![(RECORDS_KEY, GuardrailValue::Array(entries))])
}

fn metadata_records(data: &RequestData) -> Option<&GuardrailValue> {
    let Some(GuardrailValue::Object(metadata)) = data.get("metadata") else {
        return None;
    };
    metadata.get(RECORDS_KEY)
}

fn http(status: u16, detail: &str) -> GuardrailFailure {
    GuardrailFailure::Http {
        status,
        detail: detail.to_owned(),
    }
}

#[test]
fn data_metadata_key_prefers_the_litellm_bucket() {
    let mut data = with_metadata(Vec::new());
    assert_eq!(metadata_key(&data), "metadata");
    data.insert("litellm_metadata".to_owned(), text("not an object"));
    assert_eq!(metadata_key(&data), "litellm_metadata");
}

#[test]
fn data_recorded_information_reads_only_a_list() {
    assert!(recorded_guardrail_information(&RequestData::new()).is_empty());
    let mut not_an_object = RequestData::new();
    not_an_object.insert("metadata".to_owned(), text("flat"));
    assert!(recorded_guardrail_information(&not_an_object).is_empty());
    assert!(recorded_guardrail_information(&with_metadata(Vec::new())).is_empty());
    let not_a_list = with_metadata(vec![(RECORDS_KEY, text("flat"))]);
    assert!(recorded_guardrail_information(&not_a_list).is_empty());
    let listed = with_records(vec![text("first")]);
    assert_eq!(recorded_guardrail_information(&listed), [text("first")]);
}

#[test]
fn data_recorded_information_reads_the_litellm_bucket_when_present() {
    let mut data = with_records(vec![text("from_metadata")]);
    data.insert(
        "litellm_metadata".to_owned(),
        object(vec![(
            RECORDS_KEY,
            GuardrailValue::Array(vec![text("from_litellm")]),
        )]),
    );
    assert_eq!(
        recorded_guardrail_information(&data),
        [text("from_litellm")]
    );
}

#[test]
fn data_append_creates_the_bucket_and_the_list() {
    let mut data = RequestData::new();
    append_guardrail_information(&mut data, &[text("first")]);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first")]))
    );
}

#[test]
fn data_append_extends_an_existing_list() {
    let mut data = with_records(vec![text("first")]);
    append_guardrail_information(&mut data, &[text("second"), text("third")]);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![
            text("first"),
            text("second"),
            text("third")
        ]))
    );
}

#[test]
fn data_append_replaces_a_value_that_is_not_a_list() {
    let mut data = with_metadata(vec![(RECORDS_KEY, text("flat"))]);
    append_guardrail_information(&mut data, &[text("first")]);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first")]))
    );
}

#[test]
fn data_append_replaces_a_bucket_that_is_not_an_object() {
    let mut data = RequestData::from([("metadata".to_owned(), text("flat"))]);
    append_guardrail_information(&mut data, &[text("first")]);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first")]))
    );
}

#[test]
fn data_append_does_nothing_without_entries() {
    let mut data = RequestData::new();
    append_guardrail_information(&mut data, &[]);
    assert!(data.is_empty());
}

#[test]
fn data_append_writes_the_litellm_bucket_when_the_data_has_it() {
    let mut data = RequestData::from([("litellm_metadata".to_owned(), object(Vec::new()))]);
    append_guardrail_information(&mut data, &[text("first")]);
    assert_eq!(data.get("metadata"), None);
    let Some(GuardrailValue::Object(bucket)) = data.get("litellm_metadata") else {
        panic!("the litellm bucket");
    };
    assert_eq!(
        bucket.get(RECORDS_KEY),
        Some(&GuardrailValue::Array(vec![text("first")]))
    );
}

#[test]
fn data_carry_appends_only_the_missing_entries() {
    let mut data = with_records(vec![text("first")]);
    let mut working = data.clone();
    append_guardrail_information(&mut working, &[text("second")]);
    carry_guardrail_records(&working, &mut data);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first"), text("second")]))
    );
}

#[test]
fn data_carry_leaves_a_shared_list_alone() {
    let mut data = with_records(vec![text("first"), text("second")]);
    let working = data.clone();
    carry_guardrail_records(&working, &mut data);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first"), text("second")]))
    );
}

#[test]
fn data_carry_does_nothing_when_the_working_data_has_no_records() {
    let mut data = with_records(vec![text("first")]);
    let working = RequestData::from([("messages".to_owned(), text("live"))]);
    carry_guardrail_records(&working, &mut data);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first")]))
    );
}

#[test]
fn data_restore_returns_the_working_data_when_its_metadata_is_not_a_map() {
    let working = RequestData::from([("metadata".to_owned(), text("flat"))]);
    let request = with_records(vec![text("first")]);
    assert_eq!(restore_request_guardrails(&working, &request), working);
}

#[test]
fn data_restore_puts_the_request_list_back() {
    let working = with_metadata(vec![
        ("guardrails", GuardrailValue::Array(vec![text("step")])),
        ("kept", text("yes")),
    ]);
    let request = with_metadata(vec![
        ("guardrails", GuardrailValue::Array(vec![text("own")])),
        ("dropped", text("no")),
    ]);
    let restored = restore_request_guardrails(&working, &request);
    assert_eq!(
        restored,
        with_metadata(vec![
            ("kept", text("yes")),
            ("guardrails", GuardrailValue::Array(vec![text("own")])),
        ])
    );
}

#[test]
fn data_restore_drops_the_override_when_the_request_had_no_metadata() {
    let mut working = with_metadata(vec![(
        "guardrails",
        GuardrailValue::Array(vec![text("step")]),
    )]);
    working.insert("messages".to_owned(), text("live"));
    let request = RequestData::from([("messages".to_owned(), text("live"))]);
    assert_eq!(restore_request_guardrails(&working, &request), request);
}

#[test]
fn data_restore_keeps_an_empty_metadata_when_the_request_had_a_map() {
    let working = with_metadata(vec![(
        "guardrails",
        GuardrailValue::Array(vec![text("step")]),
    )]);
    let request = with_metadata(Vec::new());
    let restored = restore_request_guardrails(&working, &request);
    assert_eq!(restored, with_metadata(Vec::new()));
}

#[rstest]
#[case::no_metadata(None, None)]
#[case::null_list(
    Some(GuardrailValue::Null),
    Some(GuardrailValue::Object(BTreeMap::new()))
)]
fn data_restore_treats_a_null_list_as_absent(
    #[case] request_list: Option<GuardrailValue>,
    #[case] expected_metadata: Option<GuardrailValue>,
) {
    let working = with_metadata(vec![(
        "guardrails",
        GuardrailValue::Array(vec![text("step")]),
    )]);
    let request = request_list.map_or_else(
        || RequestData::from([("messages".to_owned(), text("live"))]),
        |value| with_metadata(vec![("guardrails", value)]),
    );
    let mut expected = working.clone();
    match expected_metadata {
        Some(metadata) => {
            expected.insert("metadata".to_owned(), metadata);
        }
        None => {
            expected.remove("metadata");
        }
    }
    assert_eq!(restore_request_guardrails(&working, &request), expected);
}

#[test]
fn data_restore_keeps_an_empty_request_list() {
    let working = with_metadata(vec![(
        "guardrails",
        GuardrailValue::Array(vec![text("step")]),
    )]);
    let request = with_metadata(vec![("guardrails", GuardrailValue::Array(Vec::new()))]);
    assert_eq!(restore_request_guardrails(&working, &request), request);
}

#[test]
fn data_allow_result_is_none_when_the_working_data_matches() {
    let data = RequestData::from([("messages".to_owned(), text("live"))]);
    let result = allow_result(Vec::new(), &data, &data);
    assert_eq!(result.terminal_action, PipelineAction::Allow);
    assert_eq!(result.modified_data, None);
    assert_eq!(result.error_message, None);
    assert!(result.original_exception.is_none());
}

#[test]
fn data_allow_result_reports_the_restored_metadata() {
    let working = with_metadata(vec![
        ("guardrails", GuardrailValue::Array(vec![text("step")])),
        ("kept", text("yes")),
    ]);
    let request = with_metadata(vec![("kept", text("yes"))]);
    let unchanged = allow_result(Vec::new(), &working, &request);
    assert_eq!(unchanged.modified_data, None);
    let request_with_list = with_metadata(vec![(
        "guardrails",
        GuardrailValue::Array(vec![text("own")]),
    )]);
    let restored = allow_result(Vec::new(), &working, &request_with_list);
    let Some(JsonValue::Object(modified)) = restored.modified_data else {
        panic!("the restored metadata");
    };
    let Some(JsonValue::Object(metadata)) = modified.get("metadata") else {
        panic!("the metadata object");
    };
    assert_eq!(
        metadata.get("guardrails"),
        Some(&JsonValue::Array(vec![JsonValue::String("own".to_owned())]))
    );
    assert_eq!(
        metadata.get("kept"),
        Some(&JsonValue::String("yes".to_owned()))
    );
}

#[rstest]
#[case(PipelineAction::Next, StepOutcome::Pass, PipelineAction::Next)]
#[case(PipelineAction::Block, StepOutcome::Fail, PipelineAction::Block)]
#[case(
    PipelineAction::ModifyResponse,
    StepOutcome::Fail,
    PipelineAction::ModifyResponse
)]
fn data_action_for_outcome_maps_pass_and_fail(
    #[case] configured: PipelineAction,
    #[case] outcome: StepOutcome,
    #[case] expected: PipelineAction,
) {
    let mut pipeline_step = step("pii");
    if outcome == StepOutcome::Pass {
        pipeline_step.on_pass = configured;
    } else {
        pipeline_step.on_fail = configured;
    }
    assert_eq!(action_for_outcome(&pipeline_step, outcome), expected);
}

#[rstest]
#[case::without_on_error(None, PipelineAction::Block)]
#[case::with_on_error(Some(PipelineAction::ModifyResponse), PipelineAction::ModifyResponse)]
fn data_action_for_outcome_routes_an_error(
    #[case] on_error: Option<PipelineAction>,
    #[case] expected: PipelineAction,
) {
    let mut pipeline_step = step("pii");
    pipeline_step.on_error = on_error;
    assert_eq!(
        action_for_outcome(&pipeline_step, StepOutcome::Error),
        expected
    );
}

#[test]
fn data_extract_message_uses_a_modify_message() {
    let failure = GuardrailFailure::ModifyResponse(Box::new(ModifyResponseFailure {
        message: "blocked".to_owned(),
        model: "test".to_owned(),
        request_data: BTreeMap::new(),
        guardrail_name: None,
        detection_info: BTreeMap::new(),
        original_response: None,
    }));
    assert_eq!(extract_error_message(&failure), "blocked");
}

#[test]
fn data_extract_message_reads_the_http_detail() {
    assert_eq!(extract_error_message(&http(400, "denied")), "denied");
}

#[test]
fn data_extract_message_keeps_the_empty_http_status() {
    assert_eq!(extract_error_message(&http(400, "")), "400: ");
    let empty = GuardrailFailure::HttpObject {
        status: 403,
        detail: IndexMap::default(),
    };
    assert_eq!(extract_error_message(&empty), "403: {}");
}

#[test]
fn data_extract_message_renders_a_dict_detail_as_json() {
    let object = GuardrailFailure::HttpObject {
        status: 400,
        detail: once(("key".to_owned(), text("value"))).collect(),
    };
    assert_eq!(extract_error_message(&object), r#"{"key":"value"}"#);
}

#[test]
fn data_extract_message_falls_back_to_the_failure_text() {
    assert_eq!(
        extract_error_message(&GuardrailFailure::Other("boom".to_owned())),
        "boom"
    );
    let raised = GuardrailFailure::GuardrailRaised {
        guardrail_name: Some("pii".to_owned()),
        message: "blocked".to_owned(),
        wrap_default_message: false,
        status_code: 400,
        blocked_content: true,
    };
    assert_eq!(extract_error_message(&raised), "blocked");
}

#[test]
fn data_set_step_guardrails_overrides_the_list_and_keeps_the_rest() {
    let mut data = with_metadata(vec![
        ("guardrails", GuardrailValue::Array(vec![text("own")])),
        ("kept", text("yes")),
    ]);
    set_step_guardrails(&mut data, "pii").unwrap();
    assert_eq!(
        data,
        with_metadata(vec![
            ("guardrails", GuardrailValue::Array(vec![text("pii")])),
            ("kept", text("yes")),
        ])
    );
}

#[test]
fn data_set_step_guardrails_creates_the_metadata() {
    let mut data = RequestData::from([("messages".to_owned(), text("live"))]);
    set_step_guardrails(&mut data, "pii").unwrap();
    let mut expected = RequestData::from([("messages".to_owned(), text("live"))]);
    expected.insert(
        "metadata".to_owned(),
        object(vec![(
            "guardrails",
            GuardrailValue::Array(vec![text("pii")]),
        )]),
    );
    assert_eq!(data, expected);
}

#[test]
fn data_set_step_guardrails_rejects_a_metadata_that_is_not_an_object() {
    let mut data = RequestData::from([("metadata".to_owned(), text("flat"))]);
    let error = set_step_guardrails(&mut data, "pii").unwrap_err();
    assert!(matches!(error, PipelineExecError::MetadataNotObject));
    assert_eq!(data.get("metadata"), Some(&text("flat")));
}

#[test]
fn data_response_data_reads_absent_and_null_as_none() {
    assert_eq!(response_data(&RequestData::new()), None);
    let null = RequestData::from([("response".to_owned(), GuardrailValue::Null)]);
    assert_eq!(response_data(&null), None);
    let text_response = RequestData::from([("response".to_owned(), text("kept"))]);
    assert_eq!(response_data(&text_response), Some(text("kept")));
}

#[test]
fn data_policy_json_covers_every_value() {
    assert_eq!(policy_json(&GuardrailValue::Null), JsonValue::Null);
    assert_eq!(
        policy_json(&GuardrailValue::Boolean(true)),
        JsonValue::Bool(true)
    );
    assert_eq!(
        policy_json(&GuardrailValue::SignedInteger(-2_i64)),
        JsonValue::Number(Number::from(-2_i64))
    );
    assert_eq!(
        policy_json(&GuardrailValue::UnsignedInteger(3_u64)),
        JsonValue::Number(Number::from(3_u64))
    );
    assert_eq!(
        policy_json(&GuardrailValue::Decimal(1.5_f64)),
        JsonValue::Number(Number::from_f64(1.5_f64).unwrap())
    );
    assert_eq!(
        policy_json(&GuardrailValue::Decimal(f64::NAN)),
        JsonValue::Null
    );
    assert_eq!(
        policy_json(&text("kept")),
        JsonValue::String("kept".to_owned())
    );
    assert_eq!(
        policy_json(&GuardrailValue::Array(vec![text("kept")])),
        JsonValue::Array(vec![JsonValue::String("kept".to_owned())])
    );
    assert_eq!(
        policy_json(&object(vec![("key", text("kept"))])),
        JsonValue::Object(BTreeMap::from([(
            "key".to_owned(),
            JsonValue::String("kept".to_owned())
        )]))
    );
}

#[test]
fn data_policy_object_maps_the_whole_request() {
    let data = RequestData::from([("model".to_owned(), text("test"))]);
    assert_eq!(
        policy_object(&data),
        JsonValue::Object(BTreeMap::from([(
            "model".to_owned(),
            JsonValue::String("test".to_owned())
        )]))
    );
}

#[test]
fn data_shared_information_writes_a_grown_list_back() {
    let mut data = with_records(vec![text("first")]);
    let mut working = data.clone();
    let mut shared = SharedInformation::at_entry(&data);
    append_guardrail_information(&mut working, &[text("second")]);
    shared.sync(&mut working, &mut data);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first"), text("second")]))
    );
}

#[test]
fn data_shared_information_writes_a_grown_request_list_back() {
    let mut data = with_records(vec![text("first")]);
    let mut working = data.clone();
    let mut shared = SharedInformation::at_entry(&data);
    append_guardrail_information(&mut data, &[text("second")]);
    shared.sync(&mut working, &mut data);
    assert_eq!(
        metadata_records(&working),
        Some(&GuardrailValue::Array(vec![text("first"), text("second")]))
    );
}

#[test]
fn data_shared_information_ignores_a_list_created_during_the_call() {
    let mut data = RequestData::from([("messages".to_owned(), text("live"))]);
    let mut working = data.clone();
    let mut shared = SharedInformation::at_entry(&data);
    append_guardrail_information(&mut working, &[text("first")]);
    shared.sync(&mut working, &mut data);
    assert_eq!(data.get("metadata"), None);
    assert_eq!(
        metadata_records(&working),
        Some(&GuardrailValue::Array(vec![text("first")]))
    );
}

#[test]
fn data_shared_information_ignores_a_replaced_list() {
    let mut data = with_records(vec![text("first")]);
    let mut working = with_records(vec![text("other")]);
    let mut shared = SharedInformation::at_entry(&data);
    shared.sync(&mut working, &mut data);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first")]))
    );
    assert_eq!(
        metadata_records(&working),
        Some(&GuardrailValue::Array(vec![text("other")]))
    );
}

#[test]
fn data_shared_information_writes_the_litellm_bucket() {
    let mut data = RequestData::from([(
        "litellm_metadata".to_owned(),
        object(vec![(
            RECORDS_KEY,
            GuardrailValue::Array(vec![text("first")]),
        )]),
    )]);
    let mut working = data.clone();
    let mut shared = SharedInformation::at_entry(&data);
    append_guardrail_information(&mut working, &[text("second")]);
    shared.sync(&mut working, &mut data);
    assert_eq!(data.get("metadata"), None);
    let Some(GuardrailValue::Object(bucket)) = data.get("litellm_metadata") else {
        panic!("the litellm bucket");
    };
    assert_eq!(
        bucket.get(RECORDS_KEY),
        Some(&GuardrailValue::Array(vec![text("first"), text("second")]))
    );
}

#[test]
fn data_shared_information_leaves_a_shrunk_list_alone() {
    let mut data = with_records(vec![text("first"), text("second")]);
    let mut working = with_records(vec![text("first")]);
    let mut shared = SharedInformation::at_entry(&data);
    shared.sync(&mut working, &mut data);
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first"), text("second")]))
    );
}

#[test]
fn data_shared_information_leaves_a_prefix_shorter_than_the_snapshot_alone() {
    let mut data = with_records(vec![text("first"), text("second")]);
    let mut working = with_records(vec![text("first")]);
    let mut shared = SharedInformation::at_entry(&data);
    shared.sync(&mut working, &mut data);
    assert_eq!(
        metadata_records(&working),
        Some(&GuardrailValue::Array(vec![text("first")]))
    );
    assert_eq!(
        metadata_records(&data),
        Some(&GuardrailValue::Array(vec![text("first"), text("second")]))
    );
}
