#![cfg(test)]

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_server_management::user_delete::request::DeleteUserRequest;

use super::decode;

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn invalid_json_answers_the_json_invalid_detail() {
    let response = *decode(b"not json").expect_err("the body is not JSON");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":[{"type":"json_invalid","loc":["body",0],"msg":"JSON decode error","input":null}]}"#
    );
}

#[tokio::test]
async fn a_non_object_body_answers_the_model_detail() {
    let response = *decode(b"[]").expect_err("a list is not a request object");
    assert_eq!(
        body_text(response).await,
        r#"{"detail":[{"type":"model_attributes_type","loc":["body"],"msg":"Input should be a valid dictionary or object to extract fields from","input":[]}]}"#
    );
}

#[tokio::test]
async fn a_missing_user_ids_answers_the_missing_detail() {
    let response = *decode(b"{}").expect_err("user_ids is required");
    assert_eq!(
        body_text(response).await,
        r#"{"detail":[{"type":"missing","loc":["body","user_ids"],"msg":"Field required","input":{}}]}"#
    );
}

#[tokio::test]
async fn a_non_list_user_ids_answers_the_list_detail() {
    let response = *decode(br#"{"user_ids":"u1"}"#).expect_err("user_ids is a list");
    assert_eq!(
        body_text(response).await,
        r#"{"detail":[{"type":"list_type","loc":["body","user_ids"],"msg":"Input should be a valid list","input":"u1"}]}"#
    );
}

#[tokio::test]
async fn a_non_string_member_answers_its_own_index() {
    let response = *decode(br#"{"user_ids":["u1",1]}"#).expect_err("a member is not a string");
    assert_eq!(
        body_text(response).await,
        r#"{"detail":[{"type":"string_type","loc":["body","user_ids",1],"msg":"Input should be a valid string","input":1}]}"#
    );
}

#[test]
fn a_valid_body_decodes_and_ignores_extra_fields() {
    let request =
        decode(br#"{"user_ids":["u1","u2"],"extra":true}"#).expect("the request is valid");
    assert_eq!(
        request,
        DeleteUserRequest {
            user_ids: vec![String::from("u1"), String::from("u2")],
        }
    );
}
