pub mod attachment;
mod clauses;
pub mod error;
pub mod policy;
mod sql;
mod tests;

use betterlite_policy::row_adapter::PolicyTableSource;
use betterlite_redis::config_sync::publish::PublishChange;

use crate::auxiliary_repository::repository::{PrismaClient, TableError};
use crate::policy_persistence::attachment_row::AttachmentTableSource;

use self::sql::TableStore;

pub type PostgresAttachmentTable<'db> = attachment::PostgresAttachmentTable<'db>;
pub type PostgresTableError = error::PostgresTableError;
pub type PostgresPolicyTable<'db> = policy::PostgresPolicyTable<'db>;

pub struct PostgresPolicyTables<'db> {
    store: TableStore<'db>,
}

impl<'db> PostgresPolicyTables<'db> {
    #[must_use]
    pub const fn new(
        client: Option<PrismaClient<'db>>,
        publish: PublishChange<TableError>,
    ) -> Self {
        Self {
            store: TableStore { client, publish },
        }
    }
}

impl<'db> PolicyTableSource for PostgresPolicyTables<'db> {
    type Table = PostgresPolicyTable<'db>;

    fn policy_table(&self) -> Self::Table {
        PostgresPolicyTable {
            store: self.store.clone(),
        }
    }
}

impl<'db> AttachmentTableSource for PostgresPolicyTables<'db> {
    type Table = PostgresAttachmentTable<'db>;

    fn attachment_table(&self) -> Self::Table {
        PostgresAttachmentTable {
            store: self.store.clone(),
        }
    }
}
