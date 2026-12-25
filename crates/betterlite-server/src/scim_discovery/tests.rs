#![cfg(test)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, header};
use rstest::rstest;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::from_slice;
use serde_json::value::RawValue;
use tower::ServiceExt as _;

use super::routes;
use crate::middleware::request_root_paths::RequestRootPath;
use crate::routes::tests::{empty_config, state_for};

const LIST_RESPONSE: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
const RESOURCE_TYPE_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:ResourceType";
const SCHEMA_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Schema";
const PROVIDER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:ServiceProviderConfig";
const USER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const GROUP_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
const USER_LOCATION: &str = "/scim/v2/Schemas/urn:ietf:params:scim:schemas:core:2.0:User";
const USER_ATTRIBUTES: [&str; 8] = [
    "userName",
    "name",
    "displayName",
    "emails",
    "active",
    "groups",
    "entitlements",
    "roles",
];
const GROUP_ATTRIBUTES: [&str; 2] = ["displayName", "members"];
const EXPECTED_RESOURCE_TYPES: [(&str, &str, &str, &str, &str); 2] = [
    (
        "User",
        "User Account",
        "/Users",
        USER_SCHEMA,
        "http://oracle.example/scim/v2/ResourceTypes/User",
    ),
    (
        "Group",
        "Group",
        "/Groups",
        GROUP_SCHEMA,
        "http://oracle.example/scim/v2/ResourceTypes/Group",
    ),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListResponse<T> {
    schemas: Vec<String>,
    #[serde(rename = "totalResults")]
    total_results: usize,
    #[serde(rename = "Resources")]
    resources: Vec<T>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceTypeBody {
    schemas: Vec<String>,
    id: String,
    name: String,
    description: Option<String>,
    endpoint: String,
    schema: String,
    meta: MetaBody,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetaBody {
    location: String,
    #[serde(rename = "resourceType")]
    resource_type: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaBody {
    schemas: Vec<String>,
    id: String,
    name: String,
    description: Option<String>,
    attributes: Vec<AttributeBody>,
    meta: MetaBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AttributeBody {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    multi_valued: bool,
    description: Option<String>,
    required: bool,
    mutability: String,
    returned: String,
    uniqueness: String,
    sub_attributes: Option<Vec<Self>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FeatureBody {
    supported: bool,
    max_operations: Option<u64>,
    max_payload_size: Option<u64>,
    max_results: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProviderConfigBody {
    schemas: Vec<String>,
    patch: FeatureBody,
    bulk: FeatureBody,
    filter: FeatureBody,
    change_password: FeatureBody,
    sort: FeatureBody,
    etag: FeatureBody,
    authentication_schemes: Option<Box<RawValue>>,
    meta: MetaBody,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorBody {
    detail: ErrorDetail,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorDetail {
    error: String,
}

fn application() -> Router {
    let config = empty_config();
    routes(&state_for(&config))
}

async fn answer(request: Request) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = application().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, body.to_vec())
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

fn document<T>(body: &[u8]) -> T
where
    T: DeserializeOwned,
{
    from_slice(body).unwrap()
}

fn content_type(headers: &HeaderMap) -> &str {
    headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap()
}

fn attribute_names(attributes: &[AttributeBody]) -> Vec<&str> {
    attributes
        .iter()
        .map(|attribute| attribute.name.as_str())
        .collect()
}

fn sub_attribute_names(attribute: &AttributeBody) -> Vec<&str> {
    attribute_names(attribute.sub_attributes.as_deref().unwrap())
}

fn assert_resource_type(record: &ResourceTypeBody, expected: (&str, &str, &str, &str, &str)) {
    let (id, description, endpoint, schema, location) = expected;
    assert_eq!(record.schemas, [RESOURCE_TYPE_SCHEMA]);
    assert_eq!(record.id, id);
    assert_eq!(record.name, id);
    assert_eq!(record.description.as_deref(), Some(description));
    assert_eq!(record.endpoint, endpoint);
    assert_eq!(record.schema, schema);
    assert_eq!(record.meta.location, location);
    assert_eq!(record.meta.resource_type, "ResourceType");
}

fn assert_resource_types(listing: &ListResponse<ResourceTypeBody>) {
    assert_eq!(listing.schemas, [LIST_RESPONSE]);
    assert_eq!(listing.total_results, EXPECTED_RESOURCE_TYPES.len());
    assert_eq!(listing.resources.len(), EXPECTED_RESOURCE_TYPES.len());
    listing
        .resources
        .iter()
        .zip(EXPECTED_RESOURCE_TYPES)
        .for_each(|(record, expected)| assert_resource_type(record, expected));
}

#[rstest]
#[case::plain("/scim/v2")]
#[case::trailing_slash("/scim/v2/")]
#[tokio::test]
async fn base_aliases_list_the_resource_types(#[case] path: &str) {
    let (status, headers, body) = send(path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    assert_resource_types(&document(&body));
}

#[tokio::test]
async fn resource_types_route_lists_the_resource_types() {
    let (status, headers, body) = send("/scim/v2/ResourceTypes").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    assert_resource_types(&document(&body));
}

#[rstest]
#[case::user("User", 0)]
#[case::group("Group", 1)]
#[tokio::test]
async fn single_resource_type_returns_one_record(#[case] id: &str, #[case] index: usize) {
    let (status, headers, body) = send(&format!("/scim/v2/ResourceTypes/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let record: ResourceTypeBody = document(&body);
    assert_eq!(record.id, id);
    assert_resource_type(&record, EXPECTED_RESOURCE_TYPES[index]);
}

#[rstest]
#[case::unknown("Nope")]
#[case::other_case("user")]
#[tokio::test]
async fn unknown_resource_type_is_a_404_detail(#[case] id: &str) {
    let (status, headers, body) = send(&format!("/scim/v2/ResourceTypes/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(content_type(&headers), "application/json");
    let error: ErrorBody = document(&body);
    assert_eq!(error.detail.error, format!("ResourceType not found: {id}"));
}

#[tokio::test]
async fn schema_list_carries_both_core_schemas() {
    let (status, headers, body) = send("/scim/v2/Schemas").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let listing: ListResponse<SchemaBody> = document(&body);
    assert_eq!(listing.schemas, [LIST_RESPONSE]);
    assert_eq!(listing.total_results, 2);
    let ids: Vec<&str> = listing
        .resources
        .iter()
        .map(|schema| schema.id.as_str())
        .collect();
    assert_eq!(ids, [USER_SCHEMA, GROUP_SCHEMA]);
}

#[tokio::test]
async fn user_schema_keeps_its_pinned_attributes() {
    let (status, headers, body) = send(&format!("/scim/v2/Schemas/{USER_SCHEMA}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let schema: SchemaBody = document(&body);
    assert_eq!(schema.schemas, [SCHEMA_SCHEMA]);
    assert_eq!(
        (schema.id.as_str(), schema.name.as_str()),
        (USER_SCHEMA, "User")
    );
    assert_eq!(schema.description.as_deref(), Some("User Account"));
    assert_eq!(schema.meta.location, USER_LOCATION);
    assert_eq!(schema.meta.resource_type, "Schema");
    assert_eq!(attribute_names(&schema.attributes), USER_ATTRIBUTES);
    let attributes = &schema.attributes;
    assert!(attributes[0].required);
    assert_eq!(attributes[0].uniqueness, "server");
    assert_eq!(attributes[0].returned, "default");
    assert_eq!(
        sub_attribute_names(&attributes[1]),
        ["givenName", "familyName", "formatted"]
    );
    assert_eq!(
        sub_attribute_names(&attributes[3]),
        ["value", "type", "primary"]
    );
    assert_eq!(attributes[4].kind, "boolean");
    assert_eq!(attributes[5].mutability, "readOnly");
    assert!(attributes[5].multi_valued);
    assert_eq!(sub_attribute_names(&attributes[5]), ["value", "display"]);
    assert_eq!(
        sub_attribute_names(&attributes[6]),
        ["value", "display", "type", "primary"]
    );
    assert_eq!(
        sub_attribute_names(&attributes[7]),
        ["value", "display", "type", "primary"]
    );
}

#[tokio::test]
async fn nested_schema_attributes_keep_the_null_sub_attributes_dump() {
    let (_, _, body) = send(&format!("/scim/v2/Schemas/{USER_SCHEMA}")).await;
    let schema: SchemaBody = document(&body);
    let leaves: Vec<&AttributeBody> = schema
        .attributes
        .iter()
        .flat_map(|attribute| {
            attribute.sub_attributes.as_deref().map_or_else(
                || vec![attribute],
                |sub_attributes| sub_attributes.iter().collect(),
            )
        })
        .collect();
    assert!(leaves.iter().all(|leaf| leaf.sub_attributes.is_none()));
}

#[tokio::test]
async fn group_schema_keeps_its_pinned_attributes() {
    let (status, headers, body) = send(&format!("/scim/v2/Schemas/{GROUP_SCHEMA}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let schema: SchemaBody = document(&body);
    assert_eq!(schema.id, GROUP_SCHEMA);
    assert_eq!(schema.name, "Group");
    assert_eq!(schema.description.as_deref(), Some("Group"));
    assert_eq!(
        schema.meta.location,
        "/scim/v2/Schemas/urn:ietf:params:scim:schemas:core:2.0:Group"
    );
    assert_eq!(schema.meta.resource_type, "Schema");
    assert_eq!(attribute_names(&schema.attributes), GROUP_ATTRIBUTES);
    let attributes = &schema.attributes;
    assert!(attributes[0].required);
    assert_eq!(attributes[0].uniqueness, "none");
    assert!(attributes[1].multi_valued);
    assert_eq!(
        sub_attribute_names(&attributes[1]),
        ["value", "display", "type"]
    );
    let member_type = attributes[1].sub_attributes.as_deref().unwrap()[2]
        .description
        .as_deref()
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
    let error: ErrorBody = document(&body);
    assert_eq!(error.detail.error, format!("Schema not found: {id}"));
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
    let config: ProviderConfigBody = document(&body);
    assert_eq!(config.schemas, [PROVIDER_SCHEMA]);
    assert!(config.patch.supported);
    assert!(config.patch.max_operations.is_none());
    assert!(config.patch.max_payload_size.is_none());
    assert!(config.patch.max_results.is_none());
    assert!(!config.bulk.supported);
    assert!(!config.filter.supported);
    assert!(!config.change_password.supported);
    assert!(!config.sort.supported);
    assert!(!config.etag.supported);
    assert!(config.authentication_schemes.is_none());
    assert_eq!(config.meta.location, location);
    assert_eq!(config.meta.resource_type, "ServiceProviderConfig");
}

#[tokio::test]
async fn resource_type_locations_follow_the_root_path() {
    let (status, headers, body) = send_at_root("/scim/v2/ResourceTypes").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let listing: ListResponse<ResourceTypeBody> = document(&body);
    let locations: Vec<&str> = listing
        .resources
        .iter()
        .map(|record| record.meta.location.as_str())
        .collect();
    assert_eq!(
        locations,
        [
            "http://oracle.example/api/scim/v2/ResourceTypes/User",
            "http://oracle.example/api/scim/v2/ResourceTypes/Group",
        ]
    );
}

#[tokio::test]
async fn provider_config_location_follows_the_root_path() {
    let (status, headers, body) = send_at_root("/scim/v2/ServiceProviderConfig").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/scim+json");
    let config: ProviderConfigBody = document(&body);
    assert_eq!(
        config.meta.location,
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
