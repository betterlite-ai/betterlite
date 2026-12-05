#![cfg(test)]
use super::super::{Lists, invalidation::TokenInvalidation, key::DiscoveryKey};
use super::support::capture;
use crate::mcp::outbound_credentials::TokenStoreUnavailable;
use betterlite_config::sections::mcp_discovery::Settings;
use betterlite_core::api::mcp_client_resources::types::{Prompt, Resource, ResourceTemplate};
use betterlite_mcp::discovery_slots::clock::TokioClock;
use std::sync::{Arc, Mutex};
use tracing::instrument::WithSubscriber as _;

struct Store<'lists> {
    lists: &'lists Lists,
    calls: &'lists Mutex<Vec<String>>,
    name: &'static str,
}
impl TokenInvalidation for Store<'_> {
    async fn invalidate(&self, user: &str, server: &str) -> Result<(), TokenStoreUnavailable> {
        let key = DiscoveryKey(server.to_owned(), None);
        assert!(
            self.lists
                .prompts
                .get(key.clone(), async { Ok(Vec::new()) })
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            self.lists
                .resources
                .get(key.clone(), async { Ok(Vec::new()) })
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            self.lists
                .templates
                .get(key, async { Ok(Vec::new()) })
                .await
                .unwrap()
                .is_empty()
        );
        self.calls
            .lock()
            .unwrap()
            .push(format!("{}:{user}:{server}", self.name));
        Err(TokenStoreUnavailable {
            detail: "failure".to_owned(),
        })
    }
}
#[tokio::test]
async fn invalidates_lists_before_tokens() {
    let lists = Lists::new(&Settings::default(), Arc::new(TokioClock)).unwrap();
    seed_lists(&lists).await;
    let calls = Mutex::new(Vec::new());
    let store = Store {
        lists: &lists,
        calls: &calls,
        name: "store",
    };
    let legacy = Store {
        lists: &lists,
        calls: &calls,
        name: "legacy",
    };
    let (dispatch, logs) = capture();
    lists
        .invalidate_user_oauth("u", "s", &store, &legacy)
        .with_subscriber(dispatch)
        .await;
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        text.contains("Failed to invalidate cached MCP OAuth token for user=u server=s: failure")
    );
    assert!(
        text.contains("Failed to drop legacy cached MCP OAuth token for user=u server=s: failure")
    );
    assert_eq!(*calls.lock().unwrap(), ["store:u:s", "legacy:u:s"]);
}

use super::super::invalidation::OAuthStore;
use crate::mcp::oauth_caches::MCPPerUserTokenCache;
use crate::mcp::outbound_credentials::{
    InvalidatableOAuthTokenStore, OAuthToken, OAuthTokenStore, TokenCacheBackend, TokenKey,
};
use async_trait::async_trait;
use std::time::Duration;
struct Tokens(Mutex<Vec<String>>);
#[async_trait]
impl OAuthTokenStore for Tokens {
    async fn fetch(
        &self,
        _user: &str,
        _server: &str,
    ) -> Result<Option<OAuthToken>, TokenStoreUnavailable> {
        Ok(None)
    }
}
#[async_trait]
impl InvalidatableOAuthTokenStore for Tokens {
    async fn invalidate(&self, user_id: &str, server_id: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{user_id}:{server_id}"));
    }
}
#[async_trait]
impl TokenCacheBackend for Tokens {
    async fn get(&self, _key: &TokenKey) -> Option<OAuthToken> {
        None
    }
    async fn set(&self, _key: &TokenKey, _token: &OAuthToken, _ttl: Duration) {}
    async fn delete(&self, key: &TokenKey) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{}:{}", key.user_id, key.server_id));
    }
}
#[tokio::test]
async fn existing_token_adapters_run() {
    let store = Tokens(Mutex::new(Vec::new()));
    let legacy = MCPPerUserTokenCache {
        backend: Tokens(Mutex::new(Vec::new())),
    };
    let lists = Lists::new(&Settings::default(), Arc::new(TokioClock)).unwrap();
    let (dispatch, logs) = capture();
    lists
        .invalidate_user_oauth("u", "s", &OAuthStore(&store), &legacy)
        .with_subscriber(dispatch)
        .await;
    assert_eq!(*store.0.lock().unwrap(), ["u:s"]);
    assert_eq!(*legacy.backend.0.lock().unwrap(), ["u:s"]);
    assert!(logs.0.lock().unwrap().is_empty());
}

async fn seed_lists(lists: &Lists) {
    let key = DiscoveryKey("s".to_owned(), None);
    let prompts: Vec<Prompt> = serde_json::from_str(r#"[{"name":"p"}]"#).unwrap();
    let resources: Vec<Resource> =
        serde_json::from_str(r#"[{"name":"r","uri":"file:///r"}]"#).unwrap();
    let templates: Vec<ResourceTemplate> =
        serde_json::from_str(r#"[{"name":"t","uriTemplate":"file:///{id}"}]"#).unwrap();
    lists
        .prompts
        .get(key.clone(), async { Ok(prompts) })
        .await
        .unwrap();
    lists
        .resources
        .get(key.clone(), async { Ok(resources) })
        .await
        .unwrap();
    lists
        .templates
        .get(key, async { Ok(templates) })
        .await
        .unwrap();
}
