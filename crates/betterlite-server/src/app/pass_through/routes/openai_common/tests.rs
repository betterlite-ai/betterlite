#![cfg(test)]

mod registration;
mod shared_path;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_error::proxy_exception::ProxyException;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::routes::guarded;
use crate::routes::tests::{router, state_in};
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-openai-common-master";
const MISSING_OPENAI_KEY: &str =
    "Required 'OPENAI_API_KEY' in environment to make pass-through calls to OpenAI.";

fn loaded(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

// settings are further general_settings lines, each indented by two spaces
fn master_state(settings: &str, environment: &[(&str, &str)]) -> Arc<ServerState> {
    let config = loaded(&format!(
        "general_settings:\n  master_key: {MASTER_KEY}\n{settings}"
    ));
    let variables = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    state_in(&config, variables)
}

// the whole application behind guarded's path rewrite, the stack the server serves
fn served(settings: &str, environment: &[(&str, &str)]) -> Router {
    let state = master_state(settings, environment);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    guarded(application, &state.config, &state.shared)
}

#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorText,
}

#[derive(Deserialize)]
struct ErrorText {
    message: String,
}

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

async fn send(router: Router, request: Request<Body>) -> Reply {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        body: body.to_vec(),
    }
}

fn built(method: Method, path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

fn error_message(reply: &Reply) -> String {
    let parsed: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
    parsed.error.message
}

// stands in for the route factory: it records each call's parameters and answers 200 or the configured exception
#[derive(Default)]
struct RecordingRoutes {
    failure: Option<ProxyException>,
    calls: Mutex<Vec<PassThroughRouteParams>>,
}

#[async_trait]
impl PassThroughRoutes for RecordingRoutes {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        _call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        self.calls.lock().unwrap().push(params);
        match &self.failure {
            Some(exception) => Err(Box::new(exception.clone())),
            None => Ok(Response::new(Body::empty())),
        }
    }
}
