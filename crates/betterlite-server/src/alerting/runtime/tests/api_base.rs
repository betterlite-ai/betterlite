use betterlite_logging::latency_alerts::api_base::ApiBaseResolver as _;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::CatalogTables;
use indexmap::IndexMap;

use crate::alerting::runtime::api_base::RuntimeApiBase;

#[test]
fn a_custom_api_base_wins_over_the_catalog() {
    let mut params = IndexMap::new();
    params.insert(
        "api_base".to_owned(),
        Json::Text("http://custom.test/base".to_owned()),
    );
    assert_eq!(
        RuntimeApiBase {
            tables: CatalogTables::new(BundledCatalog::default().get())
        }
        .resolve("gpt-4o", &params),
        Ok(Some("http://custom.test/base".to_owned()))
    );
}

#[test]
fn a_login_free_provider_without_a_local_login_has_no_api_base() {
    assert_eq!(
        RuntimeApiBase {
            tables: CatalogTables::new(BundledCatalog::default().get())
        }
        .resolve("github_copilot/gpt-4", &IndexMap::new()),
        Ok(None)
    );
}

#[test]
fn a_vertex_claude_model_builds_the_anthropic_url() {
    let mut params = IndexMap::new();
    params.insert(
        "vertex_location".to_owned(),
        Json::Text("us-central1".to_owned()),
    );
    params.insert("vertex_project".to_owned(), Json::Text("proj".to_owned()));
    assert_eq!(
        RuntimeApiBase { tables: CatalogTables::new(BundledCatalog::default().get()) }.resolve("vertex_ai/claude-3-5-sonnet@20240620", &params),
        Ok(Some("https://us-central1-aiplatform.googleapis.com/v1/projects/proj/locations/us-central1/publishers/anthropic/models/claude-3-5-sonnet@20240620:rawPredict".to_owned()))
    );
}
