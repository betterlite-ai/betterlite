#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use rstest::rstest;
use secrecy::SecretString;
use std::sync::Arc;
use uuid::Uuid;

use super::{AzureAi, HostedConfig, HostedError};
use crate::api::rerank_contracts::{
    BaseRerankConfig as _, EnvironmentRequest, Headers, MapCohereRerankParams, Params,
    RerankLogging, RerankProviderResponse, ResponseTransform,
};

#[test]
fn supported_names() {
    assert_eq!(
        HostedConfig::Azure(AzureAi::default()).supported_rerank_params(""),
        [
            "query",
            "documents",
            "top_n",
            "max_chunks_per_doc",
            "rank_fields",
            "return_documents"
        ]
    );
    assert_eq!(
        HostedConfig::Fireworks.supported_rerank_params(""),
        ["query", "documents", "top_n", "return_documents"]
    );
}

#[rstest]
#[case::azure("azure")]
#[case::fireworks("fireworks")]
fn header_overrides(#[case] provider: &str) {
    let headers = Headers::from([
        ("Authorization".to_owned(), "caller".to_owned()),
        ("x-extra".to_owned(), "sent".to_owned()),
    ]);
    let key = SecretString::from("given");
    let request = EnvironmentRequest {
        headers: &headers,
        model: "model",
        api_key: Some(&key),
        optional_params: None,
        litellm_params: None,
    };
    let mut expected = headers.clone();
    let result = if provider == "azure" {
        expected.insert("accept".to_owned(), "application/json".to_owned());
        expected.insert("content-type".to_owned(), "application/json".to_owned());
        HostedConfig::Azure(AzureAi::default())
            .validate_environment(request)
            .unwrap()
    } else {
        expected.insert("Content-Type".to_owned(), "application/json".to_owned());
        HostedConfig::Fireworks
            .validate_environment(request)
            .unwrap()
    };
    assert_eq!(result, expected);
}

#[test]
fn fireworks_defaults() {
    assert_eq!(
        HostedConfig::Fireworks.get_complete_url(None, "", None),
        "https://api.fireworks.ai/inference/v1/rerank"
    );
    assert_eq!(
        HostedConfig::Fireworks.get_complete_url(Some("http://local/rerank/"), "", None),
        "http://local/rerank"
    );
    let request = EnvironmentRequest {
        headers: &Headers::new(),
        model: "model",
        api_key: None,
        optional_params: None,
        litellm_params: None,
    };
    assert!(
        HostedConfig::Fireworks
            .validate_environment(request)
            .unwrap_err()
            .to_string()
            .contains("FIREWORKS_API_KEY")
    );
}

#[test]
fn fireworks_reply_defaults() {
    let raw = RerankProviderResponse {
        status_code: 200,
        headers: Headers::new(),
        body: br#"{"results":[{"index":1,"relevance_score":1,"document":{"text":"selected"}}]}"#
            .to_vec(),
    };
    let reply = HostedConfig::Fireworks
        .transform_rerank_response(
            RerankResponse::default(),
            ResponseTransform {
                model: "model",
                raw_response: &raw,
                logging: &mut RerankLogging::default(),
                api_key: None,
                request_data: &Params::new(),
                optional_params: &Params::new(),
                litellm_params: &Params::new(),
            },
        )
        .unwrap();
    Uuid::parse_str(&reply.id.unwrap()).unwrap();
    let hit = reply.results.unwrap().pop().unwrap();
    assert_eq!(hit.document.unwrap().text, "selected");
    assert_eq!(
        reply.meta.unwrap().tokens.unwrap().unwrap().input_tokens,
        Some(Some(0))
    );
}

#[rstest]
#[case::none(None, None)]
#[case::english(
    Some("offer-cohere-rerank-eng-paygo"),
    Some("azure_ai/cohere-rerank-v3-english")
)]
#[case::multilingual(
    Some("offer-cohere-rerank-mul-paygo"),
    Some("azure_ai/cohere-rerank-v3-multilingual")
)]
#[case::other(Some("other"), Some("other"))]
fn azure_hidden_model(#[case] group: Option<&str>, #[case] model: Option<&str>) {
    let mut headers = Headers::new();
    if let Some(name) = group {
        headers.insert("azureml-model-group".to_owned(), name.to_owned());
    }
    let raw = RerankProviderResponse {
        status_code: 200,
        headers,
        body: br#"{"id":"id","results":[]}"#.to_vec(),
    };
    let reply = HostedConfig::Azure(AzureAi::default())
        .transform_rerank_response(
            RerankResponse::default(),
            ResponseTransform {
                model: "model",
                raw_response: &raw,
                logging: &mut RerankLogging::default(),
                api_key: None,
                request_data: &Params::new(),
                optional_params: &Params::new(),
                litellm_params: &Params::new(),
            },
        )
        .unwrap();
    let expected = model.map_or(Json::Null, |name| Json::Text(name.to_owned()));
    assert_eq!(reply.hidden_params.get("model"), Some(&expected));
    assert_eq!(reply.id.as_deref(), Some("id"));
}

#[test]
fn azure_omitted_return_documents() {
    let fields = [String::from("title")];
    let docs = [RerankDocument::Text(String::from("example"))];
    let mapped = HostedConfig::Azure(AzureAi::default())
        .map_cohere_rerank_params(MapCohereRerankParams {
            non_default_params: &mut Params::new(),
            model: "rerank",
            drop_params: false,
            query: "query",
            documents: &docs,
            custom_llm_provider: Some("azure_ai"),
            top_n: None,
            rank_fields: Some(&fields),
            return_documents: None,
            max_chunks_per_doc: Some(0),
            max_tokens_per_doc: None,
            instruction: None,
        })
        .unwrap();
    let expected: Params = serde_json::from_str(
        r#"{"documents":["example"],"query":"query","rank_fields":["title"],"max_chunks_per_doc":0}"#,
    ).unwrap();
    assert_eq!(mapped, expected);
}

#[rstest]
#[case::absent(None)]
#[case::relative(Some("relative/v1"))]
#[tokio::test]
async fn azure_requires_absolute_url(#[case] base: Option<&str>) {
    let secrets = live_with_reader(Arc::default(), None, Arc::default());
    let key = SecretString::from("explicit");
    let result = AzureAi::for_send(base, Some(&key), None, &secrets).await;
    assert!(matches!(result, Err(HostedError::Base(_))));
}
