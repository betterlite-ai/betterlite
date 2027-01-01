#![cfg(test)]

use secrecy::ExposeSecret as _;

use super::{available, router, text};
use crate::pass_through_credentials::shared::SharedEndpointRouter;

#[tokio::test]
async fn a_deployment_written_through_the_lock_answers_the_next_read() {
    let shared =
        SharedEndpointRouter::from(router(vec![], &[("OPENAI_API_KEY", "environment-key")]));
    let before = shared
        .get_credentials("openai", None)
        .await
        .unwrap()
        .expect("the environment key");
    shared.router.write().unwrap().deployments.push(available(
        "gpt",
        "openai/gpt-4o-mini",
        &[("api_key", text("deployment-key"))],
    ));
    let after = shared
        .get_credentials("openai", None)
        .await
        .unwrap()
        .expect("the deployment key");
    assert_eq!("environment-key", before.expose_secret());
    assert_eq!("deployment-key", after.expose_secret());
}

#[tokio::test]
async fn the_live_environment_answers_when_no_deployment_matches() {
    let shared = SharedEndpointRouter::from(router(vec![], &[]));
    assert!(
        shared
            .get_credentials("openai", None)
            .await
            .unwrap()
            .is_none()
    );
    shared
        .secrets
        .environment
        .lock()
        .await
        .insert("OPENAI_API_KEY".to_owned(), "written-later".to_owned());
    let api_key = shared
        .get_credentials("openai", None)
        .await
        .unwrap()
        .expect("the live key");
    assert_eq!("written-later", api_key.expose_secret());
}
