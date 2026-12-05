#![cfg(test)]

use super::{SpecLoader, preview_openapi_tools};
use betterlite_mcp::openapi_tools::document::OpenApiDocument;
use betterlite_mcp::openapi_tools::error::OpenApiError;
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;
use std::future::{Future, ready};
use tokio::fs::write;

struct Spec(&'static str);
impl SpecLoader for Spec {
    fn load(&self, location: &str) -> impl Future<Output = Result<OpenApiDocument, OpenApiError>> {
        assert_eq!(location, "test-spec");
        ready(serde_json::from_str(self.0).map_err(|source| OpenApiError::Json { source }))
    }
}

#[tokio::test]
async fn ordered_tools_and_schema() {
    let loader = Spec(
        r##"{"paths":{"/test-z":{"patch":{"summary":"patch summary"},"head":{},"put":{"description":"put description","summary":"ignored"},"post":{"operationId":"Test Duplicate!","description":"","summary":"post summary"},"get":{"operationId":"Test Duplicate!","parameters":[{"$ref":"#/components/parameters/test-id"}]}},"/test-a":{"delete":{"operationId":"Test Duplicate!"}}},"components":{"parameters":{"test-id":{"name":"test-id","in":"query","required":true,"schema":{"type":"integer"}}}}}"##,
    );
    let result = preview_openapi_tools("test-spec", &loader).await;
    let encoded = serde_json::to_string(&result).unwrap();
    let actual: Json = serde_json::from_str(&encoded).unwrap();
    let expected: Json = serde_json::from_str(include_str!("fixtures/ordered.json")).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn duplicate_suffix_truncates_base() {
    let name = "A".repeat(128);
    let source = format!(
        r#"{{"paths":{{"/test":{{"get":{{"operationId":"{name}"}},"post":{{"operationId":"{name}"}},"put":{{"operationId":"{name}"}}}}}}}}"#
    );
    let document = serde_json::from_str(&source).unwrap();
    let tools = super::document_tools(&document);
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>(),
        [
            "a".repeat(128),
            format!("{}_2", "a".repeat(126)),
            format!("{}_3", "a".repeat(126))
        ]
    );
}

#[rstest]
#[case::empty("{}")]
#[case::empty_paths(r#"{"paths":{}}"#)]
#[tokio::test]
async fn empty_spec(#[case] source: &'static str) {
    let result = preview_openapi_tools("test-spec", &Spec(source)).await;
    assert!(result.tools.is_empty());
    assert_eq!(result.error, None);
    assert_eq!(result.message, "Found 0 tools from OpenAPI spec");
}

#[tokio::test]
async fn malformed_spec_is_error_data() {
    let result = preview_openapi_tools("test-spec", &Spec("{")).await;
    assert!(result.tools.is_empty());
    assert_eq!(result.error, Some(true));
    assert!(result.message.starts_with("Failed to load OpenAPI spec: "));
}

#[tokio::test]
async fn native_loader_missing_file() {
    use super::OpenApiLoader;
    use betterlite_config::{proxy::ProxyPolicy, tls::Verification, types::ProxyTrust};
    use betterlite_http::proxy::{ProxiedClient, base_builder, limits::TransportLimits};
    use betterlite_http::user_url::{
        fetch::UserUrlFetcher,
        validate::{SystemResolver, UrlValidator},
    };
    use std::{collections::BTreeMap, sync::Arc};
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let loader = OpenApiLoader {
        fetcher: UserUrlFetcher {
            validator: UrlValidator::new(SystemResolver, &[], &Verification::Enabled),
            validation: true,
        },
        client: ProxiedClient::build(base_builder(), &policy, TransportLimits::DEFAULT).unwrap(),
    };
    let directory = tempfile::tempdir().unwrap();
    let location = directory.path().join("test-missing.json");
    let path = location.to_str().unwrap();
    let response = preview_openapi_tools(path, &loader).await;
    assert_eq!(response.error, Some(true));
    assert!(response.tools.is_empty());
    assert_eq!(
        response.message,
        format!("Failed to load OpenAPI spec: OpenAPI spec not found at {path}")
    );
    write(&location, r#"{"paths":{"/test":{"get":{}}}}"#)
        .await
        .unwrap();
    let success = preview_openapi_tools(path, &loader).await;
    assert_eq!(success.tools.first().unwrap().name, "get__test");
}
