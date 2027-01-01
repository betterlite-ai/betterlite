mod tests;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_auth::auth_pubsub::clock::TokioClock;
use betterlite_auth::auth_pubsub::decode::decode_invalidation;
use betterlite_auth::auth_pubsub::endpoint::{
    AuthPubSub, AuthPubSubSubscription, PubSubMessage, RedisAuthPubSub, RedisAuthSubscription,
    TransportError,
};
use betterlite_auth::auth_pubsub::message;
use betterlite_auth::auth_pubsub::subscriber::CacheInvalidationSubscriber;
use betterlite_server_mcp::mcp::outbound_credentials::PER_USER_TOKEN_KEY_PREFIX;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use crate::state::ServerState;

pub(super) struct TokenEndpoint(RedisAuthPubSub);

pub(super) struct TokenSubscription(RedisAuthSubscription);

impl AuthPubSub for TokenEndpoint {
    type Subscription = TokenSubscription;

    fn channel(&self) -> String {
        self.0.channel()
    }

    async fn publish(&self, message: &str) -> Result<(), TransportError> {
        self.0.publish(message).await
    }

    async fn subscribe(&self) -> Result<Self::Subscription, TransportError> {
        self.0.subscribe().await.map(TokenSubscription)
    }
}

// The router also stores rate windows. Never forward unrelated deletes or counter writes to it.
fn token_drop(received: &PubSubMessage) -> bool {
    let Some(data) = received.data.as_deref() else {
        return false;
    };
    decode_invalidation(data)
        .ok()
        .and_then(|typed| message::read(&typed))
        .is_some_and(|update| {
            update.new_value.is_none() && update.cache_key.starts_with(PER_USER_TOKEN_KEY_PREFIX)
        })
}

impl AuthPubSubSubscription for TokenSubscription {
    async fn next_message(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<PubSubMessage>, TransportError> {
        let received = self.0.next_message(timeout).await?;
        Ok(received.filter(token_drop))
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        self.0.close().await
    }
}

pub(super) fn coordination(state: &ServerState) -> (Option<Arc<TokenEndpoint>>, TaskTracker) {
    let shared = &state.shared;
    let server = shared
        .audit
        .tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let endpoint = shared.redis.usage.as_ref().map(|cache| {
        Arc::new(TokenEndpoint(RedisAuthPubSub {
            cache: Arc::clone(cache),
        }))
    });
    (endpoint, server)
}

pub(in crate::app::mcp) fn watch_tokens(state: &Arc<ServerState>) {
    let (Some(endpoint), server) = coordination(state) else {
        return;
    };
    // The lifespan subscriber starts before the server creates the router's memory cache.
    let subscriber = Arc::new(CacheInvalidationSubscriber {
        endpoint,
        clock: TokioClock,
        user_cache: Arc::clone(&state.shared.auth_cache),
        additional: vec![Arc::clone(&state.shared.cache.in_memory_cache)],
        evictions: Vec::new(),
        session: Mutex::default(),
    });
    let closing = server.clone();
    let owner = Arc::downgrade(state);
    subscriber.start();
    let _drain = server.spawn(async move {
        while !closing.is_closed() && owner.upgrade().is_some() {
            sleep(Duration::from_millis(100)).await;
        }
        subscriber.stop().await;
    });
}
