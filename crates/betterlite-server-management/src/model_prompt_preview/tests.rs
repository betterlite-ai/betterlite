#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use betterlite_config::sections::classifier_context;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::private_json::safe_json::MAX_JSON_BYTES;
use betterlite_router::classifier_verdict::error::ClassifierVerdictError;
use betterlite_router::classifier_verdict::rubric::ClassificationRubric;
use betterlite_server_base::key_fields::error::DecodeError;
use rstest::rstest;

use super::decode_prompt_preview;
use crate::model_prompt_preview::labels::LabelError;
use crate::model_prompt_preview::preview::{
    CONTEXT_WINDOW_SIZE_PARAM, DefaultPromptQuery, PreviewError, PreviewErrorResponse,
    TIER_LABELS_PARAM, default_prompt, preview,
};
use crate::model_prompt_preview::request::{DEFAULT_CONTEXT_WINDOW_SIZE, PreviewRequest};

const CURRENT_MESSAGE_ONLY: &str = "Classify only the current message; use the other sections to \
    disambiguate its difficulty.";

const WITH_CONVERSATION: &str = "Classify the current message, using the earlier turns quoted above \
    it as context: when it is a short reply such as \"yes\" or \"continue\", rate the work it \
    approves rather than the reply itself.";

fn window_query(window: i64, labels: Option<&str>) -> Result<String, PreviewError> {
    default_prompt(&DefaultPromptQuery {
        context_window_size: window,
        tier_labels: labels,
        classification_rubric: None,
    })
}

fn labels_failure() -> PreviewErrorResponse {
    PreviewErrorResponse {
        status: 400,
        error_type: ProxyErrorTypes::BadRequestError,
        param: Some(TIER_LABELS_PARAM.to_owned()),
        code: "400".to_owned(),
    }
}

fn context_window_failure() -> PreviewErrorResponse {
    PreviewErrorResponse {
        status: 400,
        error_type: ProxyErrorTypes::BadRequestError,
        param: Some(CONTEXT_WINDOW_SIZE_PARAM.to_owned()),
        code: "400".to_owned(),
    }
}

#[test]
fn default_prompt() {
    assert_eq!(DEFAULT_CONTEXT_WINDOW_SIZE, 3_i64);
    assert_eq!(
        usize::try_from(DEFAULT_CONTEXT_WINDOW_SIZE).unwrap(),
        classifier_context::DEFAULT_WINDOW_SIZE
    );
    let prompt = window_query(DEFAULT_CONTEXT_WINDOW_SIZE, None).unwrap();
    assert!(prompt.starts_with(
        "Classify the complexity of a user request into exactly one tier.\n\nJudge the \
         intellectual difficulty of answering correctly, not how short the request is.\n\nTiers:\n\
         - SIMPLE: greetings, chitchat, or factual lookups with a short known answer."
    ));
    assert!(prompt.ends_with(WITH_CONVERSATION));
}

#[test]
fn a_zero_window_classifies_only_the_current_message() {
    let prompt = window_query(0, None).unwrap();
    assert!(prompt.ends_with(CURRENT_MESSAGE_ONLY));
    assert!(!prompt.ends_with(WITH_CONVERSATION));
}

#[test]
fn empty_tier_labels_keep_the_default_names() {
    let prompt = window_query(DEFAULT_CONTEXT_WINDOW_SIZE, None).unwrap();
    assert_eq!(
        prompt,
        window_query(DEFAULT_CONTEXT_WINDOW_SIZE, Some("")).unwrap()
    );
    assert_eq!(
        prompt,
        window_query(DEFAULT_CONTEXT_WINDOW_SIZE, Some("{}")).unwrap()
    );
}

#[test]
fn the_business_rubric_uses_business_criteria() {
    let prompt = default_prompt(&DefaultPromptQuery {
        context_window_size: DEFAULT_CONTEXT_WINDOW_SIZE,
        tier_labels: None,
        classification_rubric: Some(ClassificationRubric::Business),
    })
    .unwrap();
    assert!(prompt.contains("- SIMPLE: greetings, chitchat, or lookups of a fact, policy, price"));
}

