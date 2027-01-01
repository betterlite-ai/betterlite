#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::PoisonError;

use axum::Router;
use axum::routing::get;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_types::SecretAccessMode;
use secrecy::ExposeSecret as _;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::task::JoinSet;

use super::support::{Harness, dual_cache, sealed};

#[tokio::test]
async fn vault_reload_reaches_a_lookup_cloned_before_it() {
    let runtime = Runtime::new().unwrap();
    let harness = runtime.block_on(Harness::start(None));
    let lookup = harness.lookup.clone();
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let mut servers = JoinSet::new();
    runtime.block_on(install_vault(&harness, &mut servers, "managed"));
    runtime.block_on(reloads.reload_vault_config());
    check_managed_lookup(&lookup, "managed").await;

    runtime.block_on(install_vault(&harness, &mut servers, "replacement"));
    runtime.block_on(reloads.reload_vault_config());
    check_managed_lookup(&lookup, "replacement").await;

    runtime.block_on(async {
        harness
            .database()
            .seed_override("hashicorp_vault", "null")
            .await;
        reloads.reload_vault_config().await;
    });
    let cleared = lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(cleared.is_none());
    let env = BTreeMap::from([("REMOTE".to_owned(), "fallback".to_owned())]);
    let local = lookup
        .get_secret_str(&env, "REMOTE", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(local.expose_secret(), "fallback");
    runtime.block_on(servers.shutdown());
    runtime.block_on(harness.close());
}

async fn install_vault(harness: &Harness, servers: &mut JoinSet<()>, secret: &'static str) {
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
    let app = Router::new().route(
        "/v1/secret/data/REMOTE",
        get(async move || format!(r#"{{"data":{{"data":{{"key":"{secret}"}}}}}}"#)),
    );
    servers.spawn(async move { axum::serve(listener, app).await.unwrap() });
}

async fn check_managed_lookup(lookup: &SecretLookup, expected: &str) {
    let current = lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = current.as_ref().unwrap();
    assert_eq!(manager.hosted_keys.as_ref().unwrap().as_slice(), ["REMOTE"]);
    assert_eq!(manager.access_mode, SecretAccessMode::ReadAndWrite);
    let env = BTreeMap::from([("LOCAL".to_owned(), "local".to_owned())]);
    let remote = lookup
        .get_secret_str(&env, "REMOTE", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(remote.expose_secret(), expected);
    let local = lookup
        .get_secret_str(&env, "LOCAL", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(local.expose_secret(), "local");
}
