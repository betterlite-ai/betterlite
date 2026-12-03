#![cfg(test)]
use super::super::ancillary::{HttpDetail, RestTool, session_id};
use super::super::denial::ErrorDetail;
use async_trait::async_trait;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_mcp::credential_contracts::byok_cache::{ByokCredentialCache, SystemClock};
use rstest::rstest;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

#[rstest]
#[case::absent(vec![], None)]
#[case::unrelated(vec![("x", "value")], None)]
#[case::case(vec![("MCP-Session-ID", "session")], Some("session"))]
#[case::first(vec![("mcp-session-id", "one"), ("MCP-SESSION-ID", "two")], Some("one"))]
#[case::explicit_empty(vec![("mcp-session-id", "")], Some(""))]
fn session_header(#[case] input: Vec<(&str, &str)>, #[case] expected: Option<&str>) {
    let headers: Vec<_> = input
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    assert_eq!(session_id(&headers), expected);
}

#[test]
fn rest_tool_and_detail() {
    let decoded: RestTool = serde_json::from_str(
        r#"{"name":"read","inputSchema":{},"mcp_info":{"server_name":"server"}}"#,
    )
    .unwrap();
    let encoded = serde_json::to_string(&decoded).unwrap();
    let round_trip: RestTool = serde_json::from_str(&encoded).unwrap();
    assert_eq!(round_trip, decoded);
    assert!(round_trip.mcp_info.is_some());
    let defaulted: RestTool = serde_json::from_str(r#"{"name":"read"}"#).unwrap();
    assert!(defaulted.mcp_info.is_none());
    assert!(
        serde_json::to_string(&defaulted)
            .unwrap()
            .contains("\"mcp_info\":null")
    );
    assert_eq!(HttpDetail::Message("text".to_owned()).message(), "text");
    assert_eq!(
        HttpDetail::Error(ErrorDetail {
            error: "denied".to_owned()
        })
        .message(),
        "denied"
    );
}

struct Publisher<'cache> {
    cache: &'cache ByokCredentialCache,
    published: Mutex<Vec<String>>,
}
#[async_trait]
impl InvalidationTransport for Publisher<'_> {
    async fn publish(&self, key: &str, value: Option<f64>, ttl: Option<f64>) {
        assert!(
            self.cache
                .get_cached_byok_credential("user", "server")
                .is_none()
        );
        assert_eq!(value, None);
        assert_eq!(ttl, None);
        self.published.lock().unwrap().push(key.to_owned());
    }
    async fn evict_and_broadcast(&self, _keys: &[String], _local: &dyn LocalEviction) {
        panic!("only publish is needed")
    }
}

#[tokio::test]
async fn invalidates_local_then_peers() {
    let cache = ByokCredentialCache {
        max_size: 4,
        ttl: Duration::from_secs(60),
        clock: Box::new(SystemClock),
        entries: Mutex::new(HashMap::new()),
    };
    cache.cache_byok_credential("user", "server", None);
    cache.cache_byok_credential("other", "server", None);
    let publisher = Publisher {
        cache: &cache,
        published: Mutex::new(Vec::new()),
    };
    let key = cache.invalidate_byok_credential("user", "server");
    publisher.publish(&key, None, None).await;
    assert!(
        cache
            .get_cached_byok_credential("other", "server")
            .is_some()
    );
    assert_eq!(
        *publisher.published.lock().unwrap(),
        vec!["mcp_byok_credential:user:server"]
    );
}
