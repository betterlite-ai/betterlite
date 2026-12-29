use std::sync::Arc;

use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::wildcard::{DeploymentLookup, WildcardError};
use betterlite_models::available_models::parameters::LiteLlmParams;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::params::litellm_params;
use betterlite_router::routing_baselines::digest::canonical_sha256;
use betterlite_router_ports::proxy_router::indexes::RouterIndexes;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use secrecy::SecretString;

use crate::proxy_router::handle::RouterHandle;

// ModelParameters exposes individual text fields only, so carry the full row identity through expansion on the private listing copy.
const ROW_FINGERPRINT: &str = "_betterlite_listing_fingerprint";

// Group info lists internal names, while /models lists the names visible to callers.
pub(crate) enum CatalogView {
    Models,
    Groups,
}

pub(crate) struct RouterListing {
    pub(crate) view: CatalogView,
    pub(crate) router: Arc<ProxyRouter>,
    pub(crate) indexes: Arc<RouterIndexes>,
    pub(crate) snapshot: Arc<DeploymentCatalog>,
}

impl RouterListing {
    pub(crate) fn current(handle: &RouterHandle) -> Option<Self> {
        let router = handle.get()?;
        let snapshot = router.catalog_snapshot();
        Some(Self {
            indexes: router.indexes_snapshot(),
            router,
            snapshot,
            view: CatalogView::Models,
        })
    }

    pub(crate) fn groups(router: &Arc<ProxyRouter>) -> Self {
        let snapshot = router.catalog_snapshot();
        Self {
            indexes: router.indexes_snapshot(),
            router: Arc::clone(router),
            snapshot,
            view: CatalogView::Groups,
        }
    }
}

impl DeploymentLookup for RouterListing {
    fn model_rows(
        &self,
        model: &str,
        team_id: Option<&str>,
    ) -> Result<Vec<ModelParameters>, WildcardError> {
        let queries = self.router.catalog_queries(&self.snapshot, &self.indexes);
        let specs = queries
            .lookup
            .get_model_list(Some(model), team_id)
            .map_err(|_error| WildcardError::Lookup)?;
        let mut rows = Vec::with_capacity(specs.len());
        for spec in specs {
            // Router storage omits nulls. Reconstruct LiteLLM_Params so missing flags regain their defaults.
            let mut fields =
                litellm_params(&spec.litellm_params).map_err(|_error| WildcardError::Lookup)?;
            // The hydrated API key contributes its own digest at the provider boundary.
            let identity = fields
                .iter()
                .filter(|(name, _)| name.as_str() != "api_key")
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            let fingerprint = canonical_sha256(&Json::Object(identity));
            fields.insert(ROW_FINGERPRINT.to_owned(), Json::Text(fingerprint));
            rows.push(ModelParameters::parse(&fields)?);
        }
        Ok(rows)
    }
}

pub(super) fn available_parameters(parameters: &ModelParameters) -> LiteLlmParams {
    LiteLlmParams {
        // Enumeration uses this field only for cache identity. The deployment's real model already chose the provider.
        model: parameters
            .text(ROW_FINGERPRINT)
            .unwrap_or_else(|| parameters.model())
            .to_owned(),
        api_key: parameters.text("api_key").map(SecretString::from),
        api_base: parameters.text("api_base").map(str::to_owned),
        api_version: parameters.text("api_version").map(str::to_owned),
        custom_llm_provider: parameters
            .text("custom_llm_provider")
            .and_then(|provider| provider.parse().ok()),
    }
}
