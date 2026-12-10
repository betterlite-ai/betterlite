#![cfg(test)]

use axum::body::to_bytes;
use betterlite_logging::private_json::safe_json::{MAX_JSON_BYTES, MAX_JSON_DEPTH};
use betterlite_server_management::team_merge_patch::error::TeamMergePatchError;

use super::{BodyError, decode};

// The 422 a rejected body becomes, as the JSON text the client reads.
async fn validation_text(body: &[u8]) -> String {
    let Err(BodyError::Validation(response)) = decode(body) else {
        panic!("the body is a validation issue");
    };
    let bytes = to_bytes((*response).into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn malformed_json_is_a_validation_issue() {
    let text = validation_text(b"not json").await;
    assert!(text.contains(r#""type":"json_invalid""#));
}

#[tokio::test]
async fn a_non_object_body_is_a_validation_issue() {
    let text = validation_text(b"[1]").await;
    assert!(text.contains(r#""type":"model_attributes_type""#));
}

#[tokio::test]
async fn a_non_string_team_id_is_a_validation_issue() {
    let text = validation_text(br#"{"team_id": 1}"#).await;
    assert!(text.contains(r#""type":"string_type""#));
    assert!(text.contains(r#""loc":["body","team_id"]"#));
}

#[tokio::test]
async fn a_body_over_the_size_limit_is_a_failure() {
    let body = vec![b' '; MAX_JSON_BYTES + 1];
    match decode(&body) {
        Err(BodyError::Failure(TeamMergePatchError::Failure {
            status_code,
            message,
        })) => {
            assert_eq!(status_code, None);
            assert_eq!(
                message,
                format!(
                    "the JSON payload is {} bytes, over the {MAX_JSON_BYTES}-byte limit",
                    MAX_JSON_BYTES + 1
                )
            );
        }
        Err(BodyError::Failure(_)) | Err(BodyError::Validation(_)) | Ok(_patched) => {
            panic!("a body over the size limit is a failure");
        }
    }
}

#[tokio::test]
async fn a_body_at_the_depth_limit_is_accepted() {
    match decode(nested_body(MAX_JSON_DEPTH - 1).as_bytes()) {
        Ok(_patched) => {}
        Err(BodyError::Validation(_)) | Err(BodyError::Failure(_)) => {
            panic!("a body at the depth limit is accepted");
        }
    }
}

#[tokio::test]
async fn a_body_past_the_depth_limit_is_a_failure() {
    match decode(nested_body(MAX_JSON_DEPTH).as_bytes()) {
        Err(BodyError::Failure(TeamMergePatchError::Failure {
            status_code,
            message,
        })) => {
            assert_eq!(status_code, None);
            assert_eq!(message, "the JSON payload nests deeper than 64 levels");
        }
        Err(BodyError::Failure(_)) | Err(BodyError::Validation(_)) | Ok(_patched) => {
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
