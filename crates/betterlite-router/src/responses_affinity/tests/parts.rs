use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_core::api::response_id_traversal::record::Record;
use betterlite_models::decisions::Json;

use super::*;
use crate::responses_affinity::config::ENABLED_FLAG;

#[test]
fn request_parts_keep_the_pin_the_strip_and_the_flag() {
    let deployments = vec![spec("A", params(Some("u-a"), Some("k-a")))];
    let credentials = CredentialSnapshot::default();
    let check = check(settings(true, &[]), &credentials);
    let mut parts = AffinityRequest {
        input: Some(Record::from_json(Json::List(vec![
            reasoning_item("A"),
            reasoning_item("B"),
            message_item(),
        ]))),
        messages: Some(vec![message(vec![
            thinking_part(Some("A")),
            thinking_part(Some("B")),
            text_part("keep"),
        ])]),
        request_messages: None,
        metadata: Some(Json::Object(JsonObject::new())),
        pinned: false,
    };
    let returned = check
        .filter(FilterRequest {
            model: "gpt-group",
            deployments: &deployments,
            history: parts.history(),
        })
        .unwrap();
    assert_eq!(ids(&returned), vec![Some("A".to_owned())]);
    assert!(parts.pinned);
    let expected_input = Json::List(vec![reasoning_item("A"), message_item()]);
    assert_eq!(parts.input.map(Record::into_json), Some(expected_input));
    let expected_messages = vec![message(vec![thinking_part(Some("A")), text_part("keep")])];
    assert_eq!(parts.messages, Some(expected_messages));
    assert_eq!(parts.request_messages, None);
    let flagged = object(&[(ENABLED_FLAG, Json::Bool(true))]);
    assert_eq!(parts.metadata, Some(Json::Object(flagged)));
}

#[test]
fn request_parts_strip_the_request_messages_behind_an_empty_argument() {
    let deployments = vec![
        spec("B", params(Some("u-b"), Some("k-b"))),
        spec("C", params(Some("u-c"), Some("k-c"))),
    ];
    let credentials = CredentialSnapshot::default();
    let check = check(settings(true, &[]), &credentials);
    let mut parts = AffinityRequest {
        input: None,
        messages: Some(Vec::new()),
        request_messages: Some(vec![message(vec![
            thinking_part(Some("A")),
            text_part("keep"),
        ])]),
        metadata: None,
        pinned: false,
    };
    let returned = check
        .filter(FilterRequest {
            model: "gpt-group",
            deployments: &deployments,
            history: parts.history(),
        })
        .unwrap();
    assert_eq!(ids(&returned), ids(&deployments));
    assert!(!parts.pinned);
    assert_eq!(parts.input, None);
    assert_eq!(parts.messages, Some(Vec::new()));
    let expected = vec![message(vec![text_part("keep")])];
    assert_eq!(parts.request_messages, Some(expected));
    assert_eq!(parts.metadata, None);
}

#[test]
fn request_parts_keep_a_metadata_value_python_cannot_assign_into() {
    let deployments = vec![spec("A", params(Some("u-a"), Some("k-a")))];
    let credentials = CredentialSnapshot::default();
    let check = check(settings(true, &[]), &credentials);
    let mut parts = AffinityRequest {
        input: Some(Record::from_json(Json::List(vec![reasoning_item("A")]))),
        messages: None,
        request_messages: None,
        metadata: Some(text("tags")),
        pinned: false,
    };
    let error = check
        .filter(FilterRequest {
            model: "gpt-group",
            deployments: &deployments,
            history: parts.history(),
        })
        .unwrap_err();
    assert!(matches!(
        error,
        AffinityError::MetadataNotAssignable { python_type: "str" }
    ));
    assert!(!parts.pinned);
    assert_eq!(parts.metadata, Some(text("tags")));
    let unchanged = Json::List(vec![reasoning_item("A")]);
    assert_eq!(parts.input.map(Record::into_json), Some(unchanged));
}

fn message_list(messages: &[Message]) -> Json {
    serde_json::from_value(serde_json::to_value(messages).unwrap()).unwrap()
}

// Parts read from a request map write back only what the filter changed, the stripped messages argument under messages.
#[test]
fn request_parts_from_a_request_map_write_back_only_the_edits() {
    let deployments = vec![spec("A", params(Some("u-a"), Some("k-a")))];
    let credentials = CredentialSnapshot::default();
    let check = check(settings(true, &[]), &credentials);
    let sent = message_list(&[message(vec![
        thinking_part(Some("A")),
        thinking_part(Some("B")),
        text_part("keep"),
    ])]);
    let request = object(&[
        (
            "input",
            Json::List(vec![reasoning_item("A"), message_item()]),
        ),
        ("litellm_metadata", Json::Object(JsonObject::new())),
    ]);
    let before = AffinityRequest::from_request(&request, Some(&sent));
    let mut parts = before.clone();
    let returned = check
        .filter(FilterRequest {
            model: "gpt-group",
            deployments: &deployments,
            history: parts.history(),
        })
        .unwrap();
    assert_eq!(ids(&returned), vec![Some("A".to_owned())]);
    let stripped = message_list(&[message(vec![thinking_part(Some("A")), text_part("keep")])]);
    let flagged = object(&[(ENABLED_FLAG, Json::Bool(true))]);
    let expected = object(&[
        ("messages", stripped),
        ("litellm_metadata", Json::Object(flagged)),
        ("_encrypted_content_affinity_pinned", Json::Bool(true)),
    ]);
    assert_eq!(parts.edits(&before).unwrap(), expected);
}

// The check only isinstance-probes messages, so an embedding input and a turn without a role read as absent instead of failing the route.
#[test]
fn request_parts_read_values_that_are_no_message_list_as_absent() {
    let roleless = Json::List(vec![Json::Object(object(&[("content", text("hi"))]))]);
    let request = object(&[("messages", roleless)]);
    let parts = AffinityRequest::from_request(&request, Some(&text("embed me")));
    assert_eq!(parts.messages, None);
    assert_eq!(parts.request_messages, None);
}
