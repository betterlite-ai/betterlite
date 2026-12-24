use std::sync::{Arc, Mutex};

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::policy_persistence::attachment_row::{AttachmentRow, AttachmentTableSource};
use betterlite_db::policy_persistence::postgres_tables::{
    PostgresPolicyTables, PostgresTableError,
};
use betterlite_db::policy_persistence::{AttachmentStore, PolicyStore};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicyRow, PolicyTable, PolicyTableSource,
};
use betterlite_redis::config_sync::publish::PublishChange;
use betterlite_server_guardrails::guardrails::admin_mutations::review_rows::{
    PostgresReviewRows, ReviewRow, ReviewRows, ReviewRowsError,
};
use chrono::{DateTime, Utc};

pub struct Database {
    pub store: Arc<PostgresStore>,
    pub availability: Availability,
    pub publish: PublishChange<TableError>,
}

impl Database {
    #[must_use]
    pub fn prisma(&self) -> PrismaClient<'_> {
        PrismaClient {
            reader: &self.store,
            writer: &self.store,
            availability: &self.availability,
        }
    }

    fn review_rows(&self) -> PostgresReviewRows<'_> {
        PostgresReviewRows {
            client: Some(self.prisma()),
            publish: Arc::clone(&self.publish),
        }
    }
}

impl ReviewRows for Database {
    async fn find_unique(&self, guardrail_id: &str) -> Result<Option<ReviewRow>, ReviewRowsError> {
        self.review_rows().find_unique(guardrail_id).await
    }

    async fn set_status(
        &self,
        guardrail_id: &str,
        status: &str,
        now: DateTime<Utc>,
    ) -> Result<(), ReviewRowsError> {
        self.review_rows()
            .set_status(guardrail_id, status, now)
            .await
    }
}

// Axum owns the handles. The persistence stores and Prisma client borrow them only during a call.
#[derive(Clone)]
pub struct PolicyPersistence {
    pub client: Arc<Database>,
    pub registry: Arc<Mutex<PolicyRegistry>>,
    pub attachments: Arc<Mutex<AttachmentRegistry>>,
}

pub struct Stores<'db> {
    pub policies: PolicyStore<'db, PolicyPersistence>,
    pub attachments: AttachmentStore<'db, PolicyPersistence>,
}

impl PolicyPersistence {
    #[must_use]
    pub fn stores(&self) -> Stores<'_> {
        let policies = PolicyStore {
            client: self,
            registry: &self.registry,
            now: Utc::now,
        };
        let attachments = AttachmentStore {
            client: self,
            registry: &self.attachments,
            now: Utc::now,
        };
        Stores {
            policies,
            attachments,
        }
    }

    fn tables(&self) -> PostgresPolicyTables<'_> {
        PostgresPolicyTables {
            client: Some(self.client.prisma()),
            publish: Arc::clone(&self.client.publish),
        }
    }
}

// The table source traits have owned associated types, while both Postgres tables borrow Prisma.
macro_rules! policy_table {
    ($source:ident, $table:ident, $row:ty) => {
        impl $source for PolicyPersistence {
            type Table = Self;

            fn $table(&self) -> Self {
                self.clone()
            }
        }

        impl PolicyTable<$row> for PolicyPersistence {
            type Failure = PostgresTableError;

            async fn create(&self, data: PolicyClause) -> Result<$row, Self::Failure> {
                self.tables().$table().create(data).await
            }

            async fn find_unique(
                &self,
                filter: PolicyClause,
            ) -> Result<Option<$row>, Self::Failure> {
                self.tables().$table().find_unique(filter).await
            }

            async fn find_many(
                &self,
                filter: Option<PolicyClause>,
                order: Option<PolicyOrder>,
            ) -> Result<Vec<$row>, Self::Failure> {
                self.tables().$table().find_many(filter, order).await
            }

            async fn update(
                &self,
                filter: PolicyClause,
                data: PolicyClause,
            ) -> Result<$row, Self::Failure> {
                self.tables().$table().update(filter, data).await
            }

            async fn update_many(
                &self,
                filter: PolicyClause,
                data: PolicyClause,
            ) -> Result<usize, Self::Failure> {
                self.tables().$table().update_many(filter, data).await
            }

            async fn delete(&self, filter: PolicyClause) -> Result<Option<$row>, Self::Failure> {
                self.tables().$table().delete(filter).await
            }

            async fn delete_many(&self, filter: PolicyClause) -> Result<usize, Self::Failure> {
                self.tables().$table().delete_many(filter).await
            }
        }
    };
}

policy_table!(PolicyTableSource, policy_table, PolicyRow);
policy_table!(AttachmentTableSource, attachment_table, AttachmentRow);
