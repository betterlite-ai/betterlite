use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use axum::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::state::ServerState;

pub(super) const ANSWER: &str = r#"{"id":"answer","model":"gpt-4o","created":1,"object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]}"#;
pub(super) const SERVER_FAILURE: &str =
    r#"{"error":{"message":"upstream exploded","type":"server_error"}}"#;
pub(super) const KEY_FAILURE: &str = r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error","code":"invalid_api_key"}}"#;
pub(super) const CHUNKS: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
pub(super) const JSON_TYPE: &str = "application/json";
pub(super) const STREAM_TYPE: &str = "text/event-stream";
pub(super) const ROUTER_BASES: [&str; 2] = ["OPENAI_BASE_URL", "OPENAI_API_BASE"];
pub(super) const SDK_BASES: [&str; 1] = ["OPENAI_API_BASE"];

#[derive(Clone, Copy)]
pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) content_type: &'static str,
    pub(super) body: &'static str,
}

pub(super) struct Seen {
    pub(super) authorization: String,
    pub(super) body: RequestMap,
}

pub(super) struct Upstream {
    pub(super) base: String,
    pub(super) recorded: Arc<Mutex<Vec<(String, String)>>>,
    pub(super) tasks: JoinSet<()>,
}

pub(super) fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

pub(super) fn json_reply(status: StatusCode, body: &'static str) -> Reply {
    Reply {
        status,
        content_type: JSON_TYPE,
        body,
    }
}

// one provider answers every deployment: the SDK target reads the environment's base until B9946 hands it the picked deployment's api_base
pub(super) async fn upstream(reply: Reply) -> Upstream {
    let recorded: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let requests = Arc::clone(&recorded);
    let handler = move |headers: HeaderMap, body: String| async move {
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        requests.lock().unwrap().push((authorization, body));
        (
            reply.status,
            [(header::CONTENT_TYPE, reply.content_type)],
            reply.body,
        )
    };
    let app = Router::new().route("/v1/chat/completions", post(handler));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        serve(listener, app).await.unwrap();
    });
    Upstream {
        base,
        recorded,
        tasks,
    }
}

impl Upstream {
    pub(super) async fn requests(mut self) -> Vec<Seen> {
        self.tasks.shutdown().await;
        let bodies = self.recorded.lock().unwrap().clone();
        bodies
            .into_iter()
            .map(|(authorization, body)| Seen {
                authorization,
                body: serde_json::from_str(&body).unwrap(),
            })
            .collect()
    }
}

// two deployments of one group, weighted so the router picks dep-one, and the three alias forms
pub(super) fn shadow_config(base: &str) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {base}\n      api_key: fixture-key\n      weight: 1\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {base}\n      api_key: fixture-key\n      weight: 0\nrouter_settings:\n  routing_strategy: simple-shuffle\n  model_group_alias:\n    fast: chat\n    smart:\n      model: chat\n      hidden: true\n    blank:\n      model: os.environ/SHADOW_EVAL_UNSET_ALIAS\n      hidden: false\n"
    )
}

pub(super) fn environment(base_variables: &[&str], base: &str) -> BTreeMap<String, String> {
    let mut variables =
        BTreeMap::from([(String::from("OPENAI_API_KEY"), String::from("fixture-key"))]);
    for name in base_variables {
        variables.insert((*name).to_owned(), base.to_owned());
    }
    variables
}

pub(super) fn bare_state(base_variables: &[&str], base: &str) -> Arc<ServerState> {
    state_from(&shadow_config(base), &environment(base_variables, base))
}

pub(super) fn routed_state(base: &str) -> Arc<ServerState> {
    let state = bare_state(&ROUTER_BASES, base);
    assert!(install_router(&state, false));
    state
}
