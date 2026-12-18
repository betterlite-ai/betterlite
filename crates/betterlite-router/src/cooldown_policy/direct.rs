use std::future::Future;
use std::pin::Pin;

use crate::cooldown_policy::error::CooldownPolicyError;
use crate::cooldown_policy::service::{CooldownCall, CooldownPolicyService, CooldownSource};
use crate::model_catalog_lookup::lookup::CatalogLookup;
use crate::routing_state::delta::DeltaStore;

pub type SetCooldownFuture<'call> =
    Pin<Box<dyn Future<Output = Result<bool, CooldownPolicyError>> + Send + 'call>>;

// _set_cooldown_deployments for callers that count and resolve the cooldown time themselves
pub trait SetCooldown: Send + Sync {
    fn set_cooldown_deployments<'call>(
        &'call self,
        lookup: &CatalogLookup<'_>,
        call: &'call CooldownCall<'_>,
    ) -> SetCooldownFuture<'call>;
}

impl<S: DeltaStore + 'static> SetCooldown for CooldownPolicyService<S> {
    fn set_cooldown_deployments<'call>(
        &'call self,
        lookup: &CatalogLookup<'_>,
        call: &'call CooldownCall<'_>,
    ) -> SetCooldownFuture<'call> {
        Box::pin(self.cool_deployment(lookup, CooldownSource::Direct(call)))
    }
}
