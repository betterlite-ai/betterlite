use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;

use crate::catalog_updates::admission::admit_provider;
use crate::deployment_identity::error::InvalidDeployment;
use crate::deployment_identity::spec::DeploymentSpec;

#[derive(Default)]
struct Fixture {
    catalog: ModelCatalog,
    known: BTreeSet<String>,
    custom: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    declared: JsonObject,
}

impl Fixture {
    fn admit(&self, model: &str) -> Result<(), InvalidDeployment> {
        let context = ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.known,
            custom_providers: &self.custom,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let mut litellm_params =
            JsonObject::from_iter([("model".to_owned(), Json::Text(model.to_owned()))]);
        litellm_params.extend(self.declared.clone());
        let spec = DeploymentSpec {
            model_name: "g".to_owned(),
            litellm_params,
            model_info: JsonObject::new(),
            extra: JsonObject::new(),
        };
        admit_provider(&spec, &context)
    }
}

fn declared(entries: [(&str, &str); 1]) -> JsonObject {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), Json::Text(value.to_owned())))
        .collect()
}

fn rejected(error: InvalidDeployment) -> String {
    match error {
        InvalidDeployment::Rejected { message } => message,
        other => panic!("expected a rejected deployment, got {other:?}"),
    }
}

#[test]
fn known_provider_passes() {
    Fixture::default().admit("openai/gpt-4o").unwrap();
}

#[test]
fn unresolvable_provider_is_provider_unresolved() {
    let error = Fixture::default()
        .admit("no-such-provider/mystery")
        .unwrap_err();
    let message = match error {
        InvalidDeployment::ProviderUnresolved { message } => message,
        other => panic!("expected a provider unresolved error, got {other:?}"),
    };
    assert_eq!(
        message,
        "litellm.BadRequestError: LLM Provider NOT provided. Pass in the LLM provider you are trying to call. You passed model=no-such-provider/mystery"
    );
}

#[test]
fn unsupported_provider_names_it() {
    let fixture = Fixture {
        catalog: ModelCatalog::default(),
        known: BTreeSet::new(),
        custom: BTreeSet::new(),
        environment: BTreeMap::new(),
        declared: declared([("custom_llm_provider", "mystery-provider")]),
    };
    assert_eq!(
        rejected(fixture.admit("mystery").unwrap_err()),
        "Unsupported provider - mystery-provider"
    );
}

#[test]
fn a_json_registered_provider_passes() {
    let fixture = Fixture {
        catalog: ModelCatalog::default(),
        known: BTreeSet::new(),
        custom: BTreeSet::new(),
        environment: BTreeMap::new(),
        declared: declared([("custom_llm_provider", "veniceai")]),
    };
    fixture.admit("mystery").unwrap();
}

#[test]
fn a_custom_provider_passes() {
    let fixture = Fixture {
        catalog: ModelCatalog::default(),
        known: BTreeSet::new(),
        custom: BTreeSet::from(["my-provider".to_owned()]),
        environment: BTreeMap::new(),
        declared: JsonObject::new(),
    };
    fixture.admit("my-provider/model").unwrap();
}

#[test]
fn an_anyscale_api_base_is_unsupported() {
    let fixture = Fixture {
        catalog: ModelCatalog::default(),
        known: BTreeSet::new(),
        custom: BTreeSet::new(),
        environment: BTreeMap::new(),
        declared: declared([("api_base", "https://api.endpoints.anyscale.com/v1")]),
    };
    assert_eq!(
        rejected(fixture.admit("mystery-model").unwrap_err()),
        "Unsupported provider - anyscale"
    );
}

#[test]
fn prompt_management_prefix_skips() {
    let fixture = Fixture::default();
    fixture.admit("langfuse/support-prompt").unwrap();
    let error = fixture.admit("langfuse").unwrap_err();
    assert!(matches!(
        error,
        InvalidDeployment::ProviderUnresolved { .. }
    ));
}
