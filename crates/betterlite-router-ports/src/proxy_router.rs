use std::sync::{LockResult, Mutex, MutexGuard, PoisonError};

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::model_registration::ModelRegistry;
use betterlite_models::provider_model_sets::ProviderModelSets;
use scopeguard::{ScopeGuard, guard};

use self::follow::validate_history;

pub mod construction;
pub mod deployment_info;
pub mod error;
pub mod indexes;
pub mod model_info;
pub mod parameters;
pub mod parts;
pub mod pre_call_inputs;
pub mod router;

mod build;
mod follow;

pub struct RouterRegistry {
    held: Mutex<ModelRegistry>,
}

pub type RegistrationGuard<'a> =
    ScopeGuard<MutexGuard<'a, ModelRegistry>, fn(MutexGuard<'a, ModelRegistry>)>;

impl From<ModelRegistry> for RouterRegistry {
    fn from(registry: ModelRegistry) -> Self {
        Self {
            held: Mutex::new(registry),
        }
    }
}

impl RouterRegistry {
    // Writers finish pruning before unlocking, including SDK and database edits that borrow the registry for pricing.
    pub fn lock(&self) -> LockResult<RegistrationGuard<'_>> {
        match self.held.lock() {
            Ok(held) => Ok(guard(held, finish_registration)),
            Err(error) => Err(PoisonError::new(guard(
                error.into_inner(),
                finish_registration,
            ))),
        }
    }
}

fn finish_registration(mut registry: MutexGuard<'_, ModelRegistry>) {
    if let Some(retained) = active_memberships(&registry) {
        registry.provider_sets = retained;
    }
}

fn active_memberships(registry: &ModelRegistry) -> Option<ProviderModelSets> {
    let Err(error) = validate_history(&registry.provider_sets) else {
        return None;
    };
    tracing::warn!(%error, "pruning inactive provider memberships after registration");
    let mut retained = ProviderModelSets::default();
    for (provider, names) in &registry.provider_sets.sets {
        let active = names
            .iter()
            .filter(|name| registry.model_cost.contains_key(*name));
        retained
            .sets
            .entry(*provider)
            .or_default()
            .extend(active.cloned());
    }
    retained.add_known_models(&ModelCatalog::default());
    Some(retained)
}

mod tests;
