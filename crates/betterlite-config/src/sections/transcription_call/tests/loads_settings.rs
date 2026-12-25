use super::*;

#[test]
fn globals() {
    let settings = settings(
        "litellm_settings:\n  api_base: https://global.example\n  api_version: '2024-06-01'\n  api_key: global-key\n  openai_key: configured-openai-key\n  azure_key: configured-azure-key\n  organization: global-org\n  drop_params: true\n",
        &[],
    );
    assert_eq!(settings.api_base.as_deref(), Some("https://global.example"));
    assert_eq!(settings.api_version.as_deref(), Some("2024-06-01"));
    assert_eq!(secret(settings.api_key.as_ref()), "global-key");
    assert_eq!(
        secret(settings.openai_key.as_ref()),
        "configured-openai-key"
    );
    assert_eq!(secret(settings.azure_key.as_ref()), "configured-azure-key");
    assert_eq!(settings.organization.as_deref(), Some("global-org"));
    assert_eq!(settings.drop_params, Some(true));
}

#[test]
fn environment_references_resolve() {
    let settings = settings(
        "litellm_settings:\n  api_key: os.environ/GLOBAL_KEY\n  organization: os.environ/GLOBAL_ORG\n",
        &[
            ("GLOBAL_KEY", "resolved-key"),
            ("GLOBAL_ORG", "resolved-org"),
        ],
    );
    assert_eq!(secret(settings.api_key.as_ref()), "resolved-key");
    assert_eq!(settings.organization.as_deref(), Some("resolved-org"));
}
