use betterlite_models::identity::provider_id::ProviderId;
use rstest::rstest;

use crate::passthrough_openai_routes::join_url_paths;

#[rstest]
#[case::openai_inserts_v1(
    "https://api.openai.com/",
    "/models",
    ProviderId::Openai,
    Some("https://api.openai.com/v1/models")
)]
#[case::v1_present_unchanged(
    "https://api.openai.com/",
    "/v1/models",
    ProviderId::Openai,
    Some("https://api.openai.com/v1/models")
)]
#[case::bare_v1_doubles(
    "https://api.openai.com/",
    "/v1",
    ProviderId::Openai,
    Some("https://api.openai.com/v1/v1")
)]
#[case::azure_unchanged(
    "https://api.openai.com/",
    "/models",
    ProviderId::Azure,
    Some("https://api.openai.com/models")
)]
#[case::azure_ai_unchanged(
    "https://api.openai.com/",
    "/models",
    ProviderId::AzureAi,
    Some("https://api.openai.com/models")
)]
#[case::base_path_kept(
    "http://localhost:9000/proxy",
    "/models",
    ProviderId::Openai,
    Some("http://localhost:9000/proxy/models")
)]
#[case::base_query_kept(
    "https://api.openai.com/?fallback=api.openai.com/",
    "/models",
    ProviderId::Openai,
    Some("https://api.openai.com/v1/models?fallback=api.openai.com/v1/")
)]
#[case::invalid_base("not a url", "/models", ProviderId::Openai, None)]
fn join_url(
    #[case] base: &str,
    #[case] path: &str,
    #[case] provider: ProviderId,
    #[case] expected: Option<&str>,
) {
    assert_eq!(
        join_url_paths(base, path, provider).ok().as_deref(),
        expected,
        "join_url_paths({base:?}, {path:?}, {provider:?})"
    );
}
