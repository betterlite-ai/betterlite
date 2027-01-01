use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use betterlite_config::loader::ConfigLoader;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::semantic_cache::SemanticBackend;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::super::support::cache_params;
use crate::app::inference::router_calls::router_calls;
use crate::cache_settings_update::manager::CacheReinit as _;
use crate::routes::tests::{executor_and_shared, snapshot_over, state_in};
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::state::ServerState;

async fn embed(state: &Arc<ServerState>, model: &str) -> Vec<f32> {
    router_calls(state).unwrap();
    let params = cache_params(&format!(
        r#"{{"type":"redis-semantic","redis_url":"redis://127.0.0.1:1",
        "similarity_threshold":1,"redis_semantic_cache_embedding_model":"{model}"}}"#,
    ));
    state.shared.cache_reinit.init_cache(&params).unwrap();
    let backend = state.shared.response_cache.snapshot().unwrap().1.unwrap();
    let SemanticBackend::Redis(cache, _) = backend.as_ref() else {
        panic!("expected Redis semantic cache")
    };
    cache.embedder.embed("direct prompt", None).await.unwrap()
}

async fn upstream(
    State(path): State<&'static str>,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, &'static str) {
    assert_eq!(uri.path(), path);
    assert!(body.contains("direct prompt"));
    let reply = if path == "/local/api/embed" {
        assert!(!headers.contains_key("authorization"));
        assert!(!headers.contains_key("api-key"));
        r#"{"model":"nomic-embed-text","embeddings":[[0.75]],"prompt_eval_count":2}"#
    } else {
        assert_eq!(headers["authorization"], "Bearer env-key");
        r#"{"object":"list","model":"embedding","data":[{"index":0,"object":"embedding","embedding":[0.75]}],"usage":{"total_tokens":1,"prompt_tokens":1}}"#
    };
    (StatusCode::OK, reply)
}

#[rstest]
#[case::ollama("ollama/nomic-embed-text", "/local/api/embed", None)]
#[case::openai("text-embedding-ada-002", "/first/embeddings", None)]
#[case::live_catalog(
    "live-only-embedding",
    "/first/embeddings",
    Some(r#"{"live-only-embedding":{"litellm_provider":"openai","mode":"embedding"}}"#)
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_embedding_uses_provider_configuration(
    #[case] model: &str,
    #[case] path: &'static str,
    #[case] catalog: Option<&str>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut tasks = JoinSet::new();
    let app = Router::new().fallback(upstream).with_state(path);
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let environment = if path == "/local/api/embed" {
        BTreeMap::from([("OLLAMA_API_BASE".to_owned(), format!("{base}/local"))])
    } else {
        BTreeMap::from([
            ("OPENAI_BASE_URL".to_owned(), format!("{base}/first")),
            ("OPENAI_API_BASE".to_owned(), format!("{base}/second")),
            ("OPENAI_API_KEY".to_owned(), "env-key".to_owned()),
        ])
    };
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []")
    .unwrap();
    let state = state_in(&config, environment);
    assert!(state.shared.router.get().is_none());
    if let Some(costs) = catalog {
        state.shared.model_cost.store(snapshot_over(costs));
    }
    assert_eq!(embed(&state, model).await, [0.75_f32]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_embedding_invokes_the_registered_custom_handler() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    fs::create_dir_all(root.join("betterlite/types")).unwrap();
    fs::write(root.join("betterlite/__init__.py"), "").unwrap();
    fs::write(root.join("betterlite/types/__init__.py"), "").unwrap();
    fs::write(
        root.join("betterlite/types/utils.py"),
        "class EmbeddingResponse:\n    pass\n",
    )
    .unwrap();
    fs::write(root.join("b8651_embedding.py"), CUSTOM_HANDLER).unwrap();
    let path = root.join("config.yaml");
    let source = "model_list: []\nlitellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: b8651_embedding.handler}\n";
    fs::write(&path, source).unwrap();
    let environment = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .unwrap();
    let hooks = Arc::new(PythonHooks::new(Some(path)));
    let (executor, mut shared) = executor_and_shared(&config, environment, None);
    let handlers =
        LegacyProviders::load(&config, &executor.deployments, &shared.environment, &hooks)
            .await
            .unwrap();
    shared.python_hooks = Arc::clone(&hooks);
    shared.legacy_providers = Arc::new(handlers);
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    assert_eq!(embed(&state, "my-llm/embed").await, [0.25_f32]);
    hooks.shutdown().await;
}

const CUSTOM_HANDLER: &str = r#"
class Reply:
    def model_dump(self):
        return {
            "object": "list",
            "model": "embed",
            "data": [{"object": "embedding", "index": 0, "embedding": [0.25]}],
            "usage": {"prompt_tokens": 1, "total_tokens": 1},
        }


class Handler:
    async def aembedding(self, **kwargs):
        assert kwargs["model"] == "embed"
        return Reply()


handler = Handler()
"#;
