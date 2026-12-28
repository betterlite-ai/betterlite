#![cfg(test)]

use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::vertex_completion_dispatch::Resolution;
use betterlite_models::decisions::Json;
use secrecy::SecretString;

use crate::vertex_dispatch::runtime::resolve;

use super::call;
use super::execution::unread_secrets;

const SERVICE_ACCOUNT: &str = r#"{"type": "service_account", "project_id": "oracle-project", "private_key": "oracle-key", "client_email": "oracle@oracle-project.iam.gserviceaccount.com", "universe_domain": "oracle.example"}"#;

fn text(value: &str) -> Json {
    Json::Text(String::from(value))
}

// both pinned aliases reach the merged options: the primary resolves, and the short-circuited pop leaves the second behind
#[tokio::test]
async fn both_pinned_aliases_reach_the_merged_options() {
    let mut request = call();
    request.credentials = Some(SecretString::from(String::from(SERVICE_ACCOUNT)));
    request.project_secondary = Some(("vertex_ai_project", String::from("second-project")));
    request.location_secondary = Some(("vertex_ai_location", String::from("europe-west1")));
    request.credentials_secondary = Some((
        "vertex_ai_credentials",
        SecretString::from(String::from(SERVICE_ACCOUNT)),
    ));
    let resolution = resolve(
        &unread_secrets(),
        &request,
        &VertexDispatchSettings::default(),
    )
    .await
    .expect("the call resolves");
    assert_the_primary_values(&resolution);
    assert_the_secondary_options(&resolution);
}

fn assert_the_primary_values(resolution: &Resolution) {
    assert_eq!(resolution.project.as_deref(), Some("oracle-project"));
    assert_eq!(resolution.location.as_deref(), Some("us-central1"));
    assert!(resolution.credentials.is_some());
    assert_eq!(
        resolution.litellm_params.get("vertex_project"),
        Some(&text("oracle-project"))
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_ai_project"),
        Some(&text("second-project"))
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_ai_location"),
        Some(&text("europe-west1"))
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_ai_credentials"),
        Some(&text(SERVICE_ACCOUNT))
    );
}

fn assert_the_secondary_options(resolution: &Resolution) {
    assert_eq!(
        resolution.optional_params.get("vertex_ai_project"),
        Some(&text("second-project"))
    );
    assert_eq!(resolution.optional_params.get("vertex_project"), None);
    assert_eq!(
        resolution.optional_params.get("vertex_ai_location"),
        Some(&text("europe-west1"))
    );
    assert_eq!(resolution.optional_params.get("vertex_location"), None);
    assert_eq!(
        resolution.optional_params.get("vertex_ai_credentials"),
        Some(&text(SERVICE_ACCOUNT))
    );
    assert_eq!(resolution.optional_params.get("vertex_credentials"), None);
}

// a deployment that wrote only the second name resolves under it and leaves no option behind
#[tokio::test]
async fn a_secondary_alias_resolves_when_the_primary_is_absent() {
    let mut request = call();
    request.project = Some(String::from("second-project"));
    request.project_alias = Some("vertex_ai_project");
    request.credentials = None;
    let resolution = resolve(
        &unread_secrets(),
        &request,
        &VertexDispatchSettings::default(),
    )
    .await
    .expect("the call resolves");
    assert_eq!(resolution.project.as_deref(), Some("second-project"));
    assert_eq!(resolution.optional_params.get("vertex_ai_project"), None);
}
