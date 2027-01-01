#![cfg(test)]

use betterlite_auth::auth_pubsub::channel::invalidation_channel;
use betterlite_auth::auth_pubsub::endpoint::{
    AuthPubSub as _, AuthPubSubSubscription as _, PubSubMessage, RedisAuthPubSub,
};
use betterlite_redis_fixture::server::RedisFixture;
use rstest::rstest;

use super::{TokenEndpoint, token_drop};
use crate::budget_services::tests::support::redis_cache;

#[rstest]
#[case::absent(None)]
#[case::malformed(Some("invalid"))]
#[case::missing_key(Some("{}"))]
#[case::other_key(Some(r#"{"cache_key":"mcp:per_user_token_other:user:docs"}"#))]
#[case::counter(Some(r#"{"cache_key":"mcp:per_user_token:user:docs","new_value":0}"#))]
fn ignores_non_revocations(#[case] payload: Option<&str>) {
    let received = PubSubMessage {
        data: payload.map(|text| text.as_bytes().to_vec()),
    };
    assert!(!token_drop(&received));
}

#[tokio::test]
async fn closing_a_subscription_releases_the_auth_channel() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = redis_cache(&fixture).await;
    let endpoint = TokenEndpoint(RedisAuthPubSub { cache });
    assert_eq!(endpoint.channel(), invalidation_channel(None));
    let mut subscription = endpoint.subscribe().await.unwrap();
    assert!(subscription.0.subscription.is_some());
    subscription.close().await.unwrap();
    assert!(subscription.0.subscription.is_none());
}
