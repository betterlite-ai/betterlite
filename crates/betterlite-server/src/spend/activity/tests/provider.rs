use betterlite_models::decisions::Json;
use betterlite_provider::identity::spend_proxy::ProxySelection;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::model_catalog_lookup::error::LookupError;
use rstest::rstest;

use crate::spend::activity::deployments::{DeploymentProviders as _, LiveDeployments};

use super::support::{deployment_spec, live, provider_resolution, text};

#[test]
fn a_deployments_model_prefix_names_its_provider() {
    let deployments = live(
        ProxySelection::default(),
        vec![deployment_spec("m1", &[("model", text("openai/gpt-4o"))])],
    );
    assert_eq!(
        deployments.provider_for("m1").unwrap().as_deref(),
        Some("openai")
    );
}

#[test]
fn an_api_base_names_the_provider_of_a_bare_unknown_model() {
    let deployments = live(
        ProxySelection::default(),
        vec![deployment_spec(
            "m1",
            &[
                ("model", text("not-a-known-model")),
                ("api_base", text("https://api.groq.com/openai/v1")),
            ],
        )],
    );
    assert_eq!(
        deployments.provider_for("m1").unwrap().as_deref(),
        Some("groq")
    );
}

#[test]
fn an_api_base_names_its_endpoint_before_a_known_model_name() {
    let deployments = live(
        ProxySelection::default(),
        vec![deployment_spec(
            "m1",
            &[
                ("model", text("gpt-4o")),
                ("api_base", text("https://api.together.xyz/v1")),
            ],
        )],
    );
    assert_eq!(
        deployments.provider_for("m1").unwrap().as_deref(),
        Some("together_ai")
    );
}

#[test]
fn a_declared_custom_provider_is_resolved_through_the_resolution() {
    let deployments = live(
        ProxySelection::default(),
        vec![deployment_spec(
            "m1",
            &[
                ("model", text("unregistered-name")),
                ("custom_llm_provider", text("anthropic")),
            ],
        )],
    );
    assert_eq!(
        deployments.provider_for("m1").unwrap().as_deref(),
        Some("anthropic")
    );
}

#[test]
fn a_declared_authenticating_provider_is_used_directly() {
    let deployments = live(
        ProxySelection::default(),
        vec![deployment_spec(
            "m1",
            &[
                ("model", text("unregistered-name")),
                ("custom_llm_provider", text("chatgpt")),
            ],
        )],
    );
    assert_eq!(
        deployments.provider_for("m1").unwrap().as_deref(),
        Some("chatgpt")
    );
}

#[rstest]
#[case::environment(ProxySelection { environment: true, global: false }, false)]
#[case::global(ProxySelection { environment: false, global: true }, false)]
#[case::deployment(ProxySelection::default(), true)]
fn every_proxy_switch_names_litellm_proxy(#[case] selection: ProxySelection, #[case] flag: bool) {
    let deployments = live(
        selection,
        vec![deployment_spec(
            "m1",
            &[
                ("model", text("openai/gpt-4o")),
                ("use_litellm_proxy", Json::Bool(flag)),
            ],
        )],
    );
    assert_eq!(
        deployments.provider_for("m1").unwrap().as_deref(),
        Some("litellm_proxy")
    );
}

#[test]
fn a_missing_or_unresolvable_deployment_has_no_provider() {
    let deployments = live(
        ProxySelection::default(),
        vec![
            deployment_spec("m1", &[("model", text("totally-unknown-provider/xyz"))]),
            deployment_spec("m2", &[("model", Json::Null)]),
        ],
    );
    assert_eq!(deployments.provider_for("gone").unwrap(), None);
    assert_eq!(deployments.provider_for("m1").unwrap(), None);
    assert_eq!(deployments.provider_for("m2").unwrap(), None);
}

#[test]
fn a_catalog_index_past_its_rows_is_a_lookup_error() {
    let mut catalog = DeploymentCatalog::default();
    catalog.id_index.insert(String::from("lost"), 99);
    let deployments = LiveDeployments {
        catalog: CatalogHandle::from_pointee(catalog),
        resolution: provider_resolution(),
        selection: ProxySelection::default(),
    };
    assert!(matches!(
        deployments.provider_for("lost"),
        Err(LookupError::InvalidRow { index: 99 })
    ));
}
