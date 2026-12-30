#![cfg(test)]

use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::vector_search_execution::config::{
    Params, ResponseHeaders, SearchConfig, SearchQuery, SearchRequest, VectorStoreLogging,
    VectorStoreResponse,
};
use betterlite_core::api::vector_store_http_create_read::config::CreateReadConfig as _;
use betterlite_core::api::vector_store_http_write::config::{WriteConfig, WriteParams};
use betterlite_models::decisions::Json;
use betterlite_openai::vector_stores::Headers;
use http::Response;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::{deployment, support::Fixture};
use crate::vertex_service_dispatch::retrieval::{Backend, Retrieval};

#[rstest]
#[case::create(false, r#""https://rag.example""#, Some("https://rag.example"))]
#[case::search(true, r#""https://rag.example""#, Some("https://rag.example"))]
#[case::null_base(true, "null", None)]
fn retrieval_loads_only_applicable_deployment_fields(
    #[case] search: bool,
    #[case] base: &str,
    #[case] expected_base: Option<&str>,
) {
    let fields = format!(
        r#"{{"api_base":{base},"vertex_ai_project":"registered","vertex_ai_location":"us-east4",
        "vertex_ai_credentials":{{"type":"impersonated_service_account"}}}}"#
    );
    let params: Params = serde_json::from_str(&fields).unwrap();
    let prepared = Retrieval::deployment(&VertexSettings::default(), &params, search).unwrap();
    assert_eq!(prepared.api_base.as_deref(), expected_base);
    assert_eq!(prepared.project.as_deref(), search.then_some("registered"));
    assert_eq!(prepared.location.as_deref(), search.then_some("us-east4"));
    assert_eq!(prepared.credentials.is_some(), search);
}