#[test]
fn custom_tier_labels() {
    let prompt = window_query(
        DEFAULT_CONTEXT_WINDOW_SIZE,
        Some(r#"{"SIMPLE": "Cheap", "REASONING": "Deep"}"#),
    )
    .unwrap();
    assert!(prompt.contains("- Cheap: greetings, chitchat, or factual lookups"));
    assert!(prompt.contains("- Deep: open-ended analysis, proofs"));
    assert!(!prompt.contains("- SIMPLE:"));
    assert!(!prompt.contains("- REASONING:"));
    let trimmed = window_query(
        DEFAULT_CONTEXT_WINDOW_SIZE,
        Some(r#"{"SIMPLE": "  Cheap  "}"#),
    )
    .unwrap();
    assert!(trimmed.contains("- Cheap: "));
    // a NON_REASONING label is a valid key and stays off the non-reasoning-disabled ladder
    let relay = window_query(
        DEFAULT_CONTEXT_WINDOW_SIZE,
        Some(r#"{"NON_REASONING": "Relay", "SIMPLE": "Cheap"}"#),
    )
    .unwrap();
    assert!(relay.contains("- Cheap: "));
    assert!(!relay.contains("Relay"));
}

#[test]
fn invalid_label_json() {
    for malformed in ["{", " ", "not json"] {
        let error = window_query(DEFAULT_CONTEXT_WINDOW_SIZE, Some(malformed)).unwrap_err();
        assert!(matches!(
            &error,
            PreviewError::Labels(LabelError::Decode { .. })
        ));
        assert_eq!(error.response(), labels_failure(), "{malformed}");
    }
}

#[test]
fn tier_labels_query_must_be_an_object_of_text() {
    let not_object = window_query(DEFAULT_CONTEXT_WINDOW_SIZE, Some("[]")).unwrap_err();
    assert!(matches!(
        &not_object,
        PreviewError::Labels(LabelError::NotAnObject)
    ));
    assert_eq!(not_object.response(), labels_failure());
    let number_value =
        window_query(DEFAULT_CONTEXT_WINDOW_SIZE, Some(r#"{"SIMPLE": 1}"#)).unwrap_err();
    assert!(matches!(
        &number_value,
        PreviewError::Labels(LabelError::NotText)
    ));
    assert_eq!(number_value.response(), labels_failure());
    let null_value =
        window_query(DEFAULT_CONTEXT_WINDOW_SIZE, Some(r#"{"SIMPLE": null}"#)).unwrap_err();
    assert!(matches!(
        &null_value,
        PreviewError::Labels(LabelError::NotText)
    ));
    assert_eq!(null_value.response(), labels_failure());
}

#[test]
fn tier_labels_are_validated_as_a_labeled_ladder() {
    for invalid in [
        r#"{"BOGUS": "label"}"#,
        r#"{"SIMPLE": "  "}"#,
        r#"{"SIMPLE": "Medium"}"#,
        r#"{"SIMPLE": "cheap", "MEDIUM": "Cheap"}"#,
    ] {
        let error = window_query(DEFAULT_CONTEXT_WINDOW_SIZE, Some(invalid)).unwrap_err();
        assert!(matches!(
            &error,
            PreviewError::Labels(LabelError::Labels { .. })
        ));
        assert_eq!(error.response(), labels_failure(), "{invalid}");
    }
}

#[test]
fn negative_context_window() {
    let error = window_query(-1, Some("{")).unwrap_err();
    assert!(matches!(&error, PreviewError::NegativeContextWindow));
    assert_eq!(error.response(), context_window_failure());
    assert!(
        window_query(0, None)
            .unwrap()
            .ends_with(CURRENT_MESSAGE_ONLY)
    );
}

#[test]
fn a_negative_post_context_window_is_a_request_error() {
    assert!(serde_json::from_str::<PreviewRequest>(r#"{"context_window_size": -1}"#).is_err());
}

#[test]
fn preview_rejects_a_negative_window_first() {
    let parsed: PreviewRequest =
        serde_json::from_str(r#"{"context_window_size": 0, "tier_labels": {"SIMPLE": ""}}"#)
            .unwrap();
    let request = PreviewRequest {
        context_window_size: -1,
        ..parsed
    };
    let error = preview(&request).unwrap_err();
    assert!(matches!(&error, PreviewError::NegativeContextWindow));
    assert_eq!(error.response(), context_window_failure());
}

#[test]
fn a_prompt_assembly_failure_is_a_server_error() {
    let error = PreviewError::Prompt(ClassifierVerdictError::TierCriterion {
        name: "nowhere".to_owned(),
    });
    let response = error.response();
    assert_eq!(response.status, 500);
    assert_eq!(response.error_type, ProxyErrorTypes::InternalServerError);
    assert!(response.param.is_none());
    assert_eq!(response.code, "500");
}

#[test]
fn custom_definitions_post() {
    let request: PreviewRequest = serde_json::from_str(
        r#"{"tier_definitions": [{"name": "compact", "description": "  Small talk  "}, {"name": "SIMPLE"}],
            "tier_labels": {"SIMPLE": "Cheap"},
            "classification_rubric": "agentic",
            "context_window_size": 0,
            "classification_prompt": "Pick one tier."}"#,
    )
    .unwrap();
    let prompt = preview(&request).unwrap();
    assert!(prompt.starts_with(
        "Pick one tier.\n\nTiers:\n- compact: Small talk\n- SIMPLE: greetings, chitchat, or \
         factual lookups with a short known answer."
    ));
    assert!(prompt.ends_with(CURRENT_MESSAGE_ONLY));
    assert!(!prompt.contains("Cheap"));
    assert!(!prompt.contains("Calibration examples:"));
}

#[test]
fn an_empty_tier_definition_list_replaces_the_rubric() {
    let request: PreviewRequest = serde_json::from_str(r#"{"tier_definitions": []}"#).unwrap();
    let prompt = preview(&request).unwrap();
    assert!(!prompt.contains("- SIMPLE"));
    assert!(prompt.contains("Tiers:\n\n\nThe message may quote the caller's own system prompt"));
}

#[test]
fn a_definition_named_like_the_synthetic_companion_still_resolves() {
    let body = r#"{"tier_definitions": [{"name": "preview companion tier", "description": "x"}]}"#;
    assert!(serde_json::from_str::<PreviewRequest>(body).is_ok());
}

#[test]
fn an_arbitrary_definition_name_resolves_beside_the_synthetic_companion() {
    let body = r#"{"tier_definitions": [{"name": "xyzzy", "description": "x"}]}"#;
    assert!(serde_json::from_str::<PreviewRequest>(body).is_ok());
}

#[test]
fn invalid_tier_definitions_are_rejected() {
    for invalid in [
        r#"{"tier_definitions": [{"name": "  "}]}"#,
        r#"{"tier_definitions": [{"name": "custom"}]}"#,
        r#"{"tier_definitions": [{"name": "custom", "description": "   "}]}"#,
        r#"{"tier_definitions": [{"name": "line\nbreak", "description": "x"}]}"#,
        r#"{"tier_definitions": [{"name": "broken", "description": "x\ny"}]}"#,
        r#"{"tier_definitions": "compact"}"#,
    ] {
        assert!(
            serde_json::from_str::<PreviewRequest>(invalid).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn tier_definition_name_limits() {
    let longest = "a".repeat(64);
    assert!(
        serde_json::from_str::<PreviewRequest>(&format!(
            r#"{{"tier_definitions": [{{"name": "{longest}", "description": "x"}}]}}"#
        ))
        .is_ok()
    );
    let overlong = "a".repeat(65);
    assert!(
        serde_json::from_str::<PreviewRequest>(&format!(
            r#"{{"tier_definitions": [{{"name": "{overlong}", "description": "x"}}]}}"#
        ))
        .is_err()
    );
}

#[test]
fn tier_definition_description_limits() {
    let longest = "d".repeat(500);
    assert!(
        serde_json::from_str::<PreviewRequest>(&format!(
            r#"{{"tier_definitions": [{{"name": "custom", "description": "{longest}"}}]}}"#
        ))
        .is_ok()
    );
    let overlong = "d".repeat(501);
    assert!(
        serde_json::from_str::<PreviewRequest>(&format!(
            r#"{{"tier_definitions": [{{"name": "custom", "description": "{overlong}"}}]}}"#
        ))
        .is_err()
    );
}

#[test]
fn an_unknown_posted_tier_key_is_a_request_error() {
    let body = r#"{"tier_labels": {"BOGUS": "x"}}"#;
    assert!(serde_json::from_str::<PreviewRequest>(body).is_err());
}

#[test]
fn a_blank_posted_tier_label_is_a_bad_request() {
    let request: PreviewRequest =
        serde_json::from_str(r#"{"tier_labels": {"SIMPLE": ""}}"#).unwrap();
    let error = preview(&request).unwrap_err();
    assert!(matches!(
        &error,
        PreviewError::Labels(LabelError::Labels { .. })
    ));
    assert_eq!(error.response(), labels_failure());
}

#[test]
fn classification_examples() {
    let request: PreviewRequest = serde_json::from_str(
        r#"{"classification_examples": "  Compare with the captain's log.  ", "context_window_size": 1}"#,
    )
    .unwrap();
    let prompt = preview(&request).unwrap();
    assert!(prompt.contains("Calibration examples:\nCompare with the captain's log."));
    assert!(prompt.ends_with(WITH_CONVERSATION));
    assert!(
        serde_json::from_str::<PreviewRequest>(r#"{"classification_examples": "   "}"#).is_err()
    );
}

#[test]
fn the_agentic_rubric_carries_its_default_examples() {
    let request: PreviewRequest =
        serde_json::from_str(r#"{"classification_rubric": "agentic"}"#).unwrap();
    let prompt = preview(&request).unwrap();
    assert!(prompt.contains("Calibration on engineering tasks"));
}

#[test]
fn the_legacy_rubric_uses_the_given_examples() {
    let request: PreviewRequest = serde_json::from_str(
        r#"{"classification_rubric": "legacy", "classification_examples": "one"}"#,
    )
    .unwrap();
    let prompt = preview(&request).unwrap();
    assert!(prompt.contains("Calibration examples:\none"));
    assert!(prompt.contains("not how short the request is."));
}

#[test]
fn classification_section_limits() {
    let examples_at_limit = "e".repeat(4000);
    assert!(
        serde_json::from_str::<PreviewRequest>(&format!(
            r#"{{"classification_examples": "{examples_at_limit}"}}"#
        ))
        .is_ok()
    );
    let examples_over_limit = "e".repeat(4001);
    assert!(
        serde_json::from_str::<PreviewRequest>(&format!(
            r#"{{"classification_examples": "{examples_over_limit}"}}"#
        ))
        .is_err()
    );
    let prompt_at_limit = "p".repeat(2000);
    assert!(
        serde_json::from_str::<PreviewRequest>(&format!(
            r#"{{"classification_prompt": "{prompt_at_limit}"}}"#
        ))
        .is_ok()
    );
    let prompt_over_limit = "p".repeat(2001);
    assert!(
        serde_json::from_str::<PreviewRequest>(&format!(
            r#"{{"classification_prompt": "{prompt_over_limit}"}}"#
        ))
        .is_err()
    );
}

#[test]
fn native_new_otherwise_unbounded_byte_decoders_reject_over_1048576_bytes_or_jso() {
    let mut at_limit = Vec::with_capacity(MAX_JSON_BYTES);
    at_limit.push(b'"');
    at_limit.resize(MAX_JSON_BYTES.checked_sub(1).unwrap(), b' ');
    at_limit.push(b'"');
    assert_eq!(at_limit.len(), MAX_JSON_BYTES);
    let decoded = decode_prompt_preview(&at_limit).unwrap();
    assert!(matches!(
        decoded.json,
        JsonData::String(text) if text.len() == MAX_JSON_BYTES.checked_sub(2).unwrap()
    ));
    let mut over = at_limit.clone();
    over.push(b' ');
    let (actual, limit) = match decode_prompt_preview(&over) {
        Err(DecodeError::Bounded(PrivateJsonError::TooLarge(actual, limit))) => (actual, limit),
        other => panic!("expected the byte cap to fire, got {other:?}"),
    };
    assert_eq!(actual, MAX_JSON_BYTES.checked_add(1).unwrap());
    assert_eq!(limit, MAX_JSON_BYTES);
    let exactly_64 = format!("{}{}", "[".repeat(64), "]".repeat(64));
    assert!(decode_prompt_preview(exactly_64.as_bytes()).is_ok());
    let deeper = format!("{}{}", "[".repeat(65), "]".repeat(65));
    let depth_limit = match decode_prompt_preview(deeper.as_bytes()) {
        Err(DecodeError::Bounded(PrivateJsonError::TooDeep(depth_limit))) => depth_limit,
        other => panic!("expected the depth cap to fire, got {other:?}"),
    };
    assert_eq!(depth_limit, 64);
}

#[rstest]
fn replays_the_model_prompt_preview_corpus(
    #[files("fuzz/corpus/model_prompt_preview/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).unwrap();
    let name = path.file_stem().unwrap().to_str().unwrap();
    let expected = name.contains(".valid");
    assert_eq!(
        decode_prompt_preview(&bytes).is_ok(),
        expected,
        "{}",
        path.display()
    );
}
