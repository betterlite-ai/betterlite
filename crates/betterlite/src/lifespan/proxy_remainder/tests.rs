#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderMap, header};
use axum::routing::get;
use betterlite_server::app::mcp::{mount, mount_public};
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::shared_state::shared_from_process;
use betterlite_server::state::ServerState;
use betterlite_server_management::audit::callbacks::AuditCallbackEntry;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::boot_registries::test_support::loaded_config;
use crate::lifespan::tests::handoff_support::{HandoffSetup, PLAIN, address, count, start_handoff};

#[tokio::test]
async fn audit_disabled_dotted_config_updates_the_shared_service_once() {
    let handoff = start_handoff(HandoffSetup {
        config: "general_settings:\n  master_key: sk-test\nmodel_list: []\nlitellm_settings:\n  store_audit_logs: false\n  audit_log_callbacks: [logging.Logger]\n",
        environment: &[],
        extras: &[],
    }).await;
    let service = &handoff.started().stop.audit;
    assert_eq!(handoff.pointer("start_audit service"), address(service));
    assert_eq!(count(&handoff.entries(), "start_audit"), 1);
    assert_eq!(service.settings.config.store_audit_logs, Some(false));
    assert!(!service.settings.config.is_audit_logging_enabled(None));
    {
        let callbacks = service.callbacks.lock().unwrap();
        assert!(
            matches!(callbacks.as_slice(), [AuditCallbackEntry::Python(hook)] if hook.value == "logging.Logger")
        );
    };
    handoff.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manager_bootstraps_before_reference_resolution() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let vault = Router::new().route(
        "/v1/secret/data/OPENAI_API_KEY",
        get(|headers: HeaderMap| async move {
            assert_eq!(headers.get("x-vault-token").unwrap(), "vault-token");
            (
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"data":{"data":{"key":"sk-manager-only"}}}"#,
            )
        }),
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, vault).await.unwrap() });
    let handoff = start_handoff(HandoffSetup {
        config: "model_list: []\ngeneral_settings:\n  master_key: sk-test\n  key_management_system: hashicorp_vault\nenvironment_variables:\n  OPENAI_API_KEY: os.environ/OPENAI_API_KEY\n",
        environment: &[
            ("HCP_VAULT_ADDR", url.as_str()),
            ("HCP_VAULT_TOKEN", "vault-token"),
            // The typed loader requires a defined variable. Only Vault knows the credential.
            ("OPENAI_API_KEY", ""),
        ],
        extras: &[],
    }).await;
    let started = handoff.started();
    let audit_secrets = handoff.pointer("start_audit secrets");
    assert_eq!(audit_secrets, address(&started.secrets));
    assert_eq!(
        started
            .environment
            .lock()
            .await
            .get("OPENAI_API_KEY")
            .map(String::as_str),
        Some("sk-manager-only")
    );
    handoff.stop().await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn mcp_tools_load_once_before_both_mounts() {
    let source = "general_settings:\n  master_key: sk-test\nmcp_tools:\n  - {name: encode, description: Encode JSON, handler: json.dumps}\n";
    let handoff = start_handoff(HandoffSetup {
        config: source,
        ..PLAIN
    })
    .await;
    let started = handoff.started();
    let tools = &started.mcp_registry.tools;
    let loaded = tools.get_tool("encode").unwrap();
    let config = loaded_config(source);
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(7_u64)).unwrap();
    let mut shared =
        shared_from_process(&config, &chat, Arc::clone(&started.python_hooks)).unwrap();
    Arc::get_mut(&mut shared).unwrap().mcp_registry = Arc::clone(&started.mcp_registry);
    let state = Arc::new(ServerState::new(&config, Arc::new(chat), shared));
    drop(mount(Router::new(), &state));
    drop(mount_public(Router::new(), &state));
    let after = tools.get_tool("encode").unwrap();
    assert!(Arc::ptr_eq(&loaded.handler, &after.handler));
    assert_eq!(tools.list_tools(None).len(), 1);
    drop(state);
    handoff.stop().await;
}
