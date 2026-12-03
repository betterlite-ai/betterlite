#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::{Extensions, HeaderMap};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;

use super::run;
use crate::auth::oauth_tokens::{self, PreStage};
use crate::routes::tests::state_for;
use crate::state::ServerState;

const ROUTE: &str = "/v1/chat/completions";

fn config(text: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .expect("the test config loads")
}

fn extensions(state: &Arc<ServerState>) -> Extensions {
    let mut extensions = Extensions::new();
    extensions.insert(Arc::clone(state));
    extensions
}

#[tokio::test]
async fn backend_dispatch_flags_off_continue() {
    let state = state_for(&config("general_settings:\n  master_key: sk-master\n"));
    let headers = HeaderMap::new();
    let extensions = extensions(&state);
    let outcome = run(&state, &headers, ROUTE, &extensions).await;
    assert!(matches!(outcome, Ok(None)));
}

// With a flag set the slot must keep exactly the answer oauth_tokens::pre_stage gives main today.
#[tokio::test]
async fn backend_dispatch_flag_set_keeps_main_answer() {
    let state = state_for(&config(
        "general_settings:\n  enable_oauth2_proxy_auth: true\n",
    ));
    let headers = HeaderMap::new();
    let extensions = extensions(&state);
    let expected = oauth_tokens::pre_stage(&headers, ROUTE, &extensions).await;
    let outcome = run(&state, &headers, ROUTE, &extensions).await;
    match expected {
        PreStage::Skipped => assert!(matches!(outcome, Ok(None))),
        PreStage::Authenticated(context) => match outcome {
            Ok(Some(answer)) => assert_eq!(answer.principal.subject, context.principal.subject),
            unexpected => panic!("the flag set keeps the pre-stage identity, got {unexpected:?}"),
        },
        PreStage::Rejected(failure) => match outcome {
            Err(answer) => assert_eq!(format!("{answer:?}"), format!("{failure:?}")),
            unexpected => panic!("the flag set keeps the pre-stage rejection, got {unexpected:?}"),
        },
    }
}
