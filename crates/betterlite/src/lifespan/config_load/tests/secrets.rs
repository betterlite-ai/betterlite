use std::error::Error as _;
use std::sync::{Arc, PoisonError};

use betterlite_config::types::Config;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::shared_ports::secrets::production_secret_lookup;
use betterlite_server_management::python_hooks::PythonHooks;

use super::super::environment::resolve_environment;
use super::super::error::ConfigLoadError;
use super::super::secrets::bootstrap_secrets;
use super::support::MockVault;
use crate::lifespan::ports::Env;
use crate::lifespan::router_boot::tests::support::{
    config_from, config_with_lookup, environment, inject, object, text,
};

const VAULT_CONFIG: &str =
    "model_list: []\ngeneral_settings:\n  key_management_system: hashicorp_vault\n";

async fn vault_exports(mut config: Config, process: &Env, vault: &MockVault) -> Arc<SecretLookup> {
    inject(
        &mut config,
        "environment_variables",
        object(vec![
            ("OPENAI_API_KEY", text("os.environ/OPENAI_API_KEY")),
            ("LITERAL", text("plain-value")),
        ]),
    );
    let stored = Arc::new(production_secret_lookup(process));
    let hooks = Arc::new(PythonHooks::new(None));
    let secrets = bootstrap_secrets(Arc::clone(&stored), &config, None, process, &hooks)
        .await
        .expect("the vault manager initializes");
    assert!(Arc::ptr_eq(&stored, &secrets));
    assert!(
        secrets
            .manager
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    );
    let resolved = resolve_environment(&mut config, process, secrets.as_ref())
        .await
        .expect("the environment resolves");
    let overlay = resolved.lock().await;
    check_exports(&overlay, process);
    drop(overlay);
    let requests = vault.requests();
    assert_eq!(requests.len(), 3);
    assert!(config.general_settings.master_key.is_some());
    assert!(requests[0].starts_with("GET /v1/secret/data/OPENAI_API_KEY "));
    assert!(requests[1].starts_with("GET /v1/secret/data/LITELLM_MASTER_KEY "));
    assert!(requests[2].starts_with("GET /v1/secret/data/STORE_MODEL_IN_DB "));
    assert!(config.sections.model_public_settings.store_model_in_db);
    secrets
}

fn check_exports(overlay: &Env, process: &Env) {
    assert!(
        overlay
            .get("OPENAI_API_KEY")
            .is_some_and(|key| key == "sk-vault-secret")
    );
    assert_eq!(
        overlay.get("LITERAL").map(String::as_str),
        Some("plain-value")
    );
    assert_eq!(
        overlay.get("HCP_VAULT_TOKEN"),
        process.get("HCP_VAULT_TOKEN")
    );
}

#[tokio::test]
async fn bootstrap_secrets_initializes_the_manager_before_the_overlay_resolves_a_reference() {
    let vault = MockVault::start();
    let address = format!("http://{}", vault.address);
    let variables = [
        ("HCP_VAULT_ADDR", address.as_str()),
        ("HCP_VAULT_TOKEN", "vault-token"),
    ];
    let config = config_with_lookup(VAULT_CONFIG, &variables);
    let secrets = vault_exports(config, &environment(&variables), &vault).await;
    let clone = secrets.as_ref().clone();
    *clone
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = None;
    assert!(
        secrets
            .manager
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    );
}

#[tokio::test]
async fn resolve_environment_falls_back_to_the_process_environment_without_a_manager() {
    let process_env = environment(&[("OPENAI_API_KEY", "sk-from-env")]);
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "environment_variables",
        object(vec![("OPENAI_API_KEY", text("os.environ/OPENAI_API_KEY"))]),
    );
    let hooks = Arc::new(PythonHooks::new(None));
    let secrets = bootstrap_secrets(
        Arc::new(production_secret_lookup(&process_env)),
        &config,
        None,
        &process_env,
        &hooks,
    )
    .await
    .expect("bootstrap succeeds");
    assert!(
        secrets
            .manager
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    );
    let resolved = resolve_environment(&mut config, &process_env, secrets.as_ref())
        .await
        .expect("the environment resolves");
    let overlay = resolved.lock().await;
    assert_eq!(
        overlay.get("OPENAI_API_KEY").map(String::as_str),
        Some("sk-from-env")
    );
}

#[tokio::test]
async fn bootstrap_secrets_resolves_an_environment_reference_for_the_manager_name() {
    let vault = MockVault::start();
    let address = format!("http://{}", vault.address);
    let process_env = environment(&[
        ("HCP_VAULT_ADDR", address.as_str()),
        ("HCP_VAULT_TOKEN", "vault-token"),
        ("KMS_NAME", "hashicorp_vault"),
    ]);
    let mut config = config_from("model_list: []\n");
    config
        .sections
        .secret_manager_bootstrap
        .key_management_system = Some("os.environ/KMS_NAME".to_owned());
    drop(vault_exports(config, &process_env, &vault).await);
}

#[tokio::test]
async fn bootstrap_secrets_reports_an_invalid_key_management_system() {
    let mut config = config_from("model_list: []\n");
    config
        .sections
        .secret_manager_bootstrap
        .key_management_system = Some("not_a_system".to_owned());
    let process_env = environment(&[]);
    let hooks = Arc::new(PythonHooks::new(None));
    let error = bootstrap_secrets(
        Arc::new(production_secret_lookup(&process_env)),
        &config,
        None,
        &process_env,
        &hooks,
    )
    .await
    .err()
    .expect("the system is refused");
    let ConfigLoadError::SecretsManager(source) = error else {
        panic!("the error is the secret manager error");
    };
    assert_eq!(source.to_string(), "could not select the secret manager");
    assert_eq!(
        source.as_ref().source().map(ToString::to_string).as_deref(),
        Some("Invalid Key Management System selected")
    );
}

#[tokio::test]
async fn resolve_environment_reports_a_non_mapping_environment_variables_value() {
    let process_env = environment(&[]);
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "environment_variables", text("not-a-mapping"));
    let hooks = Arc::new(PythonHooks::new(None));
    let secrets = bootstrap_secrets(
        Arc::new(production_secret_lookup(&process_env)),
        &config,
        None,
        &process_env,
        &hooks,
    )
    .await
    .expect("bootstrap succeeds");
    let error = resolve_environment(&mut config, &process_env, secrets.as_ref())
        .await
        .expect_err("the overlay refuses a non-mapping");
    assert_eq!(
        error.to_string(),
        "config field 'environment_variables' must be a mapping"
    );
}