#[rstest]
#[case::credential_list("vertex_credentials", "[]")]
#[case::alias_list("vertex_ai_credentials", "[]")]
#[case::project_object("vertex_project", "{}")]
#[case::region_bool("vertex_ai_location", "true")]
#[case::base_object("api_base", "{}")]
#[case::endpoint_text("custom_endpoint", r#""true""#)]
fn retrieval_rejects_malformed_deployment_fields(#[case] field: &str, #[case] raw: &str) {
    let params: Params = serde_json::from_str(&format!(r#"{{"{field}":{raw}}}"#)).unwrap();
    let error = Retrieval::deployment(&VertexSettings::default(), &params, true).unwrap_err();
    assert!(error.to_string().contains(field));
}

#[test]
fn retrieval_validates_aliases_even_with_a_primary_credential() {
    let params: Params =
        serde_json::from_str(r#"{"vertex_credentials":"primary.json","vertex_ai_credentials":[]}"#)
            .unwrap();
    let error = Retrieval::deployment(&VertexSettings::default(), &params, true).unwrap_err();
    assert!(error.to_string().contains("vertex_ai_credentials"));
}

#[test]
fn retrieval_loads_boolean_custom_endpoint() {
    let params: Params = serde_json::from_str(r#"{"custom_endpoint":true}"#).unwrap();
    let prepared = Retrieval::deployment(&VertexSettings::default(), &params, true).unwrap();
    assert!(prepared.custom_endpoint);
}

#[rstest]
#[case::rag(
    Backend::Rag,
    "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1:retrieveContexts",
    br#"{"contexts":{"contexts":[{"text":"chunk","sourceUri":"gs://docs/a"}]}}"#
)]
#[case::discovery(
    Backend::Discovery,
    "https://discoveryengine.googleapis.com/v1/projects/p/locations/us-central1/collections/default_collection/dataStores/docs/servingConfigs/default_config:search",
    br#"{"results":[{"chunk":{"id":"a","content":"chunk"}}]}"#
)]
#[tokio::test]
async fn authenticated_search_uses_backend_records(
    #[case] backend: Backend,
    #[case] expected: &str,
    #[case] content: &[u8],
) {
    let fixture = Fixture::new(&[]);
    let config = Retrieval::authorize(
        backend,
        deployment("a", "p"),
        fixture.services().credentials,
        fixture.services().local,
    )
    .await
    .unwrap();
    let params: Params =
        serde_json::from_str(r#"{"vector_store_id":"docs","vertex_project":"spoofed"}"#).unwrap();
    check_search_headers(&config, &params);
    let base = SearchConfig::complete_url(&config, &params).unwrap();
    let mut logging = VectorStoreLogging::default();
    let (url, body) = config
        .transform_search_request(SearchRequest {
            vector_store_id: "docs",
            query: &SearchQuery::Sequence(vec!["find".to_owned(), "me".to_owned()]),
            optional_params: &Params::new(),
            api_base: &base,
            logging: &mut logging,
            litellm_params: &params,
            extra_body: None,
        })
        .unwrap();
    assert_eq!(url, expected);
    check_search_request(&config, backend, &body);
    check_search_reply(&config, content, &mut logging);
}

fn check_search_request(config: &Retrieval, backend: Backend, body: &Params) {
    match backend {
        Backend::Rag => {
            assert!(
                serde_json::to_string(body)
                    .unwrap()
                    .contains("projects/p/locations/us-central1/ragCorpora/docs")
            );
            config.validate_create().unwrap();
        }
        Backend::Discovery => {
            assert_eq!(body["query"], Json::Text("find me".to_owned()));
            config.validate_create().unwrap_err();
        }
    }
}

fn check_search_headers(config: &dyn SearchConfig, params: &Params) {
    let caller = Headers::from([
        ("authorization".to_owned(), SecretString::from("caller")),
        ("X-Id".to_owned(), SecretString::from("trace")),
    ]);
    let headers = config.validate_environment(caller, params).unwrap();
    assert_eq!(headers.len(), 3);
    assert_eq!(headers["Authorization"].expose_secret(), "Bearer tok-a");
    assert_eq!(headers["X-Id"].expose_secret(), "trace");
    assert_eq!(headers["Content-Type"].expose_secret(), "application/json");
}

fn check_search_reply(config: &dyn SearchConfig, content: &[u8], logging: &mut VectorStoreLogging) {
    let raw = VectorStoreResponse {
        status_code: 200,
        headers: ResponseHeaders::new(),
        body: content.to_vec(),
    };
    let result = config.transform_search_response(&raw, logging).unwrap();
    assert_eq!(result.search_query.as_deref(), Some("find me"));
    assert_eq!(result.data.unwrap().len(), 1);
    let error = config.error_class("quota", 429, Params::new());
    assert_eq!(error.status_code, 429);
    assert_eq!(error.message, "quota");
    assert!(!error.status_code_is_synthesized);
}

#[tokio::test]
async fn corpus_creation_uses_rag_body_and_openai_response() {
    let fixture = Fixture::new(&[]);
    let config = Retrieval::authorize(
        Backend::Rag,
        deployment("a", "p"),
        fixture.services().credentials,
        fixture.services().local,
    )
    .await
    .unwrap();
    let params: Params =
        serde_json::from_str(r#"{"name":"docs","metadata":{"owner":"reader"}}"#).unwrap();
    let plan = config.corpus(&params).unwrap();
    assert_eq!(plan.body.display_name.as_deref(), Some("docs"));
    assert_eq!(plan.body.labels.unwrap()["owner"], "reader");
    let write = config.provider();
    let args = WriteParams {
        api_key: None,
        api_base: None,
        ssl_verify: None,
    };
    let url = write.complete_url(&args).unwrap();
    assert_eq!(url, plan.url);
    assert_eq!(
        url,
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/ragCorpora"
    );
    assert_eq!(
        write.validate_environment(Headers::new(), &args)["Authorization"].expose_secret(),
        "Bearer tok-a"
    );
    check_created_corpus(write);
}

fn check_created_corpus(write: &dyn WriteConfig) {
    let response = Response::new(
        br#"{"name":"projects/p/locations/us-central1/ragCorpora/9","display_name":"docs"}"#
            .to_vec(),
    );
    let Json::Object(result) = write.transform_create_response(&response).unwrap() else {
        panic!("expected corpus");
    };
    assert_eq!(result["id"], Json::Text("9".to_owned()));
    assert_eq!(result["name"], Json::Text("docs".to_owned()));
    let failure = write
        .transform_create_response(&Response::new(b"bad".to_vec()))
        .unwrap_err();
    assert_eq!(failure.status_code, 502);
    assert_eq!(
        write.error_class("offline", 503, Params::new()).message,
        "offline"
    );
}

#[tokio::test]
async fn discovery_distinguishes_invalid_query_from_unreadable_results() {
    use betterlite_core::api::vector_search_execution::error::SearchError;

    let fixture = Fixture::new(&[]);
    let config = Retrieval::authorize(
        Backend::Discovery,
        deployment("a", "p"),
        fixture.services().credentials,
        fixture.services().local,
    )
    .await
    .unwrap();
    let mut logging = VectorStoreLogging::default();
    let reply = VectorStoreResponse {
        status_code: 200,
        headers: ResponseHeaders::new(),
        body: b"bad".to_vec(),
    };
    assert!(matches!(
        config.transform_search_response(&reply, &mut logging),
        Err(SearchError::Direct(_))
    ));
    logging
        .model_call_details
        .insert("query".to_owned(), Json::Bool(false));
    assert!(matches!(
        config.transform_search_response(&reply, &mut logging),
        Err(SearchError::Field {
            field: "query",
            expected: "a string"
        })
    ));
}
