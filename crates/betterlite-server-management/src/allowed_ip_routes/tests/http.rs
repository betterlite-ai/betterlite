use axum::http::StatusCode;
use rstest::rstest;

use super::support::{config_from_str, harness, ip_array, post_with_content_type, send, value};
use crate::allowed_ip_routes::overlay::ConfigOverlayPortError;
use crate::allowed_ip_routes::{
    ADD_ALLOWED_IP_PATH, DELETE_ALLOWED_IP_PATH, GET_ALLOWED_IPS_PATH, ROUTES, RouteMethod,
    RouteSpec, TAG,
};

const INTERNAL_BODY: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;

#[rstest]
#[case::get(GET_ALLOWED_IPS_PATH, "GET", "")]
#[case::add(ADD_ALLOWED_IP_PATH, "POST", r#"{"ip":"10.0.0.1"}"#)]
#[case::delete(DELETE_ALLOWED_IP_PATH, "POST", r#"{"ip":"10.0.0.1"}"#)]
#[tokio::test]
async fn unauthenticated_requests_answer_401(
    #[case] path: &str,
    #[case] method: &str,
    #[case] body: &str,
) {
    let harness = harness().with_stored_ips(&["10.0.0.1"]);
    let (status, answer) = send(&harness, method, path, body, false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(answer["error"]["message"], "the API key is not valid");
    assert_eq!(answer["error"]["type"], "auth_error");
    assert_eq!(answer["error"]["param"], "None");
    assert_eq!(answer["error"]["code"], "401");
    assert_eq!(harness.reloads(), 0);
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
}

#[tokio::test]
async fn get_answers_null_when_allowed_ips_are_absent() {
    let harness = harness();
    let (status, answer) = send(&harness, "GET", GET_ALLOWED_IPS_PATH, "", true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, value(r#"{"data":null}"#));
}

#[tokio::test]
async fn get_answers_the_configured_list() {
    let harness = harness().with_yaml(r#"{"allowed_ips":["10.0.0.1","10.0.0.0/8"]}"#);
    let (status, answer) = send(&harness, "GET", GET_ALLOWED_IPS_PATH, "", true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, value(r#"{"data":["10.0.0.1","10.0.0.0/8"]}"#));
}

#[rstest]
#[case::empty("", "missing", r#"["body"]"#, "Field required")]
#[case::null_body(
    "null",
    "model_attributes_type",
    r#"["body"]"#,
    "Input should be a valid dictionary or object to extract fields from"
)]
#[case::array(
    "[]",
    "model_attributes_type",
    r#"["body"]"#,
    "Input should be a valid dictionary or object to extract fields from"
)]
#[case::scalar(
    "5",
    "model_attributes_type",
    r#"["body"]"#,
    "Input should be a valid dictionary or object to extract fields from"
)]
#[case::missing_field("{}", "missing", r#"["body","ip"]"#, "Field required")]
#[case::number_ip(
    r#"{"ip":5}"#,
    "string_type",
    r#"["body","ip"]"#,
    "Input should be a valid string"
)]
#[case::null_ip(
    r#"{"ip":null}"#,
    "string_type",
    r#"["body","ip"]"#,
    "Input should be a valid string"
)]
#[case::last_duplicate_number(
    r#"{"ip":"10.0.0.1","ip":5}"#,
    "string_type",
    r#"["body","ip"]"#,
    "Input should be a valid string"
)]
#[case::malformed(r#"{"ip":"#, "json_invalid", r#"["body"]"#, "JSON decode error")]
#[case::trailing(
    r#"{"ip":"10.0.0.1"} {}"#,
    "json_invalid",
    r#"["body"]"#,
    "JSON decode error"
)]
#[case::whitespace("  ", "json_invalid", r#"["body"]"#, "JSON decode error")]
#[tokio::test]
async fn invalid_bodies_answer_422(
    #[case] body: &str,
    #[case] issue: &str,
    #[case] loc: &str,
    #[case] message: &str,
) {
    let harness = harness();
    let (status, answer) = send(&harness, "POST", ADD_ALLOWED_IP_PATH, body, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer["detail"][0]["type"], issue);
    assert_eq!(answer["detail"][0]["loc"], value(loc));
    assert_eq!(answer["detail"][0]["msg"], message);
}

