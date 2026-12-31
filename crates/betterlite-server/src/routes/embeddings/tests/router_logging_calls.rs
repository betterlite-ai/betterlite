use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use indexmap::IndexMap;
use tower::ServiceExt as _;

use super::EMBEDDING_ANSWER;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};
use crate::state::ServerState;

pub(crate) struct Endpoint {
    pub(crate) model: &'static str,
    pub(crate) path: &'static str,
    pub(crate) request: &'static str,
    pub(crate) answer: &'static str,
}

const EMBEDDING: Endpoint = Endpoint {
    model: "openai/text-embedding-3-small",
    path: "/v1/embeddings",
    request: r#"{"model":"routed","input":"hi"}"#,
    answer: EMBEDDING_ANSWER,
};
const JSON: [(&str, &str); 1] = [("content-type", "application/json")];
const BROKEN: &str = r#"{"error":{"message":"failed","type":"server_error"}}"#;
const RETRIES: &str = "router_settings: {num_retries: 1, retry_after: 0}";

#[derive(Default)]
struct Attempts(Mutex<Vec<(String, Option<String>)>>);

#[async_trait]
impl CallbackLogger for Attempts {
    fn callback_name(&self) -> &'static str {
        "deployment_attempts"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0
            .lock()
            .unwrap()
            .push(("failure".to_owned(), event.payload.model_id.clone()));
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0
            .lock()
            .unwrap()
            .push(("success".to_owned(), event.payload.model_id.clone()));
        Ok(())
    }
}

fn recording(state: &Arc<ServerState>) -> Arc<Attempts> {
    let events = Arc::new(Attempts::default());
    record_successes(state, &events);
    let registration = state.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: events.callback_name().to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<Attempts>::clone(&events)),
        CallbackList::Failure,
    );
    assert_eq!(registration, Registration::Registered);
    events
}

impl Endpoint {
    pub(crate) async fn retry(&self) {
        let server = serve_each(vec![
            reply("500 Internal Server Error", &JSON, BROKEN),
            reply("200 OK", &JSON, self.answer),
        ])
        .unwrap();
        let (app, state, _) = hooked_app(self.model, server.address, RETRIES).await;
        let response = app.oneshot(posted(self.path, self.request)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-litellm-attempted-retries"], "1");
        assert_eq!(server.finish().unwrap().len(), 2);
        drain_tasks(&state).await;
    }

    pub(crate) async fn logging(&self) {
        let first = serve(
            reply("500 Internal Server Error", &JSON, BROKEN),
            Duration::ZERO,
        )
        .unwrap();
        let second = serve(reply("200 OK", &JSON, self.answer), Duration::ZERO).unwrap();
        let settings = format!(
            "      weight: 1\n    model_info: {{id: first}}\n  - model_name: routed\n    model_info: {{id: second}}\n    litellm_params: {{model: {}, api_key: backup, api_base: http://{}/v1, weight: 0}}\n{RETRIES}",
            self.model, second.address
        );
        let (app, state, _) = hooked_app(self.model, first.address, &settings).await;
        let seen = recording(&state);
        let response = exchanged(app, posted(self.path, self.request), second).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
        assert_eq!(response.headers["x-litellm-model-id"], "second");
        assert!(first.finish().unwrap().head.contains("Bearer sk-test"));
        drain_tasks(&state).await;
        assert_eq!(
            *seen.0.lock().unwrap(),
            [
                ("failure".to_owned(), Some("first".to_owned())),
                ("success".to_owned(), Some("second".to_owned())),
            ]
        );
    }

    pub(crate) async fn cooled(&self, retry_after: bool) {
        let server = serve(reply("401 Unauthorized", &JSON, BROKEN), Duration::ZERO).unwrap();
        let settings =
            "    model_info: {id: cooled}\nrouter_settings: {num_retries: 0, cooldown_time: 30.0}";
        let (app, state, _) = hooked_app(self.model, server.address, settings).await;
        let first = app
            .clone()
            .oneshot(posted(self.path, self.request))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::UNAUTHORIZED);
        let _only = server.finish().unwrap();
        let second = app.oneshot(posted(self.path, self.request)).await.unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(second.headers().contains_key("retry-after"), retry_after);
        drain_tasks(&state).await;
    }

    pub(crate) async fn added(&self) {
        let server = serve(reply("200 OK", &JSON, self.answer), Duration::ZERO).unwrap();
        let (app, state, _) = hooked_app(self.model, server.address, "").await;
        let live = state.shared.router.get().unwrap();
        let mut catalog = (*live.catalog_snapshot()).clone();
        let params = format!(
            r#"{{"model":"{}","api_base":"http://{}/v1","api_key":"live-key"}}"#,
            self.model, server.address
        );
        let row = DeploymentSpec {
            model_name: String::from("added"),
            litellm_params: serde_json::from_str(&params).unwrap(),
            model_info: serde_json::from_str(r#"{"id":"live-deployment"}"#).unwrap(),
            extra: IndexMap::new(),
        };
        catalog.index_patterns(&row).unwrap();
        catalog.model_names.insert(row.model_name.clone());
        catalog.push(row);
        *live.catalog.write().unwrap() = Arc::new(catalog);
        let request = posted(self.path, &self.request.replace("routed", "added"));
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-litellm-model-id"], "live-deployment");
        assert!(server.finish().unwrap().head.contains("Bearer live-key"));
        drain_tasks(&state).await;
    }
}

#[tokio::test]
async fn router_added_after_startup() {
    EMBEDDING.added().await;
}

#[tokio::test]
async fn router_retries_provider() {
    EMBEDDING.retry().await;
}

#[tokio::test]
async fn router_logging_deployments() {
    EMBEDDING.logging().await;
}

#[tokio::test]
async fn router_logging_cooldown() {
    EMBEDDING.cooled(true).await;
}
