#![cfg(test)]

use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::Slot;
use betterlite_auth::auth_key_lookup::cache::KeyCache as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[tokio::test]
async fn management_evicts_the_live_auth_cache() {
    let url = Environment::parse_from(["key-update-cache"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  database_url: {}\n",
        fixture.options.url.expose_secret()
    ))
    .unwrap();
    let state = state_for(&config);
    assert!(state.auth_key_lookup.runtime().is_none());
    let authenticator = Slot::install(&state).await.unwrap();
    let runtime = state.auth_key_lookup.runtime().unwrap();
    assert!(Arc::ptr_eq(&authenticator, &runtime.authenticator));
    let hash = hash_token("sk-cache-test");
    let mut auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    runtime
        .invalidation
        .cache_key_object(&hash, &mut auth)
        .await
        .unwrap();
    assert!(runtime.cache.read_key(&hash).await.is_some());
    authenticator.authenticate("sk-cache-test").await.unwrap();
    runtime.invalidation.delete_cache_key_object(&hash).await;
    assert!(runtime.cache.read_key(&hash).await.is_none());
    authenticator
        .authenticate("sk-cache-test")
        .await
        .err()
        .unwrap();
    fixture.close_async().await.unwrap();
}
