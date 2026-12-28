use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use deadpool_postgres::Client;

use crate::auxiliary_repository::repository::PrismaClient;
use crate::database_replica::availability::Availability;
use crate::database_replica::routing::RoutingDatabase;
use crate::postgres_store::errors::DbError;
use crate::postgres_store::session::PostgresStore;
use crate::postgres_store::table_client::StoreTableClient;

// prisma_client.db over the startup pools: without a replica the reader is the writer's Arc, so no site branches on one
#[derive(Clone)]
pub struct RoutedStores {
    pub writer: Arc<PostgresStore>,
    pub reader: Arc<PostgresStore>,
    pub availability: Arc<Availability>,
}

impl RoutedStores {
    // only a server built without the startup database has no shared flags to join
    #[must_use]
    pub fn writer_only(writer: Arc<PostgresStore>) -> Self {
        Self {
            reader: Arc::clone(&writer),
            writer,
            availability: Arc::new(Availability::default()),
        }
    }

    #[must_use]
    pub fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: &self.writer,
            reader: &self.reader,
            availability: &self.availability,
        }
    }

    // LiteLLM's read_db: the reader until a probe marks it unavailable
    #[must_use]
    pub fn read_target(&self) -> &PostgresStore {
        if self.availability.reader_unavailable.load(Ordering::SeqCst) {
            &self.writer
        } else {
            &self.reader
        }
    }

    // a daily activity read takes both sides; a read target on the writer pool reads the writer session, so one pool never lends two
    pub async fn sessions(&self) -> Result<(Client, Option<Client>), DbError> {
        let writer = self.writer.session().await?;
        let target = self.read_target();
        if ptr::addr_eq(target, self.writer.as_ref()) {
            return Ok((writer, None));
        }
        let reader = target.session().await?;
        Ok((writer, Some(reader)))
    }
}

impl<'db> PrismaClient<'db> {
    // RoutingDatabase owns its flags, so each call copies the shared ones and the value never outlives the call
    #[must_use]
    pub fn routing(
        &self,
        attributes: &'static [&'static str],
    ) -> RoutingDatabase<StoreTableClient<'db>> {
        let shared = self.availability;
        RoutingDatabase {
            writer: StoreTableClient {
                store: self.writer,
                attributes,
            },
            reader: StoreTableClient {
                store: self.reader,
                attributes,
            },
            availability: Availability {
                reader_unavailable: AtomicBool::new(
                    shared.reader_unavailable.load(Ordering::SeqCst),
                ),
                writer_unavailable: AtomicBool::new(
                    shared.writer_unavailable.load(Ordering::SeqCst),
                ),
            },
            reader_url: None,
        }
    }
}
