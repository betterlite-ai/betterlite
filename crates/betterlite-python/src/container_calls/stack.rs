use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Debug, Formatter};

use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::model_metadata_resolution::names::NameNormalizers;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::tool_fees::scalar::code_interpreter_fee;
use betterlite_openai::containers::costs::ContainerCosts;
use rust_decimal::Decimal;

use super::error::SessionError;

pub(crate) struct CatalogCosts {
    lookup: CatalogLookup,
}

impl CatalogCosts {
    pub(crate) fn new(environment: &BTreeMap<String, String>) -> Result<Self, SessionError> {
        let bytes = (BundledCatalog::default().asset)()
            .map_err(|source| SessionError::Catalog { source })?;
        let settings = LookupSettings {
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: environment.clone(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
            normalizers: NameNormalizers {
                bedrock_base_model: get_bedrock_base_model,
                bedrock_routing_prefix: strip_bedrock_routing_prefix,
                mantle_region_split: split_region_prefix,
            },
        };
        let lookup = CatalogLookup::new(&bytes, BundledCatalog::default().get(), settings)
            .map_err(|source| SessionError::Lookup { source })?;
        Ok(Self { lookup })
    }
}

impl ContainerCosts for CatalogCosts {
    fn code_interpreter_cost(&self, sessions: u32, provider: &str) -> Decimal {
        let count = i64::from(sessions);
        code_interpreter_fee(Some(count), Some(provider), None, &self.lookup)
            .unwrap_or(Decimal::ZERO)
    }
}

impl Debug for CatalogCosts {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatalogCosts").finish_non_exhaustive()
    }
}
