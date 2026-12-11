#![cfg(test)]

use super::{CATALOG, Selection, router};
use axum::{
    Extension,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use betterlite_logging::registry::{
    CallbackRegistry,
    identity::{Attribute, CallbackIdentity},
    phases::CallbackList,
    sink::CallbackSink,
};
use betterlite_server_base::auth_context::testing::master_caller;
use indexmap::IndexMap;
use rstest::rstest;
use std::{collections::BTreeSet, sync::Arc};
use tokio::sync::RwLock;
use tower::ServiceExt as _;

#[rstest]
#[case::list("/callbacks/list")]
#[case::configs("/callbacks/configs")]
#[tokio::test]
async fn requires_authentication(#[case] path: &str) {
    let app = router(Arc::new(RwLock::new(CallbackRegistry::new(10))));
    let response = app
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn complete_catalog_is_packaged() {
    let app =
        router(Arc::new(RwLock::new(CallbackRegistry::new(0)))).layer(Extension(master_caller()));
    let response = app
        .oneshot(
            Request::get("/callbacks/configs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(
        to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap()
            .as_ref(),
        CATALOG.as_bytes()
    );
    let entries: Vec<Metadata> = serde_json::from_str(CATALOG).unwrap();
    assert!(entries.iter().any(|entry| entry.id == "langfuse"));
    assert_eq!(entries.len(), 19);
}

#[derive(serde::Deserialize)]
struct Metadata {
    id: String,
}

#[tokio::test]
async fn lists_live_registry_without_credentials() {
    let registry = Arc::new(RwLock::new(CallbackRegistry::new(20)));
    let app = router(Arc::clone(&registry)).layer(Extension(master_caller()));
    let mut callbacks = registry.write().await;
    register_fixtures(&mut callbacks);
    drop(callbacks);
    let response = app
        .oneshot(Request::get("/callbacks/list").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 10_000).await.unwrap();
    let body: Selection = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body.success.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from(["success".to_owned()])
    );
    assert_eq!(
        body.failure.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from(["failure".to_owned()])
    );
    assert_eq!(
        body.success_and_failure
            .into_iter()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["both".to_owned(), "general".to_owned()])
    );
    assert!(
        !String::from_utf8(bytes.to_vec())
            .unwrap()
            .contains("private")
    );
}

fn register_fixtures(registry: &mut CallbackRegistry) {
    for (name, list) in [
        ("general", CallbackList::Callbacks),
        ("success", CallbackList::Success),
        ("failure", CallbackList::Failure),
        ("both", CallbackList::Success),
        ("both", CallbackList::Failure),
        ("input", CallbackList::Input),
        ("success", CallbackList::Success),
    ] {
        let identity = CallbackIdentity {
            class_name: name.to_owned(),
            attributes: IndexMap::from([(
                "token".to_owned(),
                Attribute::Text("private".to_owned()),
            )]),
        };
        let _registration = registry.register(identity, CallbackSink::Tracing, list);
    }
}
