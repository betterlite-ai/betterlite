#![cfg(test)]
use crate::allowed_union::open::OpenChannels as _;
use crate::allowed_union::tests::support::{auth, registry, strings, subject, union};
use betterlite_auth::source_auth::{fixtures::admitted_subject, with_explicit_grants_only};
use rstest::rstest;

#[rstest]
#[case::absent(r#"{"user_id":"test-user"}"#, true)]
#[case::null(r#"{"user_id":"test-user","object_permission":{"object_permission_id":"test-p","mcp_servers":null}}"#, true)]
#[case::empty(r#"{"user_id":"test-user","object_permission":{"object_permission_id":"test-p","mcp_servers":[]}}"#, false)]
#[case::scoped(r#"{"user_id":"test-user","object_permission":{"object_permission_id":"test-p","mcp_servers":["test-grant"]}}"#, false)]
#[tokio::test]
async fn credential_and_subject(#[case] json: &str, #[case] submitted: bool) {
    let registry = registry();
    let resolver = union(&registry);
    let caller = auth(json);
    let result = resolver.open_server_ids(Some(&caller), None, None).await;
    assert_eq!(result.contains(&"test-closed".to_owned()), submitted);
    assert!(result.contains(&"test-open".to_owned()));
    let admitted = subject(json);
    assert_eq!(
        resolver
            .open_server_ids(Some(&admitted), Some(&[]), None)
            .await,
        strings(&["test-own", "test-closed"])
    );
}

#[tokio::test]
async fn injected_channels_and_pins() {
    let registry = registry();
    let resolver = union(&registry);
    let caller = auth(r#"{"user_id":"test-user"}"#);
    let injected = strings(&["test-closed", "test-grant", "test-closed"]);
    assert_eq!(
        resolver
            .open_server_ids(Some(&caller), Some(&injected), Some(&injected))
            .await,
        strings(&["test-grant", "test-closed"])
    );
    assert!(
        resolver
            .open_server_ids(None, Some(&[]), Some(&[]))
            .await
            .is_empty()
    );
    let explicit = with_explicit_grants_only(caller);
    assert!(
        resolver
            .open_server_ids(Some(&explicit), None, None)
            .await
            .is_empty()
    );
    let pinned = admitted_subject(
        serde_json::from_str(r#"{"user_id":"test-user"}"#).unwrap(),
        Some(String::new()),
        false,
    )
    .unwrap();
    assert!(
        resolver
            .open_server_ids(Some(&pinned), None, None)
            .await
            .is_empty()
    );
    assert!(resolver.reads.calls.lock().unwrap().is_empty());
    assert!(resolver.cache.calls.lock().unwrap().is_empty());
}
