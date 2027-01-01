use std::convert::Infallible;

use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::database_replica::routing::RoutingDatabase;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::{JitterSource, SystemJitter};
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::table_ops::access::KEY_ATTRIBUTE;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureFuture, FailureSink, InvalidateFuture, TableFailureEvent,
    TableOps, TablePorts, TableSettings, deletes::TableDeletes as _,
};
use betterlite_db::tool_spend::TokioPause;

use crate::team_delete::error::TeamDeleteError;
use crate::team_delete::postgres::{KeyTableDelete, PostgresTeamDelete};

// delete_data reports through the proxy's failure handler, which this path replaces with its own error
struct SilentFailureSink;

impl FailureSink<Infallible> for SilentFailureSink {
    #[cfg_attr(test, mutants::skip)]
    fn record(&self, _event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

// delete_data invalidates no config parameter, so the port stays empty
struct NoParamInvalidation;

impl ConfigParamInvalidator for NoParamInvalidation {
    #[cfg_attr(test, mutants::skip)]
    fn invalidate_param<'call>(&'call self, _param_name: &'call str) -> InvalidateFuture<'call> {
        Box::pin(async {})
    }
}

// a generator that cannot be seeded leaves delete_data's retry pauses unjittered
struct NoJitter;

impl JitterSource for NoJitter {
    #[cfg_attr(test, mutants::skip)]
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

// B8397's delete_data ports: the system clock, jitter, tokio pause and no-op report ports
pub(super) struct TokenTableOps<'store> {
    routing: RoutingDatabase<StoreTableClient<'store>>,
    clock: SystemWriteClock,
    jitter: Box<dyn JitterSource>,
    pause: TokioPause,
    sink: SilentFailureSink,
    invalidator: NoParamInvalidation,
}

impl<'store> TokenTableOps<'store> {
    pub(super) fn new(stores: &'store RoutedStores) -> Self {
        let jitter: Box<dyn JitterSource> = match SystemJitter::try_new() {
            Ok(jitter) => Box::new(jitter),
            Err(error) => {
                tracing::warn!("the key-delete retry jitter could not be seeded: {error}");
                Box::new(NoJitter)
            }
        };
        Self {
            routing: stores.client().routing(&[KEY_ATTRIBUTE]),
            clock: SystemWriteClock,
            jitter,
            pause: TokioPause,
            sink: SilentFailureSink,
            invalidator: NoParamInvalidation,
        }
    }

    pub(super) fn operations(&self) -> TableOps<'_, StoreTableClient<'store>> {
        TableOps {
            database: Some(WriterPinnedClient::Routed(&self.routing)),
            ports: TablePorts {
                clock: &self.clock,
                jitter: self.jitter.as_ref(),
                pause: &self.pause,
                sink: &self.sink,
                invalidator: &self.invalidator,
            },
            settings: TableSettings::default(),
        }
    }
}

// team delete runs B8397's delete_data, and TokenTableOps stays private to this module, so the call lives here
impl KeyTableDelete for PostgresTeamDelete<'_> {
    async fn delete_keys_for_teams(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let tables = TokenTableOps::new(self.stores);
        tables.operations().delete_keys_for_teams(team_ids).await?;
        Ok(())
    }
}
