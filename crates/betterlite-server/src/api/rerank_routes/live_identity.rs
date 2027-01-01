use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use betterlite_core::api::rerank_provider_plan::plan::{IdentityError, RerankIdentity};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_models::source::CatalogStore;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use tokio::runtime::Handle;
use tokio::task::JoinSet;

use crate::app::inference::default_keys::managed_environment::ManagedEnvironment;

// get_llm_provider reads every provider default through get_secret, so both rerank passes ask the live reader
#[derive(Clone)]
pub(super) struct LiveIdentity {
    // each rerank resolves its provider over the map this store holds when the call starts
    pub(super) model_cost: Arc<CatalogStore>,
    pub(super) known_model_names: Arc<BTreeSet<String>>,
    pub(super) custom_providers: Arc<BTreeSet<String>>,
    pub(super) registry: JSONProviderRegistry,
    pub(super) globals: GlobalCredentials,
    pub(super) secrets: LiveSecrets,
}

impl RerankIdentity for LiveIdentity {
    async fn resolve(
        &self,
        request: &ResolutionRequest<'_>,
    ) -> Result<ResolvedModel, IdentityError> {
        let model = request.model.to_owned();
        let custom_llm_provider = request.custom_llm_provider.map(str::to_owned);
        let api_base = request.api_base.map(str::to_owned);
        let api_key = request.api_key.cloned();
        let environment = ManagedEnvironment {
            secrets: self.secrets.clone(),
            runtime: Handle::current(),
            withheld: None,
            asked: AtomicBool::new(false),
        };
        let identity = self.clone();
        let mut jobs = JoinSet::new();
        // ManagedEnvironment blocks on the runtime, which panics on a worker thread
        jobs.spawn_blocking(move || {
            let owned = ResolutionRequest {
                model: &model,
                custom_llm_provider: custom_llm_provider.as_deref(),
                api_base: api_base.as_deref(),
                api_key: api_key.as_ref(),
            };
            resolve_blocking(identity, &owned, &environment)
        });
        match jobs.join_next().await {
            Some(Ok(resolved)) => resolved.map_err(IdentityError::from),
            Some(Err(source)) => Err(IdentityError::Interrupted { source }),
            None => Err(IdentityError::Unstarted),
        }
    }
}

fn resolve_blocking(
    identity: LiveIdentity,
    request: &ResolutionRequest<'_>,
    environment: &ManagedEnvironment,
) -> Result<ResolvedModel, ResolutionError> {
    let snapshot = identity.model_cost.load();
    let context = ResolutionContext {
        catalog: snapshot.catalog.as_ref(),
        known_model_names: identity.known_model_names.as_ref(),
        custom_providers: identity.custom_providers.as_ref(),
        environment,
        registry: identity.registry,
        policies: ProviderPolicies::default(),
        globals: identity.globals,
    };
    resolve(request, &context)
}
