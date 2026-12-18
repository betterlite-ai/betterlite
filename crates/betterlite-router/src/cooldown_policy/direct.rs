use std::future::Future;
use std::pin::Pin;

use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::cooldown_policy::error::CooldownPolicyError;
use crate::cooldown_policy::service::{CooldownCall, CooldownPolicyService, CooldownSource};
use crate::model_catalog_lookup::alias::AliasMap;
use crate::model_catalog_lookup::lookup::CatalogLookup;
use crate::routing_groups::index::RoutingGroupIndex;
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

// the catalog parts a direct cooldown reads, without the non-Sync provider closure, so an async caller can hold it across an await
pub struct SendLookup<'catalog> {
    catalog: &'catalog DeploymentCatalog,
    model_group_alias: &'catalog AliasMap,
    routing_groups: &'catalog RoutingGroupIndex,
}

impl<'catalog> SendLookup<'catalog> {
    #[must_use]
    pub const fn new(lookup: &CatalogLookup<'catalog>) -> Self {
        Self {
            catalog: lookup.catalog,
            model_group_alias: lookup.model_group_alias,
            routing_groups: lookup.routing_groups,
        }
    }

    // the direct cooldown resolves deployments by id and exact model group name, so it never reads the wildcard provider
    pub fn set_cooldown<'call>(
        &self,
        cooldown: &'call dyn SetCooldown,
        call: &'call CooldownCall<'_>,
    ) -> SetCooldownFuture<'call> {
        let no_provider = |_model: &str| -> Option<String> { None };
        let lookup = CatalogLookup {
            catalog: self.catalog,
            model_group_alias: self.model_group_alias,
            routing_groups: self.routing_groups,
            inferred_provider: &no_provider,
        };
        cooldown.set_cooldown_deployments(&lookup, call)
    }
}
