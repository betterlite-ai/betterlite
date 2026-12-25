use super::{Recorded, base_params, base_settings, first_call_with};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const HOSTED: [&str; 3] = ["AZURE_API_KEY", "VERTEXAI_PROJECT", "OPENAI_API_KEY"];

#[tokio::test]
async fn live_azure_key_comes_from_the_manager_on_every_call() {
    let fake = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(
        &fake,
        &HOSTED,
        &[("AZURE_API_BASE", "https://azure.example")],
    );
    let Recorded::Azure { api_key, .. } =
        first_call_with(base_settings(), "azure", base_params(), secrets.clone()).await
    else {
        panic!("azure takes its branch");
    };
    assert_eq!(api_key.as_deref(), Some("vault-key"));
    answer(&fake, "AZURE_API_KEY", "rotated-key");
    let Recorded::Azure {
        api_key: rotated, ..
    } = first_call_with(base_settings(), "azure", base_params(), secrets).await
    else {
        panic!("azure takes its branch");
    };
    assert_eq!(rotated.as_deref(), Some("rotated-key"));
}

#[tokio::test]
async fn live_vertex_project_comes_from_the_manager() {
    let fake = recording(&[("VERTEXAI_PROJECT", "vault-project")]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let Recorded::Vertex { vertex_project, .. } =
        first_call_with(base_settings(), "vertex_ai", base_params(), secrets).await
    else {
        panic!("vertex takes its branch");
    };
    assert_eq!(vertex_project.as_deref(), Some("vault-project"));
    assert_eq!(reads(&fake), vec!["VERTEXAI_PROJECT".to_owned()]);
}

#[tokio::test]
async fn live_openai_target_asks_the_manager_for_nothing() {
    let fake = recording(&[("OPENAI_API_KEY", "vault-openai-key")]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let entry = first_call_with(base_settings(), "openai", base_params(), secrets).await;
    assert!(matches!(entry, Recorded::OpenAi { .. }));
    assert!(reads(&fake).is_empty());
}
