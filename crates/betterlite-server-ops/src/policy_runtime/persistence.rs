use std::error::Error;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::policy_persistence::attachment_row::AttachmentTableSource;
use betterlite_db::policy_persistence::attachment_sync::sync_attachments_from_db;
use betterlite_db::policy_persistence::error::PersistenceError;
use betterlite_db::policy_persistence::policy_sync::sync_policies_from_db;
use betterlite_db::policy_persistence::postgres_tables::PostgresPolicyTables;
use betterlite_db::policy_persistence::{AttachmentStore, PolicyStore};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::row_adapter::PolicyTableSource;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use chrono::Utc;

use crate::policy_inspect_routes::{PolicySync, PolicySyncError};

// The Postgres tables borrow their client for one refresh, while the route owns the service.
pub trait PolicyStorage: Send + Sync {
    fn tables(&self) -> impl PolicyTableSource + AttachmentTableSource;
}

pub struct Database {
    pub store: Arc<PostgresStore>,
    pub availability: Arc<Availability>,
}

impl PolicyStorage for Database {
    fn tables(&self) -> impl PolicyTableSource + AttachmentTableSource {
        let client = PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: self.availability.as_ref(),
        };
        PostgresPolicyTables {
            client: Some(client),
            publish: redis_config_change_publisher(None),
        }
    }
}

pub(super) struct Persistence<Client> {
    pub(super) database: Arc<Client>,
    pub(super) policies: Arc<Mutex<PolicyRegistry>>,
    pub(super) attachments: Arc<Mutex<AttachmentRegistry>>,
}

#[async_trait]
impl<Client: PolicyStorage> PolicySync for Persistence<Client> {
    async fn sync_policies(&self) -> Result<(), PolicySyncError> {
        let store = PolicyStore {
            client: &self.database.tables(),
            registry: &self.policies,
            now: Utc::now,
        };
        sync_policies_from_db(&store)
            .await
            .map_err(PolicySyncError::from)
    }

    async fn sync_attachments(&self) -> Result<(), PolicySyncError> {
        let store = AttachmentStore {
            client: &self.database.tables(),
            registry: &self.attachments,
            now: Utc::now,
        };
        sync_attachments_from_db(&store)
            .await
            .map_err(PolicySyncError::from)
    }
}

impl<Failure: Error + Send + Sync + 'static> From<PersistenceError<Failure>> for PolicySyncError {
    fn from(source: PersistenceError<Failure>) -> Self {
        Self {
            source: Box::new(source),
        }
    }
}
