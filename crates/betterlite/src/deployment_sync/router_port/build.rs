use std::collections::BTreeMap;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::RouterSettings;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_router::handle::RouterHandle;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;

use super::split_deployment;
use crate::db_object_sync::search_tools::config::ConfigSearchTool;
use crate::db_object_sync::search_tools::merge::{merge_search_tools, router_entries};
use crate::deployment_sync::ports::RouterBuild;

// _update_llm_router's first load: Router(...) over the database deployments and search tools, installed while the handle is empty.
#[rustfmt::skip]
pub(super) fn build_router(
    handle: &RouterHandle,
    build: RouterBuild,
    environment: &BTreeMap<String, String>,
    secrets: &SecretLookup,
    lookups: &SelfHostedLookups,
) {
    if handle.get().is_some() {
        tracing::debug!("the router is already installed; deployments are updated in place");
        return;
    }
    let entries: Vec<ModelEntry> = build.deployments.into_iter().filter_map(split_deployment)
        .map(|parts| ModelEntry {
            model_name: parts.model_name, litellm_params: parts.litellm_params,
            model_info: parts.model_info, extra: parts.extra,
        })
        .collect();
    let tools = build.search_tools.unwrap_or_default();
    let construction = RouterConstruction::read(secrets, environment);
    let parts = RouterParts {
        entries,
        settings: RouterSettings::default(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: router_entries(merge_search_tools(&tools, &[])),
        cache_responses: false,
        construction,
        timezones: TimeZoneDatabase::from_env(),
    };
    match ProxyRouter::build_live(parts, lookups.clone()) {
        Ok(router) => {
            if !handle.install(router) {
                tracing::debug!("another load installed the router first");
            }
        }
        Err(error) => tracing::error!(error = %error, "the database models could not build the router"),
    }
}

// update_router_search_tools: the config tools replace the list the live router reads.
#[rustfmt::skip]
pub(super) fn replace_search_tools(handle: &RouterHandle, tools: &[ConfigSearchTool]) {
    let Some(router) = handle.get() else {
        tracing::debug!("no router is installed yet; search tools wait for the first build");
        return;
    };
    router.search_tools.replace(router_entries(merge_search_tools(tools, &[])));
}

#[cfg(test)]
mod live_metadata_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use axum::Router;
    use axum::extract::State;
    use axum::http::header;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
    use betterlite_models::decisions::Json;
    use betterlite_models::lemonade_model_metadata::LemonadeCredentials;
    use betterlite_models::model_registration::{JsonObject, ModelInfoLookup as _};
    use betterlite_models::ollama_model_metadata::{LiteLlmGlobals, OllamaSettings};
    use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
    use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
    use betterlite_router_ports::proxy_router::router::ProxyRouter;
    use tokio::net::TcpListener;
    use tokio::sync::Notify;
    use tokio::task::JoinSet;
    use tokio::time::timeout;

    use super::super::catalog::LiveLookup;
    use super::super::tests::{build, deployment, port_with_lookups};
    use crate::deployment_sync::ports::DeploymentRouter as _;
    use crate::lifespan::router_boot::tests::support::test_client;

    const OLLAMA_REPLY: &str = r#"{"model_info":{"llama.context_length":8192},"template":"{{ if .Tools }}Use the supplied functions.{{ end }}"}"#;

    async fn ollama_show(State(calls): State<Arc<AtomicU64>>) -> impl IntoResponse {
        calls.fetch_add(1, Ordering::SeqCst);
        ([(header::CONTENT_TYPE, "application/json")], OLLAMA_REPLY)
    }

    async fn ollama_server() -> (String, Arc<AtomicU64>, JoinSet<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let app = Router::new()
            .route("/api/show", post(ollama_show))
            .with_state(Arc::clone(&calls));
        let mut tasks = JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), calls, tasks)
    }

    #[derive(Clone)]
    struct HeldShow {
        calls: Arc<AtomicU64>,
        received: Arc<Notify>,
        release: Arc<Notify>,
    }

    async fn held_ollama_show(State(state): State<HeldShow>) -> impl IntoResponse {
        if state.calls.fetch_add(1, Ordering::SeqCst) > 0 {
            return ([(header::CONTENT_TYPE, "application/json")], OLLAMA_REPLY);
        }
        state.received.notify_one();
        state.release.notified().await;
        (
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"model_info":{"llama.context_length":2048},"template":"{{ if .Tools }}Use the supplied functions.{{ end }}"}"#,
        )
    }

    async fn held_ollama_server() -> (
        String,
        Arc<AtomicU64>,
        Arc<Notify>,
        Arc<Notify>,
        JoinSet<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let received = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let state = HeldShow {
            calls: Arc::clone(&calls),
            received: Arc::clone(&received),
            release: Arc::clone(&release),
        };
        let app = Router::new()
            .route("/api/show", post(held_ollama_show))
            .with_state(state);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), calls, received, release, tasks)
    }

    fn ollama_lookups(base: String) -> SelfHostedLookups {
        SelfHostedLookups {
            client: test_client(),
            credentials: SelfHostedCredentials {
                ollama: OllamaSettings {
                    api_key: None,
                    api_base: Some(base),
                },
                globals: LiteLlmGlobals {
                    api_key: None,
                    openai_key: None,
                    secret_manager_api_key: None,
                },
                lemonade: LemonadeCredentials {
                    api_base: None,
                    api_key: None,
                    lemonade_key: None,
                },
            },
        }
    }

    fn ollama_deployment(id: &str) -> JsonObject {
        let mut entry = deployment("runtime", id);
        let Some(Json::Object(params)) = entry.get_mut("litellm_params") else {
            panic!("missing deployment parameters");
        };
        params.insert(
            "model".to_owned(),
            Json::Text("ollama/test-runtime".to_owned()),
        );
        entry
    }

    fn read_ollama_metadata(router: &ProxyRouter) {
        let first = router
            .model_info("ollama/test-runtime", None)
            .expect("the registered model info");
        assert_eq!(
            first.get("key"),
            Some(&Json::Text("test-runtime".to_owned()))
        );
        assert_eq!(
            first.get("max_input_tokens"),
            Some(&Json::Number(serde_json::Number::from(8192_i64)))
        );
        LiveLookup { router }.clear_caches();
        let second = router
            .model_info("ollama/test-runtime", None)
            .expect("the registered model info after a cache clear");
        assert_eq!(second, first);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_upserted_ollama_metadata_stays_static_across_reads() {
        let (base, calls, _tasks) = ollama_server().await;
        let (handle, port) = port_with_lookups(BTreeMap::new(), ollama_lookups(base));
        port.build(build(Vec::new()));
        assert!(port.upsert_deployment(ollama_deployment("ollama-db")));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let installed = handle.get().expect("the live router is installed");
        read_ollama_metadata(&installed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn in_flight_read_does_not_seed_caches_after_the_snapshot_swap() {
        let (base, calls, received, release, _tasks) = held_ollama_server().await;
        let (handle, port) = port_with_lookups(BTreeMap::new(), ollama_lookups(base));
        port.build(build(Vec::new()));
        let installed = handle.get().expect("the live router is installed");
        let mut reads = JoinSet::new();
        let reading = Arc::clone(&installed);
        reads.spawn(async move { reading.model_info("ollama/test-runtime", None) });
        assert!(
            timeout(Duration::from_secs(5), received.notified())
                .await
                .is_ok(),
            "the in-flight model info read reaches Ollama"
        );
        assert!(port.upsert_deployment(ollama_deployment("ollama-db")));
        release.notify_one();
        let stale = reads
            .join_next()
            .await
            .expect("the in-flight read finishes")
            .expect("the in-flight task succeeds")
            .expect("the old-snapshot read resolves");
        assert_eq!(
            stale.get("max_input_tokens"),
            Some(&Json::Number(serde_json::Number::from(2048_i64)))
        );
        let fresh = installed
            .model_info("ollama/test-runtime", None)
            .expect("the stored snapshot read resolves");
        assert_eq!(
            fresh.get("key"),
            Some(&Json::Text("test-runtime".to_owned()))
        );
        assert_eq!(
            fresh.get("max_input_tokens"),
            Some(&Json::Number(serde_json::Number::from(8192_i64)))
        );
        assert_eq!(fresh.get("supports_vision"), Some(&Json::Null));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
