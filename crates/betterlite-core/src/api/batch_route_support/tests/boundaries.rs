use betterlite_config::sections::batch_route_support::Settings;

use crate::api::api_boundaries::{ApiLimitError, ApiLimits};

use super::super::error::BatchRouteSupportError;
use super::super::input::BatchRouteSupportInput;
use super::super::result::BatchRouteSupportResult;
use super::super::tags::MetadataError;
use super::{Deps, request};

#[test]
fn a_request_at_the_byte_limit_is_kept() {
    let data = request(r#"{"litellm_metadata": {"tags": ["a"]}}"#);
    let exact = serde_json::to_vec(&data)
        .expect("the request fixture encodes")
        .len();
    let mut deps = Deps::new(Settings::default(), None);
    deps.limits = ApiLimits {
        max_json_bytes: exact,
        max_event_bytes: exact,
        max_items: 8,
    };
    let input = BatchRouteSupportInput::RequestTags { data };
    match deps.run(&input) {
        Ok(BatchRouteSupportResult::RequestTags { tags }) => {
            assert_eq!(tags, Some(vec!["a".to_owned()]));
        }
        mutated => panic!("expected the tags at the byte limit, got {mutated:?}"),
    }
}

#[test]
fn a_request_over_the_byte_limit_is_refused() {
    let data = request(r#"{"litellm_metadata": {"tags": ["a"]}}"#);
    let exact = serde_json::to_vec(&data)
        .expect("the request fixture encodes")
        .len();
    let limit = exact.saturating_sub(1);
    let mut deps = Deps::new(Settings::default(), None);
    deps.limits = ApiLimits {
        max_json_bytes: limit,
        max_event_bytes: limit,
        max_items: 8,
    };
    let input = BatchRouteSupportInput::RequestTags { data };
    match deps.run(&input) {
        Err(BatchRouteSupportError::Limits(ApiLimitError::JsonTooLarge {
            observed,
            limit: refused,
        })) => {
            assert_eq!(refused, limit);
            assert!(observed > refused, "{observed} is over {refused}");
        }
        mutated => panic!("expected the byte refusal, got {mutated:?}"),
    }
}

#[test]
fn metadata_over_the_byte_limit_is_not_cloned() {
    let mut deps = Deps::new(Settings::default(), None);
    deps.limits = ApiLimits {
        max_json_bytes: 8,
        max_event_bytes: 8,
        max_items: 8,
    };
    let input = BatchRouteSupportInput::LitellmMetadataOf {
        data: request(r#"{"messages": []}"#),
    };
    match deps.run(&input) {
        Err(BatchRouteSupportError::Limits(ApiLimitError::JsonTooLarge { limit, .. })) => {
            assert_eq!(limit, 8);
        }
        mutated => panic!("expected the byte refusal, got {mutated:?}"),
    }
}

#[test]
fn tags_over_the_item_limit_are_refused() {
    let mut deps = Deps::new(Settings::default(), None);
    deps.limits = ApiLimits {
        max_json_bytes: 1024,
        max_event_bytes: 1024,
        max_items: 2,
    };
    let input = BatchRouteSupportInput::RequestTags {
        data: request(r#"{"litellm_metadata": {"tags": ["a", "b", "c"]}}"#),
    };
    match deps.run(&input) {
        Err(BatchRouteSupportError::Metadata(MetadataError::Limits(
            ApiLimitError::TooManyItems { observed, limit },
        ))) => {
            assert_eq!(observed, 3);
            assert_eq!(limit, 2);
        }
        mutated => panic!("expected the item refusal, got {mutated:?}"),
    }
}

#[test]
fn tags_at_the_item_limit_are_kept() {
    let mut deps = Deps::new(Settings::default(), None);
    deps.limits = ApiLimits {
        max_json_bytes: 1024,
        max_event_bytes: 1024,
        max_items: 2,
    };
    let input = BatchRouteSupportInput::RequestTags {
        data: request(r#"{"litellm_metadata": {"tags": ["a", "b"]}}"#),
    };
    match deps.run(&input) {
        Ok(BatchRouteSupportResult::RequestTags { tags }) => {
            assert_eq!(tags, Some(vec!["a".to_owned(), "b".to_owned()]));
        }
        mutated => panic!("expected the tags, got {mutated:?}"),
    }
}
