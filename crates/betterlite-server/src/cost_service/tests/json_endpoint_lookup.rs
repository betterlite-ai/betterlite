use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::{ProviderIdentity, ResolutionRequest, resolve};
use betterlite_models::source::CatalogStore;
use jiff::tz::TimeZoneDatabase;

use super::transport;
use crate::state::cost_service::{CostInputs, build_cost_service};

const CORTECS: &str = "https://api.cortecs.ai/v1";

// The shared cost lookup resolves an unprefixed model on a JSON provider's base the way get_llm_provider does.
#[test]
fn json_endpoint_the_cortecs_base_names_cortecs() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .expect("an empty config loads");
    let environment = BTreeMap::new();
    let model_cost = Arc::new(CatalogStore::bundled());
    let http = transport();
    let inputs = CostInputs {
        environment: &environment,
        model_cost: &model_cost,
        http: &http,
        overrides: &Arc::default(),
    };
    let service = build_cost_service(&config, inputs, TimeZoneDatabase::from_env())
        .expect("the bundled catalog builds the cost service");
    let request = ResolutionRequest {
        model: "some-model",
        custom_llm_provider: None,
        api_base: Some(CORTECS),
        api_key: None,
    };
    let resolved = resolve(
        &request,
        &service.lookup.resolution(&service.lookup.model_cost.load()),
    )
    .expect("the cortecs endpoint names its provider");
    assert_eq!(
        resolved.provider,
        ProviderIdentity::Known(ProviderId::Cortecs)
    );
    assert_eq!(resolved.api_base.as_deref(), Some(CORTECS));
}
