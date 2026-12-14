use std::sync::Arc;

use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_guardrails::guardrail_registry::callback::GuardrailCallback;
use betterlite_guardrails::guardrail_registry::handler::InMemoryGuardrailHandler;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_registry::rows::{
    GuardrailRow, GuardrailRows, guardrail_to_update, row_to_guardrail,
};
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_server_base::registry_read_through::lookup::GuardrailLookup;
use betterlite_server_base::registry_read_through::resyncs::{
    DbObjects, GuardrailSync, ObjectType,
};
use betterlite_server_base::registry_read_through::{RegistryReadThrough, Resync, ResyncError};
use tokio::sync::RwLockReadGuard;

use super::error::GuardrailPortError;

pub struct RuntimeGuardrailSync<R: GuardrailRows> {
    pub runtime: Arc<GuardrailRuntime<R>>,
}

// The callback borrow must end before a miss can acquire the handler write lock.
pub struct RuntimeGuardrailLookup<'runtime, R: GuardrailRows> {
    registry: &'runtime GuardrailRegistry<R>,
    handler: RwLockReadGuard<'runtime, InMemoryGuardrailHandler>,
}

impl<'runtime, R: GuardrailRows> RuntimeGuardrailLookup<'runtime, R> {
    pub async fn read(runtime: &'runtime GuardrailRuntime<R>) -> Self {
        Self {
            registry: runtime.registry(),
            handler: runtime.handler().read().await,
        }
    }
}

impl<R: GuardrailRows> GuardrailLookup for RuntimeGuardrailLookup<'_, R> {
    fn initialized(&self, guardrail_name: &str) -> Option<&GuardrailCallback> {
        self.registry
            .get_initialized_guardrail_callback(&self.handler, guardrail_name)
    }
}

impl From<GuardrailPortError> for ResyncError {
    fn from(error: GuardrailPortError) -> Self {
        Self::Failed {
            message: error.to_string(),
        }
    }
}

// Only the registry's active query excludes pending and rejected submissions.
fn active_row(record: Guardrail) -> Result<GuardrailRow, GuardrailPortError> {
    let (Some(created), Some(updated)) = (record.created_at, record.updated_at) else {
        return Err(GuardrailPortError::MissingMetadata);
    };
    let fields = guardrail_to_update(&record, updated)?;
    Ok(GuardrailRow {
        guardrail_id: record
            .guardrail_id
            .ok_or(GuardrailPortError::MissingMetadata)?,
        guardrail_name: fields.guardrail_name,
        litellm_params: Some(fields.litellm_params),
        guardrail_info: record.guardrail_info.map(|_| fields.guardrail_info),
        team_id: record.team_id,
        status: "active".to_owned(),
        created_at: Timestamp::Aware(created.fixed_offset()),
        updated_at: Timestamp::Aware(updated.fixed_offset()),
    })
}

impl<R: GuardrailRows> RuntimeGuardrailSync<R> {
    async fn sync_row(&self, row: &GuardrailRow) -> Result<(), GuardrailPortError> {
        let guardrail = row_to_guardrail(row)?;
        self.runtime.sync_locked(guardrail).await?;
        let lookup = RuntimeGuardrailLookup::read(&self.runtime).await;
        lookup
            .initialized(&row.guardrail_name)
            .ok_or(GuardrailPortError::MissingCallback)?;
        Ok(())
    }
}

impl<R: GuardrailRows> GuardrailSync for RuntimeGuardrailSync<R> {
    async fn find_active(&self, name: &str) -> Result<Option<GuardrailRow>, ResyncError> {
        let records = self
            .runtime
            .registry()
            .get_all_guardrails_from_db()
            .await
            .map_err(GuardrailPortError::from)?;
        records
            .into_iter()
            .find(|record| record.guardrail_name == name)
            .map(active_row)
            .transpose()
            .map_err(ResyncError::from)
    }

    async fn load_row(&self, row: GuardrailRow) -> bool {
        if let Err(error) = self.sync_row(&row).await {
            tracing::warn!(name = %row.guardrail_name, %error, "guardrail sync failed");
            return false;
        }
        true
    }
}

pub struct RuntimeResync<R: GuardrailRows, D: DbObjects> {
    sync: RuntimeGuardrailSync<R>,
    db: D,
}

impl<R: GuardrailRows, D: DbObjects> Resync for RuntimeResync<R, D> {
    async fn resync(&self, key: &str) -> Result<bool, ResyncError> {
        if !self.db.enabled(ObjectType::Guardrails) {
            return Ok(false);
        }
        let Some(row) = self.sync.find_active(key).await? else {
            return Ok(false);
        };
        // GuardrailResync would cache load_row's false on error as a missing row.
        self.sync.sync_row(&row).await?;
        Ok(true)
    }
}

#[must_use]
pub fn guardrail_read_through<R: GuardrailRows, D: DbObjects>(
    runtime: Arc<GuardrailRuntime<R>>,
    db_objects: D,
) -> RegistryReadThrough<RuntimeResync<R, D>> {
    RegistryReadThrough::new(RuntimeResync {
        sync: RuntimeGuardrailSync { runtime },
        db: db_objects,
    })
}
