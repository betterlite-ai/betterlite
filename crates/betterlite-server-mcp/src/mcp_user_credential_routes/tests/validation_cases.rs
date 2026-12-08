use axum::http::StatusCode;

use super::support::{
    ADMIN, Harness, MEMBER, PLAIN_SERVER, TestIssue, byok_uri, call, context, delete, oauth_uri,
    post, post_raw,
};

const REQUIRED: &str = "Field required";
const STRING_TYPE: &str = "Input should be a valid string";
const BOOL_TYPE: &str = "Input should be a valid boolean";
const INT_TYPE: &str = "Input should be a valid integer";
const LIST_TYPE: &str = "Input should be a valid list";
const DICTIONARY_TYPE: &str = "Input should be a valid dictionary or object to extract fields from";
const JSON_ERROR: &str = "JSON decode error";
const TOO_SHORT: &str = "String should have at least 1 character";

fn one(kind: &str, loc: &[&str], msg: &str) -> Vec<TestIssue> {
    let parts = loc.iter().map(|part| String::from(*part)).collect();
    vec![TestIssue {
        kind: String::from(kind),
        loc: parts,
        msg: String::from(msg),
    }]
}

#[tokio::test]
async fn a_missing_credential_is_a_422() {
    let reply = call(
        Harness::new().router(),
        post(&byok_uri("srv-byok"), Some(&context(MEMBER)), "{}"),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("missing", &["body", "credential"], REQUIRED)
    );
}

#[tokio::test]
async fn a_null_credential_is_a_string_type() {
    let reply = call(
        Harness::new().router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":null}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("string_type", &["body", "credential"], STRING_TYPE)
    );
}

#[tokio::test]
async fn a_number_credential_is_a_string_type() {
    let reply = call(
        Harness::new().router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":7}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("string_type", &["body", "credential"], STRING_TYPE)
    );
}

#[tokio::test]
async fn a_text_save_flag_is_a_bool_type() {
    let reply = call(
        Harness::new().router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret","save":"yes"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("bool_type", &["body", "save"], BOOL_TYPE)
    );
}

