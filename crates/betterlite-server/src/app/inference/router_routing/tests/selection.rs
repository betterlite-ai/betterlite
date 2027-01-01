use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::Deployment;
use secrecy::ExposeSecret as _;

use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::router_routing::selection::{routed_row, row_deployment};

const SOURCE: &str = "model_list:
  - model_name: named
    model_info: {id: named-one}
    litellm_params: {model: openai/gpt-4o-mini, api_base: 'http://127.0.0.1:9/v1', litellm_credential_name: files}
  - model_name: owned
    model_info: {id: owned-one}
    litellm_params: {model: openai/gpt-4o-mini, api_base: 'http://127.0.0.1:9/v1', api_key: sk-own, litellm_credential_name: files}
credential_list:
  - credential_name: files
    credential_info: {}
    credential_values: {api_key: sk-files}
";

fn text(fields: &JsonObject, key: &str) -> Option<String> {
    match fields.get(key) {
        Some(Json::Text(value)) => Some(value.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// async_get_available_deployment's row, then _update_kwargs_with_deployment's credential, which a row's own key outranks
#[tokio::test]
async fn routed_row_returns_the_router_pick_with_its_credentials() {
    let state = state_from(SOURCE, &BTreeMap::new());
    assert!(install_router(&state, false));
    let calls = router_calls(&state).unwrap();
    let named = routed_row(&state, &calls, "named", &RequestMap::new(), None)
        .await
        .unwrap();
    assert_eq!(named.model_name, "named");
    assert_eq!(text(&named.model_info, "id").as_deref(), Some("named-one"));
    assert_eq!(
        text(&named.litellm_params, "api_key").as_deref(),
        Some("sk-files")
    );
    let owned = routed_row(&state, &calls, "owned", &RequestMap::new(), None)
        .await
        .unwrap();
    assert_eq!(
        text(&owned.litellm_params, "api_key").as_deref(),
        Some("sk-own")
    );
    routed_row(&state, &calls, "missing", &RequestMap::new(), None)
        .await
        .unwrap_err();
}

fn row(id: &str, base: &str, key: &str) -> Deployment {
    let litellm_params = RequestMap::from([
        (
            "model".to_owned(),
            Json::Text("openai/gpt-4o-mini".to_owned()),
        ),
        ("api_base".to_owned(), Json::Text(base.to_owned())),
        ("api_key".to_owned(), Json::Text(key.to_owned())),
    ]);
    Deployment {
        model_name: "owned".to_owned(),
        litellm_params,
        model_info: JsonObject::from([("id".to_owned(), Json::Text(id.to_owned()))]),
    }
}

fn requested() -> RequestMap {
    RequestMap::from([("model".to_owned(), Json::Text("owned".to_owned()))])
}

// a row the router holds without a startup twin resolves from its own params and keeps its id
#[tokio::test]
async fn row_deployment_resolves_a_row_with_no_startup_twin() {
    let state = state_from(SOURCE, &BTreeMap::new());
    let calls = router_calls(&state).unwrap();
    let added = row("added-later", "http://127.0.0.1:7/v1", "sk-added");
    let deployment = row_deployment(&state, &calls, &added, &requested()).unwrap();
    assert_eq!(deployment.model_id, "added-later");
    assert_eq!(
        deployment.api_key.as_ref().unwrap().expose_secret(),
        "sk-added"
    );
    assert!(deployment.api_base.contains("127.0.0.1:7"));
}

// a live replacement keeps the startup id, but its new endpoint and key no longer match the startup row, so they are what the call dials
#[tokio::test]
async fn row_deployment_dials_a_replacement_that_keeps_the_startup_id() {
    let state = state_from(SOURCE, &BTreeMap::new());
    assert!(install_router(&state, false));
    let calls = router_calls(&state).unwrap();
    let replaced = row("owned-one", "http://127.0.0.1:7/v1", "sk-replaced");
    let deployment = row_deployment(&state, &calls, &replaced, &requested()).unwrap();
    assert_eq!(deployment.model_id, "owned-one");
    assert_eq!(
        deployment.api_key.as_ref().unwrap().expose_secret(),
        "sk-replaced"
    );
    assert!(deployment.api_base.contains("127.0.0.1:7"));
}
