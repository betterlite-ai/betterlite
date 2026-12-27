#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::semantic_router::service::CallerContext;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use betterlite_semantic::EmbedError;
use indexmap::IndexMap;
use uuid::Uuid;

use super::{Embed, query_request, route_embed};
use crate::app::inference::router_calls::assemble;
use crate::app::inference::router_calls::tests::sdk_call;
use crate::app::inference::router_completion::{proxy_seam, router_completion};
use crate::routes::tests::state_for;
use crate::routing::semantic_router::proxy_server_request;

const CONFIG: &str = "model_list:\n  - model_name: embed\n    model_info:\n      id: embed-one\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n";
const VOYAGE_CONFIG: &str = "model_list:\n  - model_name: embed\n    model_info:\n      id: embed-one\n    litellm_params:\n      model: voyage/voyage-multimodal-3\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n";
const EMBEDDINGS: &str = r#"{"object":"list","model":"text-embedding-3-small","data":[{"object":"embedding","index":0,"embedding":[0.5,1.0]},{"object":"embedding","index":1,"embedding":[2.0,-1.5]}]}"#;

#[derive(Clone, Copy)]
enum Answer {
    Vectors,
    Stream,
}

// the embedding and aembedding executors B10419 and B10621 register: each records its call and answers the script
struct FakeExecutor {
    answer: Answer,
    seen: Mutex<Vec<GenericRequest>>,
}

struct OpenStream;

#[async_trait]
impl GenericStream for OpenStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        Ok(None)
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        None
    }
}

#[async_trait]
impl GenericCallExecutor for FakeExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.seen.lock().unwrap().push(request);
        match self.answer {
            Answer::Vectors => Ok(GenericOutcome::Json(
                serde_json::from_str(EMBEDDINGS).unwrap(),
            )),
            Answer::Stream => Ok(GenericOutcome::Stream(Box::new(OpenStream))),
        }
    }
}

struct Calls {
    single: Arc<RouterSingleCalls>,
    blocking: Arc<FakeExecutor>,
    asynchronous: Arc<FakeExecutor>,
}

fn calls(answer: Answer) -> Calls {
    calls_from(CONFIG, answer)
}
fn calls_from(config: &str, answer: Answer) -> Calls {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(config)
    .unwrap();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    let blocking = Arc::new(FakeExecutor {
        answer,
        seen: Mutex::new(Vec::new()),
    });
    let asynchronous = Arc::new(FakeExecutor {
        answer,
        seen: Mutex::new(Vec::new()),
    });
    let embedding: Arc<dyn GenericCallExecutor> = Arc::<FakeExecutor>::clone(&blocking);
    let aembedding: Arc<dyn GenericCallExecutor> = Arc::<FakeExecutor>::clone(&asynchronous);
    let executors = vec![
        (String::from("embedding"), embedding),
        (String::from("aembedding"), aembedding),
    ];
    let built = assemble(
        &state,
        &proxy_seam(&state).unwrap(),
        router_completion(&state).unwrap(),
        executors,
        sdk_call(&state),
    )
    .unwrap();
    Calls {
        single: built.single,
        blocking,
        asynchronous,
    }
}

fn texts(value: Option<&Json>) -> Vec<String> {
    let Some(Json::List(items)) = value else {
        panic!("the input is not a list");
    };
    items
        .iter()
        .map(|item| match item {
            Json::Text(text) => text.clone(),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                panic!("an input item is not text")
            }
        })
        .collect()
}

fn object(value: Option<&Json>) -> &IndexMap<String, Json> {
    let Some(Json::Object(fields)) = value else {
        panic!("the value is not an object");
    };
    fields
}

fn decoded() -> Vec<Vec<f64>> {
    vec![vec![0.5_f64, 1.0_f64], vec![2.0_f64, -1.5_f64]]
}

fn caller() -> CallerContext {
    CallerContext {
        metadata: IndexMap::from([(
            String::from("user_api_key_hash"),
            Json::Text(String::from("hashed-key")),
        )]),
        litellm_metadata: IndexMap::from([(
            String::from("user_api_key_team_id"),
            Json::Text(String::from("team-a")),
        )]),
        turn_off_message_logging: Some(true),
        litellm_session_id: Some(String::from("session-1")),
        litellm_trace_id: None,
    }
}

