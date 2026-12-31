#![cfg(test)]

mod registration;
mod shared_path;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::routes::tests::state_in;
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

fn master_state(environment: &[(&str, &str)]) -> Arc<ServerState> {
    let config = loaded(&format!("general_settings:\n  master_key: {MASTER_KEY}\n"));
    let variables = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    state_in(&config, variables)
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

fn error_message(reply: &Reply) -> String {
    let parsed: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
    parsed.error.message
}
