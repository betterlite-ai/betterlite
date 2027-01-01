use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::alert_settings::types::AlertType;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::app::start;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingParts};
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

pub(super) const MASTER_KEY: &str = "sk-parity-master";
const SETTLE_WAIT: Duration = Duration::from_secs(5_u64);
const MAX_ANSWER: usize = 1_048_576_usize;

pub(super) struct Served {
    pub(super) router: Router,
    pub(super) state: Arc<ServerState>,
}

pub(super) struct Answer {
    pub(super) status: StatusCode,
    pub(super) text: String,
}

// application() and app::start over one Shared, with the ProxyLogging the lifespan builds over the process environment
pub(super) async fn served(yaml: &str, environment: &[(&str, &str)]) -> Served {
    let variables: BTreeMap<String, String> = environment
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &variables, StdRng::seed_from_u64(1_u64)).unwrap();
    let client = chat.client.clone();
    let model_cost = Arc::clone(&chat.model_cost);
    let mut values = shared(Arc::clone(&model_cost), client.clone(), variables.clone()).unwrap();
    let parts = ProxyLoggingParts::new(
        Arc::new(variables),
        client,
        Arc::new(|| 1.0_f64),
        TaskTracker::new(),
        model_cost,
    );
    let logging = ProxyLogging::new(Arc::clone(&values.auth_cache), false, parts).unwrap();
    values.proxy_logging = Arc::new(logging);
    let (router, state) = application(&config, chat, Arc::new(values), &TaskTracker::new())
        .await
        .unwrap();
    start(&state).await.unwrap();
    Served { router, state }
}

pub(super) async fn send(served: &Served, method: Method, path: &str, body: &str) -> Answer {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = served.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), MAX_ANSWER).await.unwrap();
    Answer {
        status,
        text: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

// the request's loggers run after the response, so the alert is read once the dispatch queued it
pub(super) async fn queued_alert(served: &Served, alert_type: AlertType) {
    let delivery = served
        .state
        .shared
        .proxy_logging
        .slack_alerting()
        .snapshot()
        .delivery;
    timeout(SETTLE_WAIT, async {
        while !delivery
            .queue
            .pending()
            .iter()
            .any(|item| item.alert_type == alert_type)
        {
            sleep(Duration::from_millis(10_u64)).await;
        }
    })
    .await
    .unwrap();
}