#[tokio::test]
async fn route_embedder_documents_run_the_blocking_embedding_call() {
    let calls = calls(Answer::Vectors);
    let texts_in = vec![String::from("first"), String::from("second")];
    let vectors = route_embed(&calls.single, "embed", Embed::Documents(texts_in))
        .await
        .unwrap();
    assert_eq!(vectors, decoded());
    assert!(calls.asynchronous.seen.lock().unwrap().is_empty());
    let seen = calls.blocking.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].call_type, "embedding");
    assert_eq!(texts(seen[0].args.get("input")), ["first", "second"]);
    drop(seen);
}

#[tokio::test]
async fn route_embedder_query_runs_the_async_embedding_call_with_the_caller_fields() {
    let calls = calls(Answer::Vectors);
    let request = query_request("embed", "the whole question", &caller());
    assert!(!request.contains_key("litellm_trace_id"));
    let call = Embed::Query {
        text: String::from("the whole"),
        request: Box::new(request),
    };
    let vectors = route_embed(&calls.single, "embed", call).await.unwrap();
    assert_eq!(vectors, decoded());
    assert!(calls.blocking.seen.lock().unwrap().is_empty());
    let seen = calls.asynchronous.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].call_type, "aembedding");
    let args = &seen[0].args;
    assert_eq!(texts(args.get("input")), ["the whole"]);
    assert_eq!(
        object(args.get("metadata")).get("user_api_key_hash"),
        Some(&Json::Text(String::from("hashed-key")))
    );
    assert_eq!(
        object(args.get("litellm_metadata")).get("user_api_key_team_id"),
        Some(&Json::Text(String::from("team-a")))
    );
    assert_eq!(
        args.get("proxy_server_request"),
        Some(&proxy_server_request("embed", "the whole question"))
    );
    assert_eq!(
        args.get("turn_off_message_logging"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        args.get("litellm_session_id"),
        Some(&Json::Text(String::from("session-1")))
    );
    let Some(Json::Text(trace)) = args.get("litellm_trace_id") else {
        panic!("the fallback dispatcher must assign a trace id");
    };
    assert_eq!(Uuid::parse_str(trace).unwrap().get_version_num(), 4);
    drop(seen);
}

#[test]
fn route_embedder_query_request_sends_a_null_flag_and_no_session_ids_when_the_caller_has_none() {
    let request = query_request("embed", "text", &CallerContext::default());
    assert_eq!(
        request.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "metadata",
            "litellm_metadata",
            "proxy_server_request",
            "turn_off_message_logging"
        ]
    );
    assert_eq!(request.get("turn_off_message_logging"), Some(&Json::Null));
    assert_eq!(
        request.get("metadata"),
        Some(&Json::Object(IndexMap::new()))
    );
}

#[tokio::test]
async fn route_embedder_a_stream_answer_is_an_error_on_both_calls() {
    let calls = calls(Answer::Stream);
    let first = Embed::Documents(vec![String::from("first")]);
    let documents = route_embed(&calls.single, "embed", first).await;
    let call = Embed::Query {
        text: String::from("text"),
        request: Box::new(query_request("embed", "text", &CallerContext::default())),
    };
    let query = route_embed(&calls.single, "embed", call).await;
    assert!(matches!(documents, Err(EmbedError::Other(_))));
    assert!(matches!(query, Err(EmbedError::Other(_))));
    assert_eq!(calls.blocking.seen.lock().unwrap().len(), 1);
    assert_eq!(calls.asynchronous.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn voyage_embedding_keeps_multimodal_content_objects() {
    let calls = calls_from(VOYAGE_CONFIG, Answer::Vectors);
    let input: Json =
        serde_json::from_str(r#"[{"content":[{"type":"text","text":"hi"}]}]"#).unwrap();
    calls
        .single
        .async_call(
            "embed",
            AsyncCall::Embedding(input.clone()),
            IndexMap::new(),
            &AttemptScope::default(),
        )
        .await
        .unwrap();
    assert!(calls.blocking.seen.lock().unwrap().is_empty());
    let seen = calls.asynchronous.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].call_type, "aembedding");
    assert_eq!(seen[0].args.get("input"), Some(&input));
}
