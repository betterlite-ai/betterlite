use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use tokio::time::timeout;

use super::*;
use crate::embedding_rerank_providers::EmbeddingRerankRequest;
use crate::operation::{ChatOperation, EmbeddingOperation, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

// the one runtime the server builds at startup, empty of family credentials in these cases
fn runtime() -> Arc<RegionalRuntime> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .unwrap();
    Arc::new(
        RegionalRuntime::new(
            &config,
            &client(),
            Arc::new(ModelCatalog::default()),
            Arc::new(config.sections.user_url_policy.clone()),
            LiveSecrets {
                lookup: Arc::new(SecretLookup::environment_only()),
                environment: Arc::default(),
            },
        )
        .unwrap(),
    )
}

fn gateway(model: &str, api_base: &str, api_key: Option<&str>) -> Deployment {
    let mut deployed = deployment(model, api_base, api_key);
    deployed.regional = Some(runtime());
    deployed
}

fn family(slug: &str) -> EmbeddingRerank {
    EmbeddingRerank::from_slug(slug).unwrap()
}

#[test]
fn the_adapter_refuses_its_own_unit_request() {
    let request = OperationRequest::EmbeddingRerank(EmbeddingRerankRequest);
    let refused = family("cohere").prepare(
        &request,
        &gateway("embed-v4.0", "https://host", None),
        &catalog(),
    );
    assert!(matches!(
        refused,
        Err(OperationError::UnavailableAdapter { .. })
    ));
}

#[test]
fn a_family_preparation_failure_reaches_the_caller_as_an_unsupported_operation() {
    let embedding = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("embed-v4.0"),
        request: serde_json::from_str(r#"{"input":"hi"}"#).unwrap(),
    }));
    let mut deployed = gateway("embed-v4.0", "https://host", Some("key"));
    deployed.api_base = String::from("not a url");
    let refused = family("cohere").prepare(&embedding, &deployed, &catalog());
    assert!(matches!(
        refused,
        Err(OperationError::UnsupportedOperation { provider, operation })
            if provider == "embedding_rerank" && operation == "prepare"
    ));
}

// the jina fallback fills a base only for Jina, so an Infinity deployment without one stays unresolvable
#[test]
fn an_infinity_embedding_without_a_base_is_refused() {
    let embedding = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("infinity-embedding"),
        request: serde_json::from_str(r#"{"input":"hi"}"#).unwrap(),
    }));
    let mut deployed = gateway("infinity-embedding", "https://host", None);
    deployed.api_base = String::new();
    let refused = family("infinity").prepare(&embedding, &deployed, &catalog());
    assert!(matches!(
        refused,
        Err(OperationError::UnsupportedOperation { provider, operation })
            if provider == "embedding_rerank" && operation == "prepare"
    ));
}

#[test]
fn the_adapter_prepares_embeddings_from_the_deployment() {
    let embedding = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("embed-v4.0"),
        request: serde_json::from_str(r#"{"input":"hi"}"#).unwrap(),
    }));
    let prepared = family("cohere")
        .prepare(
            &embedding,
            &gateway("embed-v4.0", "https://host/v2/embed", Some("key")),
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::EmbeddingRerank(call) = prepared else {
        panic!("the embedding prepared call");
    };
    assert_eq!(url_of(&call), "https://host/v2/embed");
}

