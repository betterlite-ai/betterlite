use std::{collections::BTreeMap, path::Path, sync::Arc};

use axum::{Extension, http::StatusCode};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_router_ports::proxy_router::model_info::RouterMetadata;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_management::python_hooks::PythonHooks;
use pyo3::types::{PyAnyMethods as _, PyDict, PyDictMethods as _, PyModule};
use pyo3::{Py, PyAny, Python};
use rstest::rstest;
use tempfile::tempdir;

use super::{
    HANDLER_RESPONSE, MockEmbeddingReply, adapters, caller_through_key_stage, config_for, post,
};
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::executor_and_shared;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::state::ServerState;

const RESPONSE_MODULE: &str = "betterlite.types.utils";

const ROWS: &str = "- {model_name: emb, litellm_params: {model: my-model, custom_llm_provider: my-llm, api_key: own, api_base: https://handler.invalid/v1, weight: 1}}
- {model_name: other, model_info: {team_id: red, team_public_model_name: unrelated}, litellm_params: {model: huggingface/org/embed, mock_response: [9]}}
- {model_name: emb, model_info: {id: rejected}, litellm_params: {model: my-llm/my-model, tag_regex: ['('], mock_response: [8], weight: 1}}";

fn configured_router(startup: &str, live: &str) -> (Config, ProxyRouter) {
    let source = format!(
        "model_list:\n{startup}\nlitellm_settings:\n  ssl_verify: false\n  custom_provider_map:\n  - {{provider: my-llm, custom_handler: legacy_settings_handler.handler}}"
    );
    let config = config_for(&source);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    parts.entries = serde_saphyr::from_str(live).unwrap();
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
        ProxyRouter::build_registered(parts, RouterMetadata::CostMapOnly, providers).unwrap();
    (config, router)
}

fn record_embedding(legacy: &mut LegacyProviders) -> Py<PyAny> {
    let (_, hook) = legacy.handlers.first_mut().unwrap();
    hook.host.attach(|py| {
        let object = &mut hook.object.loaded.object;
        let options = PyDict::new(py);
        options.set_item("wraps", object.bind(py)).unwrap();
        let mock = py.import("unittest.mock").unwrap();
        let wrapped = mock.call_method("Mock", (), Some(&options)).unwrap();
        let method = wrapped.getattr("aembedding").unwrap();
        *object = wrapped.unbind();
        method.unbind()
    })
}

fn install_response(py: Python<'_>) -> Option<Py<PyAny>> {
    let modules = py.import("sys").unwrap().getattr("modules").unwrap();
    if modules.contains(RESPONSE_MODULE).unwrap() {
        return None;
    }
    let _utils =
        PyModule::from_code(py, HANDLER_RESPONSE, c"utils.py", c"betterlite.types.utils").unwrap();
    Some(modules.unbind())
}

#[rstest]
#[case::configured(ROWS, ROWS)]
#[case::live_verification_with_missing_ca(
    "- {model_name: emb, model_info: {id: handler}, litellm_params: {model: my-llm/my-model}}",
    "- {model_name: emb, model_info: {id: handler}, litellm_params: {model: my-llm/my-model, ssl_verify: true, api_key: own, api_base: https://handler.invalid/v1}}"
)]
#[tokio::test]
async fn custom_embedding_uses_live_credentials(#[case] startup: &str, #[case] live: &str) {
    let (config, router) = configured_router(startup, live);
    let folder = tempdir().unwrap();
    let missing = folder.path().join("missing.pem").display().to_string();
    let environment = BTreeMap::from([("SSL_CERT_FILE".to_owned(), missing)]);
    let (chat, mut shared) = executor_and_shared(&config, environment, None);
    assert!(shared.router.install(router));
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/oracle/fixtures/legacy-settings/config.yaml");
    let hooks = PythonHooks::new(Some(path));
    let mut legacy = LegacyProviders::load(&config, &chat.deployments, &shared.environment, &hooks)
        .await
        .unwrap();
    let method = record_embedding(&mut legacy);
    let host = legacy.handler("my-llm").unwrap().host.clone();
    let installed = host.attach(install_response);
    shared.legacy_providers = Arc::new(legacy);
    shared.python_hooks = Arc::new(hooks);
    let state = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)));
    let key = caller_through_key_stage(r#"{"team_id":"red"}"#);
    let app = adapters::routes(Arc::clone(&state)).layer(Extension(key));
    let body = post(app, adapters::TEXT, StatusCode::OK).await;
    host.attach(|py| {
        if let Some(loaded) = installed {
            loaded.bind(py).del_item(RESPONSE_MODULE).unwrap();
        }
        let call = method.bind(py).getattr("call_args").unwrap();
        let args = call.getattr("kwargs").unwrap();
        assert!(args.get_item("api_key").unwrap().eq("own").unwrap());
        let base = args.get_item("api_base").unwrap();
        assert!(base.eq("https://handler.invalid/v1").unwrap());
    });
    state.shared.python_hooks.shutdown().await;
    let result: MockEmbeddingReply = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.model, "emb");
    assert_eq!(result.data[0].embedding, [0.25_f64, 0.5_f64]);
    assert_eq!(result.usage.total, 1);
}
