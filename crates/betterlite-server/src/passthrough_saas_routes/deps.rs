use std::sync::Arc;

use betterlite_config::sections::passthrough_request_policies::Settings as PassThroughTimeoutSettings;
use betterlite_config::sections::tinyfish_route::Settings as TinyfishRouteSettings;
use betterlite_models::price_lookup::PriceLookup;
use secrecy::SecretString;

use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;

// what the three SaaS routes read: B3615's factory port, B3602's key lookup, the price table and the two sections
pub struct SaasRouteDeps {
    pub routes: Arc<dyn PassThroughRoutes>,
    pub credentials: Arc<dyn ProviderCredentials>,
    pub prices: Arc<dyn PriceLookup + Send + Sync>,
    pub fal_queue_base: Option<String>,
    pub tinyfish_route: TinyfishRouteSettings,
    pub passthrough_timeout: PassThroughTimeoutSettings,
}

// PassthroughEndpointRouter.get_credentials as the routes see it, so a test records who was asked for a key
pub trait ProviderCredentials: Send + Sync {
    fn provider_key(&self, custom_llm_provider: &str, region: Option<&str>)
    -> Option<SecretString>;
}

// The route tests fake this port, so only the wire-up to B3602's router goes uncovered here.
impl ProviderCredentials for PassthroughEndpointRouter {
    #[cfg_attr(test, mutants::skip)]
    fn provider_key(
        &self,
        custom_llm_provider: &str,
        region: Option<&str>,
    ) -> Option<SecretString> {
        PassthroughEndpointRouter::get_credentials(self, custom_llm_provider, region)
    }
}
