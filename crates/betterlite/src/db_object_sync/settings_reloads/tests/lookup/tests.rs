#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::PoisonError;

use axum::Router;
use axum::routing::get;
use betterlite_secret_managers::secret_types::SecretAccessMode;
use secrecy::ExposeSecret as _;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::task::JoinSet;

use super::support::{Harness, dual_cache, sealed};

#[test]
fn vault_reload_changes_the_deployment_lookup() {
    let runtime = Runtime::new().unwrap();
    let harness = runtime.block_on(Harness::start(None));
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let mut servers = JoinSet::new();
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let config = format!(
            r#"{{"vault_addr":"http://{address}","vault_token":"{}"}}"#,
            sealed(harness.cipher.as_ref(), "vault-token")
        );
        harness
            .database()
            .seed_override("hashicorp_vault", &config)
            .await;
        reloads.reload_vault_config().await;
        let app = vault_route();
        servers.spawn(async move { axum::serve(listener, app).await.unwrap() });
    });
    check_managed_lookup(&harness);
    runtime.block_on(servers.shutdown());
    runtime.block_on(async {
        harness
            .database()
            .seed_override("hashicorp_vault", "null")
            .await;
        reloads.reload_vault_config().await;
        assert!(
            harness
                .lookup
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .manager
                .is_none()
        );
        harness.close().await;
    });
}

fn check_managed_lookup(harness: &Harness) {
    let lookup = harness
        .lookup
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = lookup.manager.as_ref().unwrap();
    assert_eq!(manager.hosted_keys.as_ref().unwrap().as_slice(), ["REMOTE"]);
    assert_eq!(manager.access_mode, SecretAccessMode::ReadAndWrite);
    let env = BTreeMap::from([("LOCAL".to_owned(), "local".to_owned())]);
    let remote = lookup
        .get_secret_str(&env, "REMOTE", None)
        .unwrap()
        .unwrap();
    assert_eq!(remote.expose_secret(), "managed");
    let local = lookup.get_secret_str(&env, "LOCAL", None).unwrap().unwrap();
    assert_eq!(local.expose_secret(), "local");
}

fn vault_route() -> Router {
    Router::new().route(
        "/v1/secret/data/REMOTE",
        get(async || r#"{"data":{"data":{"key":"managed"}}}"#),
    )
}
