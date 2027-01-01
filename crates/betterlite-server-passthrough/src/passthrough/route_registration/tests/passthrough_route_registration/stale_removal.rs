use super::super::support::{
    lock_state, parse_endpoint, register_with, registry_keys, route_count, shared,
};

#[tokio::test]
async fn stale_removal_drops_a_route_from_a_prior_load() {
    let routes = shared();
    let first =
        parse_endpoint(r#"{"id":"e1","path":"/a","target":"https://upstream","methods":["GET"]}"#);
    let second =
        parse_endpoint(r#"{"id":"e2","path":"/b","target":"https://upstream","methods":["GET"]}"#);
    register_with(&routes, &[first.clone(), second], None, &[]).await;
    register_with(&routes, &[first], None, &[]).await;
    assert_eq!(registry_keys(&routes), ["e1:exact:/a:GET".to_owned()]);
    let state = lock_state(&routes);
    assert_eq!(state.endpoints.len(), 1);
    assert_eq!(state.table.order().len(), 2);
}

#[tokio::test]
async fn stale_removal_keeps_a_path_shared_with_a_live_endpoint() {
    let routes = shared();
    let first = parse_endpoint(
        r#"{"id":"e1","path":"/shared","target":"https://upstream","auth":true,"methods":["GET"]}"#,
    );
    let second = parse_endpoint(
        r#"{"id":"e2","path":"/shared","target":"https://upstream","auth":true,"methods":["POST"]}"#,
    );
    register_with(&routes, &[first, second.clone()], None, &[]).await;
    register_with(&routes, &[second], None, &[]).await;
    assert_eq!(registry_keys(&routes), ["e2:exact:/shared:POST".to_owned()]);
    assert_eq!(route_count(&routes, "/shared"), 1);
}

#[tokio::test]
async fn stale_removal_keeps_a_base_openai_route() {
    let routes = shared();
    let endpoint = parse_endpoint(
        r#"{"id":"e1","path":"/v1/chat/completions","target":"https://upstream","auth":true,"methods":["POST"]}"#,
    );
    register_with(&routes, &[endpoint], None, &[]).await;
    register_with(&routes, &[], None, &[]).await;
    assert!(registry_keys(&routes).is_empty());
    assert_eq!(route_count(&routes, "/v1/chat/completions"), 1);
}

#[tokio::test]
async fn stale_removal_removes_an_unowned_path() {
    let routes = shared();
    let endpoint = parse_endpoint(
        r#"{"id":"e1","path":"/custom","target":"https://upstream","auth":true,"methods":["GET"]}"#,
    );
    register_with(&routes, &[endpoint], None, &[]).await;
    register_with(&routes, &[], None, &[]).await;
    assert_eq!(route_count(&routes, "/custom"), 0);
}

#[tokio::test]
async fn stale_removal_removes_an_unowned_wildcard() {
    let routes = shared();
    let endpoint = parse_endpoint(
        r#"{"id":"e1","path":"/custom","target":"https://upstream","auth":true,"include_subpath":true,"methods":["GET"]}"#,
    );
    register_with(&routes, &[endpoint], None, &[]).await;
    register_with(&routes, &[], None, &[]).await;
    assert_eq!(route_count(&routes, "/custom"), 0);
    assert_eq!(route_count(&routes, "/custom/*"), 0);
}

#[tokio::test]
async fn stale_removal_keeps_a_wildcard_owned_by_a_live_subpath() {
    let routes = shared();
    let first = parse_endpoint(
        r#"{"id":"e1","path":"/custom","target":"https://upstream","auth":true,"include_subpath":true,"methods":["GET"]}"#,
    );
    let second = parse_endpoint(
        r#"{"id":"e2","path":"/custom","target":"https://upstream","auth":true,"include_subpath":true,"methods":["GET"]}"#,
    );
    register_with(&routes, &[first, second.clone()], None, &[]).await;
    register_with(&routes, &[second], None, &[]).await;
    assert_eq!(
        registry_keys(&routes),
        [
            "e2:exact:/custom:GET".to_owned(),
            "e2:subpath:/custom:GET".to_owned()
        ]
    );
    assert_eq!(route_count(&routes, "/custom"), 1);
    assert_eq!(route_count(&routes, "/custom/*"), 1);
}

#[tokio::test]
async fn stale_removal_removes_a_wildcard_when_only_an_exact_route_is_live() {
    let routes = shared();
    let first = parse_endpoint(
        r#"{"id":"e1","path":"/custom","target":"https://upstream","auth":true,"include_subpath":true,"methods":["GET"]}"#,
    );
    let second = parse_endpoint(
        r#"{"id":"e2","path":"/custom","target":"https://upstream","auth":true,"methods":["GET"]}"#,
    );
    register_with(&routes, &[first, second.clone()], None, &[]).await;
    register_with(&routes, &[second], None, &[]).await;
    assert_eq!(route_count(&routes, "/custom"), 1);
    assert_eq!(route_count(&routes, "/custom/*"), 0);
}

#[tokio::test]
async fn stale_removal_keeps_the_path_after_an_auth_flip() {
    let routes = shared();
    let enforced = parse_endpoint(
        r#"{"id":"e1","path":"/custom","target":"https://upstream","auth":true,"methods":["GET"]}"#,
    );
    let open = parse_endpoint(
        r#"{"id":"e1","path":"/custom","target":"https://upstream","auth":false,"methods":["GET"]}"#,
    );
    register_with(&routes, &[enforced], None, &[]).await;
    register_with(&routes, &[open], None, &[]).await;
    assert_eq!(route_count(&routes, "/custom"), 1);
}

#[tokio::test]
async fn stale_removal_removes_a_wildcard_when_the_subpath_route_is_dropped() {
    let routes = shared();
    let with_subpath = parse_endpoint(
        r#"{"id":"e1","path":"/custom","target":"https://upstream","auth":true,"include_subpath":true,"methods":["GET"]}"#,
    );
    let without_subpath = parse_endpoint(
        r#"{"id":"e1","path":"/custom","target":"https://upstream","auth":true,"methods":["GET"]}"#,
    );
    register_with(&routes, &[with_subpath], None, &[]).await;
    register_with(&routes, &[without_subpath], None, &[]).await;
    assert_eq!(registry_keys(&routes), ["e1:exact:/custom:GET".to_owned()]);
    assert_eq!(route_count(&routes, "/custom"), 1);
    assert_eq!(route_count(&routes, "/custom/*"), 0);
}
