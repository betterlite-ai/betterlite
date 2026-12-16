#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::{ValidationFailure, ValidationOutcome, constructed_identity};

mod assembly;
mod budgets;
mod expiry;
mod failure_state;
mod member;
mod order;
pub(crate) mod support;
mod team;

fn failure(body: JsonObject) -> ValidationFailure {
    ValidationFailure {
        source: Box::new(AuthFailure::Other {
            message: "denied".to_owned(),
            param: None,
        }),
        identity: None,
        request_data: body,
    }
}

#[test]
fn validation_failure_debug_lists_only_top_level_keys() {
    let body = JsonObject::from([(
        "api_key".to_owned(),
        Json::Text("private-top-level-key".to_owned()),
    )]);
    let failed = failure(body);
    let rendered = format!("{failed:?}");
    assert!(rendered.contains("source"));
    assert!(rendered.contains("identity"));
    assert!(rendered.contains("request_data"));
    assert!(rendered.contains("api_key"));
    assert!(rendered.contains("denied"));
    assert!(!rendered.contains("private-top-level-key"));
}

#[test]
fn validation_failure_debug_hides_nested_metadata_credentials() {
    let nested = JsonObject::from([(
        "metadata[langsmith_api_key]".to_owned(),
        Json::Text("private-nested-key".to_owned()),
    )]);
    let body = JsonObject::from([("extra_body".to_owned(), Json::Object(nested))]);
    let failed = failure(body);
    let rendered = format!("{failed:?}");
    assert!(rendered.contains("extra_body"));
    assert!(!rendered.contains("private-nested-key"));
}

#[test]
fn validation_failure_debug_hides_duplicate_metadata_credentials() {
    let duplicate = r#"{"metadata":{"langsmith_api_key":"private-duplicate-key"},"metadata":{}}"#;
    let body = JsonObject::from([("extra_body".to_owned(), Json::Text(duplicate.to_owned()))]);
    let failed = failure(body);
    let rendered = format!("{failed:?}");
    assert!(rendered.contains("extra_body"));
    assert!(!rendered.contains("private-duplicate-key"));
}

#[test]
fn validation_outcome_debug_lists_only_top_level_keys() {
    let token = constructed_identity(None, None, None).unwrap();
    let nested = JsonObject::from([(
        "metadata[langsmith_api_key]".to_owned(),
        Json::Text("private-outcome-nested".to_owned()),
    )]);
    let body = JsonObject::from([
        (
            "access_token".to_owned(),
            Json::Text("private-outcome-token".to_owned()),
        ),
        ("extra_body".to_owned(), Json::Object(nested)),
    ]);
    let outcome = ValidationOutcome {
        token,
        request_data: body,
    };
    let rendered = format!("{outcome:?}");
    assert!(rendered.contains("ValidationOutcome"));
    assert!(rendered.contains("access_token"));
    assert!(rendered.contains("extra_body"));
    assert!(!rendered.contains("private-outcome-token"));
    assert!(!rendered.contains("private-outcome-nested"));
}
