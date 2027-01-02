use std::sync::{Arc, Mutex, PoisonError};

use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::strategy_registration::declarations::Declarations;
use futures_util::FutureExt as _;

use super::{Edit, EditSecrets};
use crate::routing::strategy_registration::{
    LiveStrategies,
    adaptive::prepare,
    catalog::{CatalogError, strategy_model},
    catalog_work,
    participation::participates,
};

// Each edit has its own admission so the deferred pass sees the same resolved declarations.
#[derive(Default)]
pub struct Admission {
    staged: Mutex<Option<Declarations>>,
    pub(super) secrets: EditSecrets,
}

impl Admission {
    pub async fn prefetch(
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<Self, CatalogError> {
        let Some(edit) = Edit::plan(published, spec) else {
            return Ok(Self::default());
        };
        let connections = catalog_work(&live.tasks, move || edit.prepare()).await??;
        Ok(connections.resolve(live).await)
    }

    // The synchronous port can only use secrets that are immediately available.
    pub fn immediate(
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<Option<Self>, CatalogError> {
        match Edit::plan(published, spec) {
            Some(edit) => Ok(edit.prepare()?.resolve(live).now_or_never()),
            None => Ok(Some(Self::default())),
        }
    }

    pub fn admit(
        &self,
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<(), CatalogError> {
        if strategy_model(spec).is_none() {
            return Ok(());
        }
        // CatalogUpdater removes only the indexed predecessor and appends the candidate, even on restore.
        let replaced = spec.id().and_then(|id| published.id_index.get(id));
        let indexed = published.models.iter().enumerate();
        let rows = indexed
            .filter(|(index, _)| Some(index) != replaced)
            .chain([(replaced.copied().unwrap_or(published.models.len()), spec)]);
        let current = live.registration.published.load_full();
        let active = participates(published, spec, replaced).then_some(&current.adaptive);
        let mut declared = prepare(rows, active)?.checked()?;
        let Some(candidate) = declared.markers.last_mut() else {
            return Ok(());
        };
        let previous = replaced.and_then(|index| published.models.get(*index));
        self.secrets
            .apply(&mut candidate.marker, previous == Some(spec))?;
        drop(live.registration.upsert(None, candidate, &declared.facts)?);
        *self.staged.lock().unwrap_or_else(PoisonError::into_inner) = active.and(Some(declared));
        Ok(())
    }

    pub fn finalize(
        &self,
        live: &Arc<LiveStrategies>,
        catalog: &DeploymentCatalog,
    ) -> Result<(), CatalogError> {
        let mut slot = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        let staged = slot.take();
        drop(slot);
        let before = live.registration.published.load_full();
        let declared = match staged {
            Some(prepared) => prepared,
            // An ordinary deployment replacing an adaptive one also triggers this pass.
            None => prepare((0_usize..).zip(&catalog.models), Some(&before.adaptive))?.checked()?,
        };
        live.registration
            .finalize_adaptive(&declared.markers, &declared.facts)?;
        let after = live.registration.published.load_full();
        if after.adaptive.entries.values().flatten().count()
            > before.adaptive.entries.values().flatten().count()
        {
            live.schedule_load();
        }
        Ok(())
    }
}