#[tokio::test]
async fn the_adapter_sends_and_decodes_a_family_chat() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let deployed = gateway("v2/command-r", &base, Some("key"));
    let request = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("v2/command-r"),
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}]}"#).unwrap(),
        control: ControlOptions::default(),
    }));
    let adapter = family("cohere");
    let prepared = adapter.prepare(&request, &deployed, &catalog()).unwrap();
    let (sent, answer) = timeout(EXCHANGE, async {
        tokio::join!(serve(&listener, 200, V2_CHAT_REPLY.as_bytes()), async {
            let upstream = adapter
                .execute(&client(), &prepared, &deployed)
                .await
                .unwrap();
            adapter.decode(&prepared, upstream)
        })
    })
    .await
    .unwrap();
    let lowered = sent.to_ascii_lowercase();
    assert!(sent.starts_with("POST / HTTP/1.1"));
    assert!(lowered.contains("authorization: bearer key"));
    assert!(sent.contains(r#""model":"command-r""#));
    let reply = chat_answer(answer.unwrap());
    assert_eq!(reply.choices[0].message.content.as_deref(), Some("hello"));
}

#[tokio::test]
async fn a_cohere_rerank_call_is_sent_and_projected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v2/rerank", listener.local_addr().unwrap());
    let mut fixture = RerankFixture::new(ProviderId::Cohere, "rerank-v3.5");
    fixture.setup.api_base = Some(base);
    let prepared = PreparedRequest::EmbeddingRerank(fixture.prepared());
    let deployed = deployment("rerank-v3.5", "https://host", Some("key"));
    let adapter = family("cohere");
    let (sent, answer) = timeout(EXCHANGE, async {
        tokio::join!(serve(&listener, 200, RERANK_REPLY.as_bytes()), async {
            let upstream = adapter
                .execute(&client(), &prepared, &deployed)
                .await
                .unwrap();
            adapter.decode(&prepared, upstream)
        })
    })
    .await
    .unwrap();
    assert!(sent.starts_with("POST /v2/rerank HTTP/1.1"));
    assert!(sent.contains(r#""query":"what""#));
    let result = rerank_result(answer.unwrap());
    let EmbeddingRerankResult::Rerank(reply) = result else {
        panic!("the rerank answer");
    };
    let results = reply.results.unwrap();
    assert_eq!(results[0].document.as_ref().unwrap().text, "doc");
}

#[tokio::test]
async fn a_jina_rerank_call_is_sent_and_projected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut fixture = RerankFixture::new(ProviderId::JinaAi, "jina-reranker-v2");
    fixture.setup.api_base = Some(base);
    let prepared = PreparedRequest::EmbeddingRerank(fixture.prepared());
    let deployed = deployment("jina-reranker-v2", "https://host", Some("key"));
    let reply = r#"{"id":"r-1","results":[{"index":0,"relevance_score":0.5,"document":{"text":"doc"}}],"usage":{"total_tokens":2}}"#;
    let adapter = family("jina_ai");
    let (sent, answer) = timeout(EXCHANGE, async {
        tokio::join!(serve(&listener, 200, reply.as_bytes()), async {
            let upstream = adapter
                .execute(&client(), &prepared, &deployed)
                .await
                .unwrap();
            adapter.decode(&prepared, upstream)
        })
    })
    .await
    .unwrap();
    assert!(sent.starts_with("POST /v1/rerank HTTP/1.1"));
    let result = rerank_result(answer.unwrap());
    let EmbeddingRerankResult::Rerank(decoded) = result else {
        panic!("the rerank answer");
    };
    let results = decoded.results.unwrap();
    assert_eq!(results[0].document.as_ref().unwrap().text, "doc");
}

#[tokio::test]
async fn an_infinity_rerank_call_is_sent_and_projected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut fixture = RerankFixture::new(ProviderId::Infinity, "infinity-rerank");
    fixture.setup.api_base = Some(base);
    let prepared = PreparedRequest::EmbeddingRerank(fixture.prepared());
    let deployed = deployment("infinity-rerank", "https://host", Some("key"));
    let reply = r#"{"id":"r-1","results":[{"index":0,"relevance_score":0.5}]}"#;
    let adapter = family("infinity");
    let (sent, answer) = timeout(EXCHANGE, async {
        tokio::join!(serve(&listener, 200, reply.as_bytes()), async {
            let upstream = adapter
                .execute(&client(), &prepared, &deployed)
                .await
                .unwrap();
            adapter.decode(&prepared, upstream)
        })
    })
    .await
    .unwrap();
    assert!(sent.starts_with("POST /rerank HTTP/1.1"));
    let result = rerank_result(answer.unwrap());
    let EmbeddingRerankResult::Rerank(decoded) = result else {
        panic!("the rerank answer");
    };
    assert_eq!(decoded.id.as_deref(), Some("r-1"));
}

#[tokio::test]
async fn a_voyage_rerank_call_is_sent_and_projected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut fixture = RerankFixture::new(ProviderId::Voyage, "rerank-2");
    fixture.setup.api_base = Some(base);
    let prepared = PreparedRequest::EmbeddingRerank(fixture.prepared());
    let deployed = deployment("rerank-2", "https://host", Some("key"));
    let adapter = family("voyage");
    let (sent, answer) = timeout(EXCHANGE, async {
        tokio::join!(
            serve(&listener, 200, VOYAGE_RERANK_REPLY.as_bytes()),
            async {
                let upstream = adapter
                    .execute(&client(), &prepared, &deployed)
                    .await
                    .unwrap();
                adapter.decode(&prepared, upstream)
            }
        )
    })
    .await
    .unwrap();
    assert!(sent.starts_with("POST /v1/rerank HTTP/1.1"));
    let result = rerank_result(answer.unwrap());
    let EmbeddingRerankResult::Rerank(reply) = result else {
        panic!("the rerank answer");
    };
    let results = reply.results.unwrap();
    assert_eq!(results[0].document.as_ref().unwrap().text, "doc");
}

#[tokio::test]
async fn a_cohere_embedding_call_is_sent_and_decoded() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v2/embed", listener.local_addr().unwrap());
    let mut fixture = EmbeddingFixture::new(ProviderId::Cohere, "embed-v4.0");
    fixture.setup.api_base = Some(base);
    let prepared = PreparedRequest::EmbeddingRerank(fixture.prepared());
    let deployed = deployment("embed-v4.0", "https://host", Some("key"));
    let adapter = family("cohere");
    let (sent, answer) = timeout(EXCHANGE, async {
        tokio::join!(
            serve(&listener, 200, COHERE_EMBEDDING_REPLY.as_bytes()),
            async {
                let upstream = adapter
                    .execute(&client(), &prepared, &deployed)
                    .await
                    .unwrap();
                adapter.decode(&prepared, upstream)
            }
        )
    })
    .await
    .unwrap();
    assert!(sent.starts_with("POST /v2/embed HTTP/1.1"));
    assert!(sent.contains(r#""texts":["hi"]"#));
    let reply = embedding_answer(answer.unwrap());
    assert_eq!(reply.usage.prompt_tokens, 2);
}
