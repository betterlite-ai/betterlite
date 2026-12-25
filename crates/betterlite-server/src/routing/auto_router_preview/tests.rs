#![cfg(test)]

use betterlite_server_inference::auto_router_preview::route_probe;
use betterlite_server_inference::router_preview_validation::{MAX_BYTES, error::PreviewError};
use rstest::rstest;
use std::{fs, path::PathBuf};

#[path = "../../../../betterlite-server-inference/src/auto_router_preview/tests.rs"]
mod requests;

#[rstest]
fn replays_the_route_probe_corpus(#[files("fuzz/corpus/route_probe/*")] path: PathBuf) {
    let result = route_probe(&fs::read(&path).unwrap());
    if path.ends_with("auto-router-preview-valid.json") {
        result.unwrap();
    } else if path.ends_with("auto-router-preview-invalid.json") {
        result.unwrap_err();
    }
}

#[rstest]
#[case::limited(r#"{"models":["visible"]}"#, &["visible"])]
#[case::all("{}", &["hidden", "visible"])]
#[tokio::test]
async fn auto_router_preview_behaviors(#[case] actor: &str, #[case] expected: &[&str]) {
    use crate::routes::tests::state_for;
    use betterlite_config::{
        loader::ConfigLoader, sections::deployment_construction::RouterConstruction,
    };
    use betterlite_server_management::member_router_writes::fixtures::caller;
    use std::collections::BTreeMap;

    let source = "model_list: [{model_name: hidden, litellm_params: {model: openai/gpt-4o}}, {model_name: visible, litellm_params: {model: openai/gpt-4o-mini}}]";
    let state = state_for(
        &ConfigLoader {
            lookup: BTreeMap::new(),
        }
        .load(source)
        .unwrap(),
    );
    let handle = &state.shared.router;
    handle
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    let key = caller(&serde_json::from_str(actor).unwrap()).unwrap();
    let names = state
        .available_models_for_user(handle.get().unwrap(), &key, None)
        .await
        .unwrap();
    assert_eq!(names, expected);
}
