pub mod attachment;
mod clauses;
pub mod error;
pub mod policy;
mod sql;
mod tests;

use std::sync::Arc;

use betterlite_policy::row_adapter::PolicyTableSource;
use betterlite_redis::config_sync::publish::PublishChange;

use crate::auxiliary_repository::repository::{PrismaClient, TableError};
use crate::policy_persistence::attachment_row::AttachmentTableSource;

use self::sql::TableStore;

pub type PostgresAttachmentTable<'db> = attachment::PostgresAttachmentTable<'db>;
pub type PostgresTableError = error::PostgresTableError;
pub type PostgresPolicyTable<'db> = policy::PostgresPolicyTable<'db>;

pub struct PostgresPolicyTables<'db> {
    pub client: Option<PrismaClient<'db>>,
    pub publish: PublishChange<TableError>,
}

impl<'db> PolicyTableSource for PostgresPolicyTables<'db> {
    type Table = PostgresPolicyTable<'db>;

    fn policy_table(&self) -> Self::Table {
        let Self { client, publish } = self;
        let store = TableStore {
            client: *client,
            publish: Arc::clone(publish),
        };
        PostgresPolicyTable { store }
    }
}

impl<'db> AttachmentTableSource for PostgresPolicyTables<'db> {
    type Table = PostgresAttachmentTable<'db>;

    fn attachment_table(&self) -> Self::Table {
        PostgresAttachmentTable {
            store: TableStore {
                client: self.client,
                publish: Arc::clone(&self.publish),
            },
        }
    }
}
