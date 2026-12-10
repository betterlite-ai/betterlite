#![cfg(test)]

use betterlite_logging::private_json::safe_json::{MAX_JSON_BYTES, MAX_JSON_DEPTH};

use super::{BodyError, decode};

#[test]
fn malformed_json_is_a_validation_issue() {
    match decode(b"not json") {
        Err(BodyError::Validation(_)) => {}
        Err(BodyError::Failure(_)) | Ok(_patched) => panic!("malformed JSON is a validation issue"),
    }
}

#[test]
fn a_non_object_body_is_a_validation_issue() {
    match decode(b"[1]") {
        Err(BodyError::Validation(_)) => {}
        Err(BodyError::Failure(_)) | Ok(_patched) => {
            panic!("a non-object body is a validation issue");
        }
    }
}

#[test]
fn a_non_string_team_id_is_a_validation_issue() {
    match decode(br#"{"team_id": 1}"#) {
        Err(BodyError::Validation(_)) => {}
        Err(BodyError::Failure(_)) | Ok(_patched) => {
            panic!("a non-string team_id is a validation issue");
        }
    }
}

#[test]
fn a_body_over_the_size_limit_is_a_failure() {
    let body = vec![b' '; MAX_JSON_BYTES + 1];
    match decode(&body) {
        Err(BodyError::Failure(_)) => {}
        Err(BodyError::Validation(_)) | Ok(_patched) => {
            panic!("a body over the size limit is a failure");
        }
    }
}

#[test]
fn a_body_at_the_depth_limit_is_accepted() {
    match decode(nested_body(MAX_JSON_DEPTH - 1).as_bytes()) {
        Ok(_patched) => {}
        Err(BodyError::Validation(_)) | Err(BodyError::Failure(_)) => {
            panic!("a body at the depth limit is accepted");
        }
    }
}

#[test]
fn a_body_past_the_depth_limit_is_a_failure() {
    match decode(nested_body(MAX_JSON_DEPTH).as_bytes()) {
        Err(BodyError::Failure(_)) => {}
        Err(BodyError::Validation(_)) | Ok(_patched) => {
            panic!("a body past the depth limit is a failure");
        }
    }
}

// the loader counts containers: the body object and each nested object, so n nested objects reach n + 1 levels
fn nested_body(depth: usize) -> String {
    let mut body = String::from("{\"metadata\":");
    for _ in 0..depth {
        body.push_str("{\"a\":");
    }
    body.push('1');
    for _ in 0..depth {
        body.push('}');
    }
    body.push('}');
    body
}
