pub mod error;
pub mod request;
pub mod routes;

mod tests;

use std::error::Error as StdError;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::validation::PolicyValidator;
use betterlite_policy::validation::lookup::NoRouter;
use thiserror::Error;

// LiteLLM's two prisma-backed registry sync methods as one port; None in the state is its prisma_client is None
#[async_trait]
pub trait PolicySync: Send + Sync {
    async fn sync_policies(&self) -> Result<(), PolicySyncError>;

    async fn sync_attachments(&self) -> Result<(), PolicySyncError>;
}

#[derive(Debug, Error)]
#[error("{source}")]
pub struct PolicySyncError {
    #[source]
    pub source: Box<dyn StdError + Send + Sync>,
}

#[derive(Clone)]
pub struct PolicyInspectState<Guardrails, Database> {
    pub policies: Arc<Mutex<PolicyRegistry>>,
    pub attachments: Arc<Mutex<AttachmentRegistry>>,
    pub validator: PolicyValidator<Guardrails, Database, NoRouter>,
    pub sync: Option<Arc<dyn PolicySync>>,
}

impl<Guardrails, Database> PolicyInspectState<Guardrails, Database> {
    #[must_use]
    pub const fn new(
        policies: Arc<Mutex<PolicyRegistry>>,
        attachments: Arc<Mutex<AttachmentRegistry>>,
        validator: PolicyValidator<Guardrails, Database, NoRouter>,
        sync: Option<Arc<dyn PolicySync>>,
    ) -> Self {
        Self {
            policies,
            attachments,
            validator,
            sync,
        }
    }
}
