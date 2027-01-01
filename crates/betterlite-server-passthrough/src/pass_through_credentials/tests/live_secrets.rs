#![cfg(test)]

use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{available, router_with_secrets, text};
use crate::pass_through_credentials::vertex::vertex_config_from;
use crate::passthrough_openai_routes::tests::testing::{
    environment_map, environment_secrets, manager_secrets,
};

#[tokio::test]
async fn a_key_written_after_build_is_found() {
    let resolver = router_with_secrets(vec![], environment_secrets(environment_map(&[])));
    resolver
        .secrets
        .environment
        .lock()
        .await
        .insert("OPENAI_API_KEY".to_owned(), "written-later".to_owned());
    let api_key = resolver
        .get_credentials("openai", None)
        .await
        .unwrap()
        .expect("the live key");
    assert_eq!(api_key.expose_secret(), "written-later");
}

#[tokio::test]
async fn the_secret_manager_answers_a_key() {
    let (secrets, manager) = manager_secrets(
        environment_map(&[]),
        &[("ANTHROPIC_API_KEY", "manager-key")],
    );
    let resolver = router_with_secrets(vec![], secrets);
    let api_key = resolver
        .get_credentials("anthropic", None)
        .await
        .unwrap()
        .expect("the manager key");
    assert_eq!(api_key.expose_secret(), "manager-key");
    assert_eq!(manager.reads(), vec!["ANTHROPIC_API_KEY".to_owned()]);
}

#[rstest]
#[case::empty("")]
#[case::boolean("true")]
#[tokio::test]
async fn an_empty_or_boolean_value_is_no_key(#[case] value: &str) {
    let resolver = router_with_secrets(
        vec![],
        environment_secrets(environment_map(&[("OPENAI_API_KEY", value)])),
    );
    let api_key = resolver.get_credentials("openai", None).await.unwrap();
    assert!(api_key.is_none());
}

#[tokio::test]
async fn the_deployment_key_comes_first() {
    let (secrets, manager) = manager_secrets(
        environment_map(&[("OPENAI_API_KEY", "environment-key")]),
        &[("OPENAI_API_KEY", "manager-key")],
    );
    let resolver = router_with_secrets(
        vec![available(
            "gpt",
            "openai/gpt-4o-mini",
            &[("api_key", text("deployment-key"))],
        )],
        secrets,
    );
    let api_key = resolver
        .get_credentials("openai", None)
        .await
        .unwrap()
        .expect("the deployment key");
    assert_eq!(api_key.expose_secret(), "deployment-key");
    assert!(manager.reads().is_empty());
}

#[tokio::test]
async fn vertex_defaults_read_the_secret_manager() {
    let (secrets, manager) = manager_secrets(
        environment_map(&[]),
        &[
            ("DEFAULT_VERTEXAI_PROJECT", "manager-project"),
            ("DEFAULT_VERTEXAI_LOCATION", "europe-west1"),
        ],
    );
    let mut resolver = router_with_secrets(vec![], secrets);
    let environment = resolver.secrets.environment.lock().await.clone();
    let record = vertex_config_from(None, &environment, resolver.secrets.lookup.as_ref())
        .await
        .expect("the manager defaults resolve");
    resolver.set_default_vertex_config(record);
    let config = resolver
        .get_vertex_credentials(None, None)
        .expect("the default record");
    assert_eq!(config.vertex_project.as_deref(), Some("manager-project"));
    assert_eq!(config.vertex_location.as_deref(), Some("europe-west1"));
    assert_eq!(config.vertex_credentials, None);
    assert!(
        manager
            .reads()
            .iter()
            .any(|name| name == "DEFAULT_VERTEXAI_PROJECT")
    );
}
