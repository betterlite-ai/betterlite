#![cfg(test)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use rstest::rstest;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::routes;
use crate::middleware::request_root_paths::RequestRootPath;
use crate::routes::tests::{empty_config, state_for};

const LIST_RESPONSE: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
const RESOURCE_TYPE_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:ResourceType";
const USER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const GROUP_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
const USER_LOCATION: &str = "/scim/v2/Schemas/urn:ietf:params:scim:schemas:core:2.0:User";

fn application() -> Router {
    let config = empty_config();
    routes(&state_for(&config))
}

async fn answer(request: Request) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = application().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, body)
}

async fn send(path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let request = Request::get(path)
        .header(header::HOST, "oracle.example")
        .body(Body::empty())
        .unwrap();
    answer(request).await
}

async fn send_at_root(path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut request = Request::get(path)
        .header(header::HOST, "oracle.example")
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(RequestRootPath("/api".to_owned()));
    answer(request).await
}

fn document(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

fn content_type(headers: &HeaderMap) -> &str {
    headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap()
}

fn sub_attribute_names(attribute: &Value) -> Vec<&str> {
    attribute["subAttributes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect()
}

fn attribute_names(schema: &Value) -> Vec<&str> {
    schema["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect()
}

fn expected_resource_types() -> Value {
    json!({
        "schemas": [LIST_RESPONSE],
        "totalResults": 2,
        "Resources": [
            {
                "schemas": [RESOURCE_TYPE_SCHEMA],
                "id": "User",
                "name": "User",
                "description": "User Account",
                "endpoint": "/Users",
                "schema": USER_SCHEMA,
                "meta": {
                    "location": "http://oracle.example/scim/v2/ResourceTypes/User",
                    "resourceType": "ResourceType"
                }
            },
            {
                "schemas": [RESOURCE_TYPE_SCHEMA],
                "id": "Group",
                "name": "Group",
                "description": "Group",
                "endpoint": "/Groups",
                "schema": GROUP_SCHEMA,
                "meta": {
                    "location": "http://oracle.example/scim/v2/ResourceTypes/Group",
                    "resourceType": "ResourceType"
                }
            }
        ]
    })
}

fn feature(supported: bool) -> Value {
    json!({
        "supported": supported,
        "maxOperations": null,
        "maxPayloadSize": null,
        "maxResults": null
    })
}

fn expected_provider_config(location: &str) -> Value {
    json!({
        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ServiceProviderConfig"],
        "patch": feature(true),
        "bulk": feature(false),
        "filter": feature(false),
        "changePassword": feature(false),
        "sort": feature(false),
        "etag": feature(false),
        "authenticationSchemes": null,
        "meta": {
            "resourceType": "ServiceProviderConfig",
            "location": location
        }
    })
}

#[rstest]
#[case::plain("/scim/v2")]
#[case::trailing_slash("/scim/v2/")]
#[tokio::test]
async fn base_aliases_list_the_resource_types(#[case] path: &str) {
    let (status, headers, body) = send(path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    assert_eq!(document(&body), expected_resource_types());
}

#[tokio::test]
async fn resource_types_route_lists_the_resource_types() {
    let (status, headers, body) = send("/scim/v2/ResourceTypes").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    assert_eq!(document(&body), expected_resource_types());
}

#[rstest]
#[case::user("User", 0)]
#[case::group("Group", 1)]
#[tokio::test]
async fn single_resource_type_returns_one_record(#[case] id: &str, #[case] index: usize) {
    let (status, headers, body) = send(&format!("/scim/v2/ResourceTypes/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    assert_eq!(
        document(&body),
        expected_resource_types()["Resources"][index]
    );
}

#[rstest]
#[case::unknown("Nope")]
#[case::other_case("user")]
#[tokio::test]
async fn unknown_resource_type_is_a_404_detail(#[case] id: &str) {
    let (status, headers, body) = send(&format!("/scim/v2/ResourceTypes/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(content_type(&headers), "application/json");
    assert_eq!(
        document(&body),
        json!({"detail": {"error": format!("ResourceType not found: {id}")}})
    );
}

#[tokio::test]
async fn schema_list_carries_both_core_schemas() {
    let (status, headers, body) = send("/scim/v2/Schemas").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let listing = document(&body);
    let object = listing.as_object().unwrap();
    assert_eq!(object.len(), 3);
    assert!(object.contains_key("schemas"));
    assert!(object.contains_key("totalResults"));
    assert!(object.contains_key("Resources"));
    assert_eq!(listing["schemas"], json!([LIST_RESPONSE]));
    assert_eq!(listing["totalResults"].as_u64(), Some(2));
    let ids: Vec<&str> = listing["Resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [USER_SCHEMA, GROUP_SCHEMA]);
}

#[tokio::test]
async fn user_schema_keeps_its_pinned_attributes() {
    let (status, headers, body) = send(&format!("/scim/v2/Schemas/{USER_SCHEMA}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let schema = document(&body);
    assert_eq!(schema["meta"]["location"], USER_LOCATION);
    assert_eq!(schema["meta"]["resourceType"], "Schema");
    assert_eq!(
        attribute_names(&schema),
        [
            "userName",
            "name",
            "displayName",
            "emails",
            "active",
            "groups",
            "entitlements",
            "roles"
        ]
    );
    let attributes = schema["attributes"].as_array().unwrap();
    assert!(attributes[0]["required"].as_bool().unwrap());
    assert_eq!(attributes[0]["uniqueness"], "server");
    assert!(attributes[0]["subAttributes"].is_null());
    assert_eq!(
        sub_attribute_names(&attributes[1]),
        vec!["givenName", "familyName", "formatted"]
    );
    assert_eq!(
        sub_attribute_names(&attributes[3]),
        vec!["value", "type", "primary"]
    );
    assert_eq!(attributes[4]["type"], "boolean");
    assert_eq!(attributes[5]["mutability"], "readOnly");
    assert!(attributes[5]["multiValued"].as_bool().unwrap());
    assert_eq!(
        sub_attribute_names(&attributes[5]),
        vec!["value", "display"]
    );
    assert_eq!(
        sub_attribute_names(&attributes[6]),
        vec!["value", "display", "type", "primary"]
    );
    assert_eq!(
        sub_attribute_names(&attributes[7]),
        vec!["value", "display", "type", "primary"]
    );
}

#[tokio::test]
async fn nested_schema_attributes_keep_the_null_sub_attributes_dump() {
    let (_, _, body) = send(&format!("/scim/v2/Schemas/{USER_SCHEMA}")).await;
    let schema = document(&body);
    let attributes = schema["attributes"].as_array().unwrap();
    for attribute in attributes {
        if let Some(sub_attributes) = attribute["subAttributes"].as_array() {
            for sub_attribute in sub_attributes {
                assert!(sub_attribute["subAttributes"].is_null());
            }
        } else {
            assert!(attribute["subAttributes"].is_null());
        }
    }
}

#[tokio::test]
async fn group_schema_keeps_its_pinned_attributes() {
    let (status, headers, body) = send(&format!("/scim/v2/Schemas/{GROUP_SCHEMA}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let schema = document(&body);
    assert_eq!(
        schema["meta"]["location"],
        "/scim/v2/Schemas/urn:ietf:params:scim:schemas:core:2.0:Group"
    );
    assert_eq!(attribute_names(&schema), ["displayName", "members"]);
    let attributes = schema["attributes"].as_array().unwrap();
    assert!(attributes[0]["required"].as_bool().unwrap());
    assert_eq!(attributes[0]["uniqueness"], "none");
    assert!(attributes[1]["multiValued"].as_bool().unwrap());
    assert_eq!(
        sub_attribute_names(&attributes[1]),
        vec!["value", "display", "type"]
    );
    let member_type = attributes[1]["subAttributes"][2]["description"]
        .as_str()
        .unwrap();
    assert!(member_type.contains("Only members of type User are honored"));
}

#[rstest]
#[case::unknown("nope")]
#[case::greedy("a/b/c")]
#[tokio::test]
async fn unknown_schema_uris_reach_the_handler(#[case] id: &str) {
    let (status, headers, body) = send(&format!("/scim/v2/Schemas/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(content_type(&headers), "application/json");
    assert_eq!(
        document(&body),
        json!({"detail": {"error": format!("Schema not found: {id}")}})
    );
}

#[rstest]
#[case::plain(
    "/scim/v2/ServiceProviderConfig",
    "http://oracle.example/scim/v2/ServiceProviderConfig"
)]
#[case::query(
    "/scim/v2/ServiceProviderConfig?x=1",
    "http://oracle.example/scim/v2/ServiceProviderConfig?x=1"
)]
#[tokio::test]
async fn provider_config_reports_patch_only(#[case] path: &str, #[case] location: &str) {
    let (status, headers, body) = send(path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    assert_eq!(document(&body), expected_provider_config(location));
}

#[tokio::test]
async fn resource_type_locations_follow_the_root_path() {
    let (status, headers, body) = send_at_root("/scim/v2/ResourceTypes").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let listing = document(&body);
    assert_eq!(
        listing["Resources"][0]["meta"]["location"],
        "http://oracle.example/api/scim/v2/ResourceTypes/User"
    );
    assert_eq!(
        listing["Resources"][1]["meta"]["location"],
        "http://oracle.example/api/scim/v2/ResourceTypes/Group"
    );
}

#[tokio::test]
async fn provider_config_location_follows_the_root_path() {
    let (status, headers, body) = send_at_root("/scim/v2/ServiceProviderConfig").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    assert_eq!(
        document(&body)["meta"]["location"],
        "http://oracle.example/api/scim/v2/ServiceProviderConfig"
    );
}

#[tokio::test]
async fn unsupported_methods_answer_an_empty_405() {
    let request = Request::post("/scim/v2")
        .header(header::HOST, "oracle.example")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = answer(request).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers.get(header::ALLOW).unwrap(), "GET,HEAD");
    assert!(body.is_empty());
}

#[rstest]
#[case::trailing_slash("/scim/v2/ResourceTypes/")]
#[case::empty_schema_uri("/scim/v2/Schemas/")]
#[tokio::test]
async fn unmatched_discovery_paths_are_404(#[case] path: &str) {
    let (status, headers, body) = send(path).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(headers.get(header::CONTENT_TYPE).is_none());
    assert!(body.is_empty());
}
