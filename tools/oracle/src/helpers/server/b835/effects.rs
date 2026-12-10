use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_server_management::model_block::reload::WriteReload;
use betterlite_server_management::model_patch::ports::{
    PatchAudit, PatchAuditEntry, RenameRequest, RenameSync, RenameSyncError,
};
use betterlite_server_management::model_reload::cache::ReconcileOutcome;

use super::ReloadKind;
use super::rows::MODEL_ID;

#[derive(Default)]
pub(super) struct FakeRename {
    calls: Mutex<Vec<(String, String, String)>>,
}

impl FakeRename {
    pub(super) fn calls(&self) -> Vec<(String, String, String)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl RenameSync for FakeRename {
    async fn renamed(&self, request: &RenameRequest<'_>) -> Result<(), RenameSyncError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((
                request.model_id.to_owned(),
                request.old_name.to_owned(),
                request.new_name.to_owned(),
            ));
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct FakeAudit {
    entries: Mutex<Vec<PatchAuditEntry>>,
}

impl FakeAudit {
    pub(super) fn entry(&self) -> Option<PatchAuditEntry> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .map(|entry| PatchAuditEntry {
                model_id: entry.model_id.clone(),
                before_value: entry.before_value.clone(),
                after_value: entry.after_value.clone(),
                litellm_changed_by: entry.litellm_changed_by.clone(),
            })
    }
}

impl PatchAudit for FakeAudit {
    fn schedule(&self, entry: PatchAuditEntry) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }
}

pub(super) struct FakeReload {
    outcome: ReconcileOutcome,
    calls: u32,
}

impl FakeReload {
    pub(super) fn new(kind: ReloadKind) -> Self {
        let still_desired: BTreeSet<String> = BTreeSet::from([MODEL_ID.to_owned()]);
        let live_after = match kind {
            ReloadKind::Live => still_desired.clone(),
            ReloadKind::Missing => BTreeSet::new(),
        };
        Self {
            outcome: ReconcileOutcome {
                still_desired: Some(still_desired),
                live_after: Some(live_after),
            },
            calls: 0,
        }
    }

    pub(super) const fn calls(&self) -> u32 {
        self.calls
    }
}

#[async_trait]
impl WriteReload for FakeReload {
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        self.calls = self.calls.saturating_add(1);
        self.outcome.clone()
    }
}