#[rstest]
#[case::json("application/json")]
#[case::json_subtype("application/vnd.api+json")]
#[case::empty("")]
#[tokio::test]
async fn json_content_types_parse_the_body_as_json(#[case] content_type: &str) {
    let harness = harness();
    let (status, answer) = post_with_content_type(
        &harness,
        ADD_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.1"}"#,
        content_type,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answer,
        value(r#"{"message":"IP 10.0.0.1 address added successfully","status":"success"}"#)
    );
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
}

#[rstest]
#[case::form("application/x-www-form-urlencoded", "ip=10.0.0.1")]
#[case::form_json("application/x-www-form-urlencoded", r#"{"ip":"10.0.0.1"}"#)]
#[case::text("text/plain", r#"{"ip":"10.0.0.1"}"#)]
#[case::text_json("text/json", r#"{"ip":"10.0.0.1"}"#)]
#[tokio::test]
async fn non_json_content_types_are_not_a_dictionary(
    #[case] content_type: &str,
    #[case] body: &str,
) {
    let harness = harness();
    let (status, answer) =
        post_with_content_type(&harness, ADD_ALLOWED_IP_PATH, body, content_type).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer["detail"][0]["type"], "model_attributes_type");
    assert_eq!(answer["detail"][0]["loc"], value(r#"["body"]"#));
    assert_eq!(
        answer["detail"][0]["msg"],
        "Input should be a valid dictionary or object to extract fields from"
    );
    assert_eq!(harness.reloads(), 0);
    assert_eq!(harness.runtime(), value("null"));
}

#[tokio::test]
async fn an_empty_form_body_is_a_missing_body() {
    let harness = harness();
    let (status, answer) = post_with_content_type(
        &harness,
        ADD_ALLOWED_IP_PATH,
        "",
        "application/x-www-form-urlencoded",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer["detail"][0]["type"], "missing");
    assert_eq!(answer["detail"][0]["loc"], value(r#"["body"]"#));
    assert_eq!(answer["detail"][0]["msg"], "Field required");
    assert_eq!(harness.reloads(), 0);
}

#[tokio::test]
async fn duplicate_object_keys_keep_the_last_value() {
    let harness = harness().with_persisted("{}");
    let (status, answer) = send(
        &harness,
        "POST",
        ADD_ALLOWED_IP_PATH,
        r#"{"ip":5,"ip":"10.0.0.1"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answer,
        value(r#"{"message":"IP 10.0.0.1 address added successfully","status":"success"}"#)
    );
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
}

#[tokio::test]
async fn add_answers_the_source_success_body_and_persists() {
    let harness = harness().with_persisted("{}");
    let (status, answer) = send(
        &harness,
        "POST",
        ADD_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.1"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answer,
        value(r#"{"message":"IP 10.0.0.1 address added successfully","status":"success"}"#)
    );
    assert_eq!(
        harness.saved(),
        Some(config_from_str(
            r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#
        ))
    );
    let records = harness.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].changed_by.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn duplicate_add_answers_400_detail() {
    let harness = harness().with_stored_ips(&["10.0.0.1"]);
    let (status, answer) = send(
        &harness,
        "POST",
        ADD_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.1"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer, value(r#"{"detail":"IP address already exists"}"#));
    assert_eq!(harness.reloads(), 0);
}

#[tokio::test]
async fn config_owned_add_answers_the_source_400_detail() {
    let harness = harness()
        .with_yaml(r#"{"allowed_ips":["10.0.0.1"]}"#)
        .with_stored_ips(&["10.0.0.5"]);
    let (status, answer) = send(
        &harness,
        "POST",
        ADD_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.9"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer["detail"]["error"],
        "general_settings.allowed_ips is set in the config file, so the config file owns it and it cannot be changed here. The value stored in the database for it is ignored and will never be applied. Edit the config file to change it, or remove it from the file to let the database own it."
    );
    assert_eq!(answer["detail"]["keys"], value(r#"["allowed_ips"]"#));
    assert_eq!(answer["detail"]["section"], "general_settings");
    assert_eq!(
        answer["detail"]["stored_database_value_ignored"],
        value("true")
    );
    assert_eq!(harness.reloads(), 0);
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
    assert_eq!(harness.saved(), None);
}

#[tokio::test]
async fn add_without_a_database_answers_the_unhandled_500_envelope() {
    let harness = harness().with_stored_ips(&["10.0.0.1"]).without_database();
    let (status, answer) = send(
        &harness,
        "POST",
        ADD_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.1"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer, value(INTERNAL_BODY));
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
    assert_eq!(harness.reloads(), 0);
}

#[tokio::test]
async fn add_without_storage_answers_the_source_500_and_keeps_the_runtime_value() {
    let harness = harness().with_stored_ips(&["10.0.0.1"]).without_storage();
    let (status, answer) = send(
        &harness,
        "POST",
        ADD_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.2"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        answer,
        value(
            r#"{"detail":{"error":"Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature."}}"#
        )
    );
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1", "10.0.0.2"]));
    assert_eq!(harness.reloads(), 0);
    assert_eq!(harness.saved(), None);
}

#[tokio::test]
async fn add_database_unavailable_answers_503_and_keeps_the_runtime_value() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_reload(ConfigOverlayPortError::DatabaseUnavailable);
    let (status, answer) = send(
        &harness,
        "POST",
        ADD_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.2"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        answer,
        value(
            r#"{"error":{"message":"Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.","type":"no_db_connection","param":"None","code":"503"}}"#
        )
    );
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1", "10.0.0.2"]));
    assert_eq!(harness.saved(), None);
}

#[tokio::test]
async fn add_reload_failure_answers_the_unhandled_500_envelope() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_reload(ConfigOverlayPortError::Reload);
    let (status, answer) = send(
        &harness,
        "POST",
        ADD_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.2"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer, value(INTERNAL_BODY));
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1", "10.0.0.2"]));
    assert_eq!(harness.saved(), None);
}

#[tokio::test]
async fn missing_delete_answers_404_detail() {
    let harness = harness().with_stored_ips(&["10.0.0.1"]);
    let (status, answer) = send(
        &harness,
        "POST",
        DELETE_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.2"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(answer, value(r#"{"detail":"IP address not found"}"#));
}

#[tokio::test]
async fn delete_answers_the_source_success_body_and_saves_the_first_removal() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1", "10.0.0.1", "10.0.0.2"])
        .with_persisted(
            r#"{"general_settings":{"allowed_ips":["10.0.0.1","10.0.0.1","10.0.0.2"]}}"#,
        );
    let (status, answer) = send(
        &harness,
        "POST",
        DELETE_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.1"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answer,
        value(r#"{"message":"IP 10.0.0.1 deleted successfully","status":"success"}"#)
    );
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.2"]));
    assert_eq!(
        harness.saved(),
        Some(config_from_str(
            r#"{"general_settings":{"allowed_ips":["10.0.0.1","10.0.0.2"]}}"#
        ))
    );
}

#[tokio::test]
async fn delete_database_unavailable_answers_503_after_removing_the_runtime_value() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_reload(ConfigOverlayPortError::DatabaseUnavailable);
    let (status, answer) = send(
        &harness,
        "POST",
        DELETE_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.1"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        answer,
        value(
            r#"{"error":{"message":"Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.","type":"no_db_connection","param":"None","code":"503"}}"#
        )
    );
    assert_eq!(harness.runtime(), ip_array(&[]));
    assert_eq!(harness.saved(), None);
}

#[tokio::test]
async fn delete_reload_failure_answers_the_unhandled_500_envelope() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_reload(ConfigOverlayPortError::Reload);
    let (status, answer) = send(
        &harness,
        "POST",
        DELETE_ALLOWED_IP_PATH,
        r#"{"ip":"10.0.0.1"}"#,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer, value(INTERNAL_BODY));
    assert_eq!(harness.runtime(), ip_array(&[]));
    assert_eq!(harness.saved(), None);
}

fn assert_post_route(route: RouteSpec, path: &str) {
    assert_eq!(route.path, path);
    assert_eq!(route.method, RouteMethod::Post);
    assert_eq!(route.method.as_str(), "POST");
    assert!(route.documented);
    assert!(route.authenticated);
    assert_eq!(route.tag, TAG);
}

#[test]
fn get_is_hidden_and_every_route_authenticates() {
    assert_eq!(ROUTES.len(), 3);
    let get = ROUTES[0];
    assert_eq!(get.path, GET_ALLOWED_IPS_PATH);
    assert_eq!(get.method, RouteMethod::Get);
    assert_eq!(get.method.as_str(), "GET");
    assert!(!get.documented);
    assert!(get.authenticated);
    assert_eq!(get.tag, TAG);
    assert_post_route(ROUTES[1], ADD_ALLOWED_IP_PATH);
    assert_post_route(ROUTES[2], DELETE_ALLOWED_IP_PATH);
}
