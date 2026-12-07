use std::sync::Arc;

use axum::http::StatusCode;
use rstest::rstest;

use super::support::{FakeRouter, Fakes, authenticated, detail_error, send};

fn with_served(served: &[&str]) -> (Fakes, Arc<FakeRouter>) {
    let mut router = FakeRouter::new(&["gpt-group"]);
    router.served.insert(
        "gpt-group".to_owned(),
        served.iter().map(|name| (*name).to_owned()).collect(),
    );
    let shared = Arc::new(router);
    let mut fakes = Fakes::new();
    fakes.router = Some(Arc::clone(&shared));
    (fakes, shared)
}

#[rstest]
#[case::other_deployment(&["dep-b"])]
#[case::no_deployments(&[])]
#[tokio::test]
async fn a_foreign_deployment_is_refused(#[case] served: &[&str]) {
    let (fakes, router) = with_served(served);
    let response = send(
        &fakes,
        authenticated(
            "POST",
            "/azure/gpt-group/openai/deployments/dep-a/chat/completions",
        ),
    )
    .await;
    let expected = "deployment 'dep-a' in the path is not served by model group 'gpt-group'; put the model group name in the deployments segment";
    assert_eq!(
        detail_error(response).await,
        (StatusCode::BAD_REQUEST, expected.to_owned())
    );
    assert!(router.relays().is_empty());
}

#[rstest]
#[case::exact_match(&["dep-a"])]
#[case::different_case(&["DEP-A"])]
#[tokio::test]
async fn a_deployment_the_group_serves_is_relayed(#[case] served: &[&str]) {
    let (fakes, router) = with_served(served);
    let response = send(
        &fakes,
        authenticated(
            "POST",
            "/azure/gpt-group/openai/deployments/dep-a/chat/completions",
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let relays = router.relays();
    assert_eq!(relays[0].model, "gpt-group");
    assert_eq!(
        relays[0].endpoint,
        "gpt-group/openai/deployments/dep-a/chat/completions"
    );
}

#[tokio::test]
async fn a_deployment_named_after_the_group_is_relayed() {
    let (fakes, router) = with_served(&["dep-a"]);
    let response = send(
        &fakes,
        authenticated(
            "POST",
            "/azure/openai/deployments/gpt-group/chat/completions",
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let relays = router.relays();
    assert_eq!(
        relays[0].endpoint,
        "openai/deployments/gpt-group/chat/completions"
    );
    assert!(!router.calls().iter().any(|call| call.starts_with("served")));
}
