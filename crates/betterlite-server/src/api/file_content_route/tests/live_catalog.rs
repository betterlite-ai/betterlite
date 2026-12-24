use betterlite_core::api::file_credentials::catalog::CredentialCatalog as _;
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_models::decisions::Json;
use secrecy::ExposeSecret as _;

use crate::api::file_content_route::ports::CatalogSlot as _;
use crate::proxy_router::tests::{load_config, model_id_of, router_from_config};
use crate::routes::file_content::state;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

// The router startup installs over the fixture config, which the state's empty config never lists; answers its openai deployment's id.
fn install_fixture_router(server: &ServerState) -> String {
    let router = router_from_config(&load_config(), false);
    let id = model_id_of(&router, "openai/gpt-4o");
    assert!(server.shared.router.install(router));
    id
}

// The content state is built before startup installs the router, and the next read sees the installed one.
#[test]
fn live_catalog_serves_a_router_installed_after_the_state() {
    let server = state_for(&empty_config());
    let content = state(&server);
    assert!(content.catalog.current().is_none());
    let id = install_fixture_router(&server);
    let catalog = content.catalog.current().expect("the installed router");
    let wanted = Json::Text(id);
    let deployments = catalog.deployments().unwrap();
    assert!(
        deployments
            .iter()
            .any(|row| row.model_name == "chat" && row.model_info.get("id") == Some(&wanted))
    );
}

// A deployment only the installed router holds answers its connection fields without the key, and the key only as the provider secret.
#[test]
fn live_catalog_answers_a_router_only_deployment() {
    let server = state_for(&empty_config());
    let content = state(&server);
    let id = install_fixture_router(&server);
    let catalog = content.catalog.current().expect("the installed router");
    let credentials = catalog
        .credentials_with_provider(&id, None)
        .unwrap()
        .expect("the fixture deployment");
    assert_eq!(
        credentials.get("model"),
        Some(&Json::Text(String::from("openai/gpt-4o")))
    );
    assert_eq!(credentials.get("api_key"), None);
    assert_eq!(
        catalog
            .provider_secret(&id, None)
            .map(|secret| secret.expose_secret().to_owned()),
        Some(String::from("sk-test"))
    );
}

// LiteLLM's llm_router is None until a router loads, and the route reads that as no catalog.
#[test]
fn live_catalog_reads_an_empty_handle_as_no_catalog() {
    let server = state_for(&empty_config());
    let content = state(&server);
    assert!(content.catalog.current().is_none());
    assert!(server.shared.router.get().is_none());
}
