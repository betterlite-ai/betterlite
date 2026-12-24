use std::sync::{PoisonError, RwLock};

use betterlite_models::decisions::Json;

use crate::pass_through_credentials::{PassthroughEndpointRouter, VertexPassThroughCredentials};
use crate::passthrough_openai_routes::tests::testing::credentials;
use crate::passthrough_vertex_live::credentials::resolve_live_credentials;

use super::support::{args, prefix_providers, record, vertex_deployment};

const DEFAULT_ENV: [(&str, &str); 2] = [
    ("DEFAULT_VERTEXAI_PROJECT", "env-project"),
    ("DEFAULT_VERTEXAI_LOCATION", "europe-west4"),
];

fn router_with_deployment() -> PassthroughEndpointRouter {
    let mut router = credentials(&DEFAULT_ENV);
    router.resolve_provider = prefix_providers();
    router.deployments = vec![vertex_deployment(
        "gemini-live-2.5-flash",
        "deployment-project",
        "us-east5",
    )];
    router
}

fn stored_default(
    router: &RwLock<PassthroughEndpointRouter>,
) -> Option<VertexPassThroughCredentials> {
    router
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .default_vertex_config
        .clone()
}

#[tokio::test]
async fn credential_order_keyed_record_with_a_project_wins() {
    let mut keyed = router_with_deployment();
    keyed.add_vertex_credentials("p", "us-central1", Some(Json::Text("keyed".to_owned())));
    let router = RwLock::new(keyed);
    let resolved = resolve_live_credentials(
        &router,
        &args(
            Some("gemini-live-2.5-flash"),
            Some("p"),
            Some("us-central1"),
        ),
    )
    .await
    .expect("the keyed lookup succeeds");
    assert!(
        resolved
            == Some(record(
                Some("p"),
                Some("us-central1"),
                Some(Json::Text("keyed".to_owned()))
            ))
    );
    assert!(stored_default(&router).is_none());
}

#[tokio::test]
async fn credential_order_router_deployments_come_before_a_projectless_record() {
    let mut projectless = router_with_deployment();
    projectless.default_vertex_config = Some(record(None, Some("asia-east1"), None));
    let router = RwLock::new(projectless);
    let resolved = resolve_live_credentials(&router, &args(None, None, None))
        .await
        .expect("the deployment lookup succeeds");
    assert!(resolved == Some(record(Some("deployment-project"), Some("us-east5"), None)));
    assert!(stored_default(&router) == Some(record(None, Some("asia-east1"), None)));
}

#[tokio::test]
async fn credential_order_projectless_record_comes_third() {
    let mut projectless = credentials(&DEFAULT_ENV);
    projectless.default_vertex_config = Some(record(None, Some("asia-east1"), None));
    let router = RwLock::new(projectless);
    let resolved = resolve_live_credentials(&router, &args(None, None, None))
        .await
        .expect("the projectless record is used");
    assert!(resolved == Some(record(None, Some("asia-east1"), None)));
    assert!(stored_default(&router) == Some(record(None, Some("asia-east1"), None)));
}

#[tokio::test]
async fn credential_order_default_config_is_set_only_as_the_last_step() {
    let router = RwLock::new(credentials(&DEFAULT_ENV));
    assert!(stored_default(&router).is_none());
    let resolved = resolve_live_credentials(&router, &args(None, Some(""), None))
        .await
        .expect("the env defaults load");
    assert!(resolved == Some(record(Some("env-project"), Some("europe-west4"), None)));
    assert!(
        stored_default(&router) == Some(record(Some("env-project"), Some("europe-west4"), None))
    );
}

#[tokio::test]
async fn credential_order_default_config_without_env_is_an_empty_record() {
    let router = RwLock::new(credentials(&[]));
    let resolved = resolve_live_credentials(&router, &args(None, None, None))
        .await
        .expect("the empty env loads");
    assert!(resolved == Some(record(None, None, None)));
    assert!(stored_default(&router) == Some(record(None, None, None)));
}

#[tokio::test]
async fn credential_order_named_model_picks_its_deployment() {
    let mut two = router_with_deployment();
    two.deployments.push(vertex_deployment(
        "gemini-2.5-pro",
        "pro-project",
        "us-central1",
    ));
    let router = RwLock::new(two);
    let resolved = resolve_live_credentials(&router, &args(Some("gemini-2.5-pro"), None, None))
        .await
        .expect("the named deployment resolves");
    assert!(resolved == Some(record(Some("pro-project"), Some("us-central1"), None)));
}
