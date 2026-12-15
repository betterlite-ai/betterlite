#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::studio_identity::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::vector_search_execution::config::{
    Params, SearchConfig as _, SearchQuery, SearchRequest, VectorStoreLogging, VectorStoreResponse,
};
use betterlite_core::api::vector_store_http_create_read::config::CreateReadConfig as _;
use betterlite_core::api::vector_store_http_write::config::WriteParams;
use betterlite_core::api::vector_store_http_write::service::{WriteRequest, WriteTransport as _};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::vector_stores::Headers;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use http::{HeaderMap, Method, Response};
use jiff::tz::TimeZone;
use secrecy::SecretString;
use tokio::task::JoinSet;

use super::{FileSearch, Transport};

#[test]
fn studio_search_plan() {
    let config = FileSearch {
        settings: Settings::default(),
        local: LocalTimeContext {
            zone: TimeZone::UTC,
        },
    };
    let params: Params = serde_json::from_str(
        r#"{"api_base":"https://studio.example","api_key":"key","model":"gemini/custom"}"#,
    )
    .unwrap();
    let headers = config
        .validate_environment(Headers::new(), &params)
        .unwrap();
    assert_eq!(
        headers
            .get("x-goog-api-key")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("key")
    );
    let base = config.complete_url(&params).unwrap();
    assert_eq!(base, "https://studio.example");
    let mut logging = VectorStoreLogging::default();
    let request = SearchRequest {
        vector_store_id: "fileSearchStores/f",
        query: &SearchQuery::Text("needle".to_owned()),
        optional_params: &Params::new(),
        api_base: &base,
        logging: &mut logging,
        litellm_params: &params,
        extra_body: None,
    };
    let (url, body) = config.transform_search_request(request).unwrap();
    assert_eq!(
        url,
        "https://studio.example/v1beta/models/custom:generateContent"
    );
    assert!(body.contains_key("tools"));
    assert_search_response(&config, &mut logging);
}

fn assert_search_response(config: &FileSearch, logging: &mut VectorStoreLogging) {
    let reply = VectorStoreResponse {
        status_code: 200,
        headers: BTreeMap::new(),
        body: br#"{"candidates":[]}"#.to_vec(),
    };
    let result = config.transform_search_response(&reply, logging).unwrap();
    assert_eq!(result.search_query.as_deref(), Some("needle"));
    let error = config.error_class("slow", 429, BTreeMap::new());
    assert_eq!(error.status_code, 429);
    assert_eq!(error.message, "slow");
}

#[test]
fn studio_create_plan() {
    let config = FileSearch {
        settings: Settings::default(),
        local: LocalTimeContext {
            zone: TimeZone::UTC,
        },
    };
    config.validate_create().unwrap();
    let provider = config.provider();
    let params = WriteParams {
        api_key: Some(SecretString::from("create-key")),
        api_base: Some("https://studio.example".to_owned()),
        ssl_verify: None,
    };
    let headers = provider.validate_environment(Headers::new(), &params);
    assert_eq!(
        headers
            .get("x-goog-api-key")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("create-key")
    );
    assert_eq!(
        provider.complete_url(&params).unwrap(),
        "https://studio.example/v1beta/fileSearchStores"
    );
    let response = Response::new(br#"{"name":"fileSearchStores/c","displayName":"docs"}"#.to_vec());
    let Json::Object(store) = provider.transform_create_response(&response).unwrap() else {
        panic!("expected a store record");
    };
    assert_eq!(
        store.get("id"),
        Some(&Json::Text("fileSearchStores/c".to_owned()))
    );
    let error = provider.error_class("unavailable", 503, BTreeMap::new());
    assert_eq!(error.status_code, 503);
    assert_eq!(error.message, "unavailable");
}

#[tokio::test]
async fn studio_wire_transport() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let timeout = client.limits.read_timeout;
    let payload = r#"{"displayName":"notes"}"#;
    let transport = Transport {
        client,
        studio_create: Some(payload.as_bytes().to_vec()),
    };
    assert_eq!(transport.default_timeout(), timeout);
    let server = serve(reply("201 Created", &[], "{}"), Duration::ZERO).unwrap();
    let request = WriteRequest {
        method: Method::POST,
        url: format!("http://{}/v1beta/fileSearchStores", server.address)
            .parse()
            .unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Json(br#"{"name":"notes"}"#.to_vec()),
        timeout: None,
    };
    let response = transport.send(request).await.unwrap();
    assert_eq!(response.status, 201);
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    let wire = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(wire.body, payload);
}

#[test]
fn exact_content_type_survives_authentication_headers() {
    let config = FileSearch {
        settings: Settings::default(),
        local: LocalTimeContext {
            zone: TimeZone::UTC,
        },
    };
    let mut caller = Headers::new();
    caller.insert(
        "Content-Type".to_owned(),
        SecretString::from("application/vnd.custom+json"),
    );
    let headers = config.headers(
        caller,
        Some(SecretString::from("key")),
        Some("gemini/custom".to_owned()),
    );
    assert_eq!(
        headers
            .get("Content-Type")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("application/vnd.custom+json")
    );
    assert!(!headers.contains_key("content-type"));
    assert_eq!(
        headers
            .get("x-goog-api-key")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("key")
    );
}

#[test]
fn rejects_studio_path_override() {
    let config = FileSearch {
        settings: Settings::default(),
        local: LocalTimeContext {
            zone: TimeZone::UTC,
        },
    };
    let params: Params = serde_json::from_str(r#"{"model":"gemini/../other"}"#).unwrap();
    let error = config.complete_url(&params).unwrap_err();
    assert!(error.to_string().contains("model"));
}
