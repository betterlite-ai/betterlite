#![cfg(test)]

use axum::Router;
use axum::http::{HeaderMap, header};
use axum::routing::get;
use betterlite_server_management::audit::callbacks::AuditCallbackEntry;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::lifespan::tests::handoff_support::{HandoffSetup, address, count, start_handoff};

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

#[tokio::test]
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
    assert_eq!(
        handoff.pointer("start_audit secrets"),
        address(&started.secrets)
    );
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
