#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_auth::key_context::model_access::ModelNameRules as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::auth::auth_context_sources::rewrite::{Markers, RewriteRule};
use crate::routes::tests::state_for;
use crate::state::ServerState;

use super::ProductionNames;

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  model_alias_map:\n    gpt-4: gpt-4o\n")
    .expect("the alias config loads")
}

fn names(state: &Arc<ServerState>) -> ProductionNames {
    ProductionNames {
        state: Arc::clone(state),
        rule: Arc::new(RewriteRule::default()),
        markers: Mutex::new(Markers::default()),
        route: "/v1/messages".to_owned(),
        headers: JsonObject::new(),
        query: JsonObject::new(),
        raw_available: true,
    }
}

fn request_data() -> JsonObject {
    serde_json::from_str(r#"{"model":"gpt-4[1m]"}"#).expect("a request body")
}

// the Claude 1m suffix is unmarked to a name pre_call.model_alias_map knows
#[tokio::test]
async fn normalize_unmarks_the_one_million_suffix() {
    let state = state_for(&config());
    let rules = names(&state);
    let mut body = request_data();
    rules
        .normalize(&mut body)
        .await
        .expect("the model name normalizes");
    assert_eq!(body.get("model"), Some(&Json::Text("gpt-4".to_owned())));
}

#[tokio::test]
async fn resolve_alias_unmarks_the_one_million_suffix() {
    let state = state_for(&config());
    let rules = names(&state);
    let mut body = request_data();
    rules
        .resolve_alias(&mut body)
        .await
        .expect("the model alias resolves");
    assert_eq!(body.get("model"), Some(&Json::Text("gpt-4".to_owned())));
}
