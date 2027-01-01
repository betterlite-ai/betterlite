use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::response_id_codecs::encrypted::{
    build_encrypted_item_id, wrap_encrypted_content,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::Deployment;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::router_routing::selection::{
    DialCall, routed_row, row_deployment, served,
};
use crate::state::ServerState;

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

const AFFINITY: &str = "router_settings:
  optional_pre_call_checks: [encrypted_content_affinity]
model_list:
  - model_name: chat
    model_info: {id: dep-a}
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:9/v1', api_key: sk-a}
  - model_name: chat
    model_info: {id: dep-b}
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:8/v1', api_key: sk-b}
";

// a Responses follow-up whose reasoning item the origin row minted ahead of a user turn
fn follow_up(origin: &str) -> Object {
    let id = build_encrypted_item_id(origin, "r1");
    let content = wrap_encrypted_content("cipher", origin);
    let raw = format!(
        r#"{{"model":"chat","litellm_metadata":{{}},"input":[{{"type":"reasoning","id":"{id}","encrypted_content":"{content}"}},{{"role":"user","content":"next"}}]}}"#
    );
    serde_json::from_str(&raw).unwrap()
}

async fn served_for(origin: &str) -> (String, Option<Json>) {
    let state = state_from(AFFINITY, &BTreeMap::new());
    assert!(install_router(&state, false));
    let calls = router_calls(&state).unwrap();
    let data = follow_up(origin);
    let dial = DialCall {
        route_type: "_aresponses_websocket",
        model: "chat",
        data: &data,
        caller: None,
    };
    let picked = Box::pin(served(&state, &calls, dial)).await.unwrap();
    let id = text(&picked.row.model_info, "id").unwrap();
    (id, picked.request.get("input").cloned())
}

// encrypted_content_affinity pins the origin row, and the pick's kwargs keep the history it can read
#[tokio::test]
async fn served_pins_the_origin_of_the_encrypted_history() {
    let (id, input) = served_for("dep-b").await;
    assert_eq!(id, "dep-b");
    let Some(Json::List(items)) = input else {
        panic!("the input left the kwargs");
    };
    assert_eq!(items.len(), 2);
}

// the origin left the pool, so the provider gets only the history another row can read
#[tokio::test]
async fn served_strips_history_no_pool_row_can_read() {
    let (id, input) = served_for("dep-gone").await;
    assert!(["dep-a", "dep-b"].contains(&id.as_str()));
    let turn = JsonObject::from([
        ("role".to_owned(), Json::Text("user".to_owned())),
        ("content".to_owned(), Json::Text("next".to_owned())),
    ]);
    assert_eq!(input, Some(Json::List(vec![Json::Object(turn)])));
}

// one row carries the caller's tag among five that do not, so a pick that skips tag filtering misses it four times in five
const TAGGED: &str = "model_list:
  - model_name: tagged
    model_info: {id: tag-a1}
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:9/v1', api_key: sk-a, tags: [a]}
  - model_name: tagged
    model_info: {id: tag-a2}
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:9/v1', api_key: sk-a, tags: [a]}
  - model_name: tagged
    model_info: {id: tag-a3}
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:9/v1', api_key: sk-a, tags: [a]}
  - model_name: tagged
    model_info: {id: tag-a4}
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:9/v1', api_key: sk-a, tags: [a]}
  - model_name: tagged
    model_info: {id: tag-b}
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:8/v1', api_key: sk-b, tags: [b]}
";

// route_request's override branch moves the key's enable_tag_filtering into the kwargs before the pick, as the websockets' selection reads them
#[rstest]
#[case::first("one")]
#[case::second("two")]
#[case::third("three")]
#[tokio::test]
async fn served_filters_on_the_key_override_tags(#[case] _run: &str) {
    let state = state_from(TAGGED, &BTreeMap::new());
    assert!(install_router(&state, false));
    let calls = router_calls(&state).unwrap();
    let data: Object = serde_json::from_str(
        r#"{"model":"tagged","metadata":{"tags":["b"]},"router_settings_override":{"enable_tag_filtering":true}}"#,
    )
    .unwrap();
    let dial = DialCall {
        route_type: "_aresponses_websocket",
        model: "tagged",
        data: &data,
        caller: None,
    };
    let picked = Box::pin(served(&state, &calls, dial)).await.unwrap();
    assert_eq!(text(&picked.row.model_info, "id").as_deref(), Some("tag-b"));
    assert!(!picked.request.contains_key("router_settings_override"));
}

// the request's own api_key takes route_request's earlier branch, so the key's router settings never reach the kwargs
#[tokio::test]
async fn served_keeps_the_override_out_when_the_request_brings_a_key() {
    let state = state_from(TAGGED, &BTreeMap::new());
    assert!(install_router(&state, false));
    let calls = router_calls(&state).unwrap();
    let data: Object = serde_json::from_str(
        r#"{"model":"tagged","api_key":"sk-request","metadata":{"tags":["b"]},"router_settings_override":{"enable_tag_filtering":true}}"#,
    )
    .unwrap();
    let dial = DialCall {
        route_type: "_aresponses_websocket",
        model: "tagged",
        data: &data,
        caller: None,
    };
    let picked = Box::pin(served(&state, &calls, dial)).await.unwrap();
    assert!(!picked.request.contains_key("enable_tag_filtering"));
    assert!(picked.request.contains_key("router_settings_override"));
}

const TOOLED: &str = "router_settings:
  default_litellm_params: {tools: [{type: function, name: from_default}], tool_choice: none}
model_list:
  - model_name: tooled
    model_info: {id: tooled-one}
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:9/v1', api_key: sk-a}
";

// the config loader takes no tools on a row, so the live router's entry gets them
fn tooled() -> Arc<ServerState> {
    let state = state_from(TOOLED, &BTreeMap::new());
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let added: JsonObject = serde_json::from_str(
        r#"{"tools":[{"type":"function","name":"from_row"}],"tool_choice":"required"}"#,
    )
    .unwrap();
    parts.entries[0].litellm_params.extend(added);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

// _update_kwargs_with_deployment merges the row's tools and fills its tool_choice before the router's defaults can
#[rstest]
#[case::row_only(r#"{"model":"tooled"}"#, r#"[{"type":"function","name":"from_row"}]"#)]
#[case::row_then_request(
    r#"{"model":"tooled","tools":[{"type":"function","name":"mine"}]}"#,
    r#"[{"type":"function","name":"from_row"},{"type":"function","name":"mine"}]"#
)]
#[tokio::test]
async fn served_merges_row_tools_before_router_defaults(#[case] body: &str, #[case] tools: &str) {
    let state = tooled();
    let calls = router_calls(&state).unwrap();
    let data: Object = serde_json::from_str(body).unwrap();
    let dial = DialCall {
        route_type: "_aresponses_websocket",
        model: "tooled",
        data: &data,
        caller: None,
    };
    let picked = Box::pin(served(&state, &calls, dial)).await.unwrap();
    let expected: Json = serde_json::from_str(tools).unwrap();
    assert_eq!(picked.request.get("tools"), Some(&expected));
    assert_eq!(
        text(&picked.request, "tool_choice").as_deref(),
        Some("required")
    );
}