#[tokio::test]
async fn an_empty_body_is_a_missing_body() {
    let reply = call(
        Harness::new().router(),
        post_raw(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            Some("application/json"),
            b"",
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.issues(), one("missing", &["body"], REQUIRED));
}

#[tokio::test]
async fn a_null_body_is_a_missing_body() {
    let reply = call(
        Harness::new().router(),
        post(&byok_uri("srv-byok"), Some(&context(MEMBER)), "null"),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.issues(), one("missing", &["body"], REQUIRED));
}

#[tokio::test]
async fn an_array_body_is_not_a_dictionary() {
    let reply = call(
        Harness::new().router(),
        post(&byok_uri("srv-byok"), Some(&context(MEMBER)), "[]"),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("model_attributes_type", &["body"], DICTIONARY_TYPE)
    );
}

#[tokio::test]
async fn a_populated_array_body_is_not_a_dictionary() {
    let reply = call(
        Harness::new().router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"["secret",true]"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("model_attributes_type", &["body"], DICTIONARY_TYPE)
    );
}

#[tokio::test]
async fn a_populated_oauth_array_body_is_not_a_dictionary() {
    let reply = call(
        Harness::new().router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"["token",null,null,null]"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("model_attributes_type", &["body"], DICTIONARY_TYPE)
    );
}

#[tokio::test]
async fn malformed_json_is_reported_before_the_handler() {
    let reply = call(
        Harness::new().router(),
        post(&byok_uri("srv-byok"), Some(&context(MEMBER)), "{"),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.issues(), one("json_invalid", &["body"], JSON_ERROR));
}

#[tokio::test]
async fn a_text_content_type_is_not_read_as_json() {
    let reply = call(
        Harness::new().router(),
        post_raw(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            Some("text/plain"),
            br#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("model_attributes_type", &["body"], DICTIONARY_TYPE)
    );
}

#[tokio::test]
async fn a_vendor_json_content_type_is_read_as_json() {
    let reply = call(
        Harness::new().router(),
        post_raw(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            Some("application/vnd.api+json; charset=utf-8"),
            br#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(reply.bool_at("has_credential"));
}

#[tokio::test]
async fn a_missing_content_type_reads_the_body_as_json() {
    let reply = call(
        Harness::new().router(),
        post_raw(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            None,
            br#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(reply.bool_at("has_credential"));
}

#[tokio::test]
async fn unreadable_bytes_are_a_400() {
    let reply = call(
        Harness::new().router(),
        post_raw(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            Some("application/json"),
            &[0xff, 0xfe],
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert!(reply.text().contains("There was an error parsing the body"));
}

#[tokio::test]
async fn an_empty_credential_text_is_accepted() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":""}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(reply.bool_at("has_credential"));
    assert!(harness.store().has_row("user-1", "srv-byok"));
}

#[tokio::test]
async fn unknown_body_fields_are_ignored() {
    let reply = call(
        Harness::new().router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret","extra":1}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_non_json_application_subtype_is_not_read_as_json() {
    let reply = call(
        Harness::new().router(),
        post_raw(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            Some("application/xml"),
            br#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("model_attributes_type", &["body"], DICTIONARY_TYPE)
    );
}

#[tokio::test]
async fn a_repeated_field_is_not_a_dictionary() {
    let reply = call(
        Harness::new().router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"one","credential":"two"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("model_attributes_type", &["body"], DICTIONARY_TYPE)
    );
}

#[tokio::test]
async fn a_body_with_two_bad_fields_reports_the_first() {
    let reply = call(
        Harness::new().router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":7,"save":"yes"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("string_type", &["body", "credential"], STRING_TYPE)
    );
}

#[tokio::test]
async fn a_missing_access_token_is_a_422() {
    let reply = call(
        Harness::new().router(),
        post(&oauth_uri("srv-plain"), Some(&context(MEMBER)), "{}"),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("missing", &["body", "access_token"], REQUIRED)
    );
}

#[tokio::test]
async fn a_null_access_token_is_a_string_type() {
    let reply = call(
        Harness::new().router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":null}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("string_type", &["body", "access_token"], STRING_TYPE)
    );
}

#[tokio::test]
async fn a_number_refresh_token_is_a_string_type() {
    let reply = call(
        Harness::new().router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at","refresh_token":2}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("string_type", &["body", "refresh_token"], STRING_TYPE)
    );
}

#[tokio::test]
async fn a_text_expires_in_is_an_int_type() {
    let reply = call(
        Harness::new().router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at","expires_in":"3600"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("int_type", &["body", "expires_in"], INT_TYPE)
    );
}

#[tokio::test]
async fn a_fractional_expires_in_is_an_int_type() {
    let reply = call(
        Harness::new().router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at","expires_in":1.5}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("int_type", &["body", "expires_in"], INT_TYPE)
    );
}

#[tokio::test]
async fn an_expires_in_past_i64_is_a_422() {
    let reply = call(
        Harness::new().router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at","expires_in":9223372036854775808}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("int_type", &["body", "expires_in"], INT_TYPE)
    );
}

#[tokio::test]
async fn a_scalar_scopes_field_is_a_list_type() {
    let reply = call(
        Harness::new().router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at","scopes":"read"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("list_type", &["body", "scopes"], LIST_TYPE)
    );
}

#[tokio::test]
async fn a_non_text_scope_names_its_index() {
    let reply = call(
        Harness::new().router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at","scopes":["read",7]}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("string_type", &["body", "scopes", "1"], STRING_TYPE)
    );
}

#[tokio::test]
async fn oauth_optionals_accept_null_and_reach_the_store_as_none() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at","refresh_token":null,"expires_in":null,"scopes":null}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let requests = harness.store().oauth_requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].refresh_token.is_none());
    assert!(requests[0].expires_in.is_none());
    assert!(requests[0].scopes.is_none());
}

#[tokio::test]
async fn an_empty_query_user_id_is_a_422() {
    let uri = format!("{}?user_id=", byok_uri("srv-byok"));
    let reply = call(
        Harness::new().router(),
        delete(&uri, Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("string_too_short", &["query", "user_id"], TOO_SHORT)
    );
}

#[tokio::test]
async fn the_last_user_id_in_the_query_wins() {
    let harness = Harness::new();
    let uri = format!("{}?user_id=user-2&user_id=user-1", byok_uri("srv-byok"));
    let reply = call(harness.router(), delete(&uri, Some(&context(ADMIN)))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        harness.journal(),
        ["delete:user-1:srv-byok", "byok:user-1:srv-byok"]
    );
}

#[tokio::test]
async fn an_empty_repeated_user_id_is_a_422() {
    let uri = format!("{}?user_id=user-1&user_id=", byok_uri("srv-byok"));
    let reply = call(
        Harness::new().router(),
        delete(&uri, Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.issues(),
        one("string_too_short", &["query", "user_id"], TOO_SHORT)
    );
}

#[tokio::test]
async fn other_query_parameters_are_ignored() {
    let harness = Harness::new();
    let uri = format!("{}?scope=read", byok_uri("srv-byok"));
    let reply = call(harness.router(), delete(&uri, Some(&context(MEMBER)))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        harness.journal(),
        ["delete:user-1:srv-byok", "byok:user-1:srv-byok"]
    );
}
