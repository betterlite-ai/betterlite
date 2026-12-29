use std::{collections::BTreeMap, path::Path, sync::Arc};

use axum::{Extension, http::StatusCode};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_router_ports::proxy_router::{model_info::RouterMetadata, parts::RouterParts};
use betterlite_server_management::python_hooks::PythonHooks;
use pyo3::types::{PyAnyMethods as _, PyModule};
use rstest::rstest;

use super::{
    HANDLER_RESPONSE, MockEmbeddingReply, adapters, caller_through_key_stage, config_for, post,
};
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::executor_and_shared;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::state::ServerState;

fn configured_router(group: &str, model: &str) -> (Config, ProxyRouter) {
    let rows = format!(
        "- {{model_name: emb, model_info: {{id: registered}}, litellm_params: {{{model}, weight: 1}}}}
- {{model_name: {group}, model_info: {{team_id: red, team_public_model_name: unrelated}}, litellm_params: {{model: huggingface/org/embed, mock_response: [9]}}}}
- {{model_name: emb, model_info: {{id: rejected}}, litellm_params: {{{model}, tag_regex: ['('], mock_response: [8], weight: 1}}}}"
    );
    let source = format!(
        "model_list:\n{rows}\nlitellm_settings:\n  custom_provider_map:\n  - {{provider: my-llm, custom_handler: legacy_settings_handler.handler}}"
    );
    let config = config_for(&source);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    parts.entries = serde_saphyr::from_str(&rows).unwrap();
    parts.entries.push(
        serde_saphyr::from_str(
            "{model_name: emb, model_info: {id: unregistered}, litellm_params: {model: unknown-provider/model}}",
        ).unwrap(),
    );
    let providers = config
        .sections
        .proxy_custom_dispatch
        .custom_provider_map
        .iter()
        .map(|item| item.provider.clone())
        .collect();
    let router =
        ProxyRouter::build_with_providers(parts, RouterMetadata::CostMapOnly, providers).unwrap();
    (config, router)
}

#[rstest]
#[case::unrelated("other", "model: my-llm/my-model")]
#[case::prefixed("emb", "model: my-llm/my-model")]
#[case::declared("emb", "model: my-model, custom_llm_provider: my-llm")]
fn admits_configured_custom_providers(#[case] group: &str, #[case] model: &str) {
    let (_config, router) = configured_router(group, model);
    let catalog = router.catalog_snapshot();
    assert!(catalog.id_index.contains_key("registered"));
    assert!(!catalog.id_index.contains_key("rejected"));
    assert!(!catalog.id_index.contains_key("unregistered"));
    assert_eq!(catalog.models.len(), 2);
}

#[tokio::test]
async fn installed_router_keeps_the_custom_embedding_handler() {
    let (config, router) = configured_router("emb", "model: my-model, custom_llm_provider: my-llm");
    let (chat, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    assert!(shared.router.install(router));
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/oracle/fixtures/legacy-settings/config.yaml");
    let hooks = PythonHooks::new(Some(path));
    let legacy = LegacyProviders::load(&config, &chat.deployments, &shared.environment, &hooks)
        .await
        .unwrap();
    let host = legacy.handler("my-llm").unwrap().host.clone();
    let name = "betterlite.types.utils";
    let installed = host.attach(|py| {
        let modules = py.import("sys").unwrap().getattr("modules").unwrap();
        if modules.contains(name).unwrap() {
            return None;
        }
        let source = HANDLER_RESPONSE;
        let _utils =
            PyModule::from_code(py, source, c"utils.py", c"betterlite.types.utils").unwrap();
        Some(modules.unbind())
    });
    shared.legacy_providers = Arc::new(legacy);
    shared.python_hooks = Arc::new(hooks);
    let state = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)));
    let key = caller_through_key_stage(r#"{"team_id":"red"}"#);
    let app = adapters::routes(Arc::clone(&state)).layer(Extension(key));
    let body = post(app, adapters::TEXT, StatusCode::OK).await;
    if let Some(loaded) = installed {
        host.attach(|py| loaded.bind(py).del_item(name).unwrap());
    }
    state.shared.python_hooks.shutdown().await;
    let result: MockEmbeddingReply = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.model, "emb");
    assert_eq!(result.data[0].embedding, [0.25_f64, 0.5_f64]);
    assert_eq!(result.usage.total, 1);
}
