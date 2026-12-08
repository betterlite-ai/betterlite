use std::convert::Infallible;
use std::time::Duration;

use betterlite_db::database_refresh::handle::{PoolFuture, PoolTransport};
use betterlite_db::database_replica::client::{Attribute, DatabaseClient, DatabaseLifecycle};
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::{JitterSource, SystemJitter};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::access::KEY_ATTRIBUTE;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureFuture, FailureSink, InvalidateFuture, TableFailureEvent,
    TableOps, TablePorts, TableSettings, deletes::TableDeletes as _,
};
use betterlite_db::tool_spend::TokioPause;
use deadpool_postgres::Pool;
use secrecy::SecretString;

use crate::team_delete::error::TeamDeleteError;
use crate::team_delete::postgres::{KeyTableDelete, PostgresTeamDelete};

// B8397's delete_data and find_many read one table attribute, so the adapter carries the pool alone
pub(super) struct PostgresKeyDeleteClient<'store> {
    pub(super) store: &'store PostgresStore,
}

impl DatabaseLifecycle for PostgresKeyDeleteClient<'_> {
    type Error = Infallible;

    #[cfg_attr(test, mutants::skip)]
    fn is_connected(&self) -> bool {
        self.store.pool.is_some()
    }

    #[cfg_attr(test, mutants::skip)]
    fn connect(&self, _timeout: Option<Duration>) -> PoolFuture<'_, (), Infallible> {
        Box::pin(async { Ok(()) })
    }

    #[cfg_attr(test, mutants::skip)]
    fn disconnect(&self, _timeout: Option<Duration>) -> PoolFuture<'_, (), Infallible> {
        Box::pin(async { Ok(()) })
    }

    #[cfg_attr(test, mutants::skip)]
    fn recreate<'database>(
        &'database self,
        _url: &'database SecretString,
        _transport: Option<&'database PoolTransport>,
        _expected_generation: Option<u64>,
    ) -> PoolFuture<'database, bool, Infallible> {
        Box::pin(async { Ok(false) })
    }

    #[cfg_attr(test, mutants::skip)]
    fn start_refresh(&self) -> PoolFuture<'_, (), Infallible> {
        Box::pin(async { Ok(()) })
    }

    #[cfg_attr(test, mutants::skip)]
    fn stop_refresh(&self) -> PoolFuture<'_, (), Infallible> {
        Box::pin(async { Ok(()) })
    }
}

impl DatabaseClient for PostgresKeyDeleteClient<'_> {
    type Attribute = Pool;

    // VerificationTokenRepository asks for TOKEN_TABLE_ATTRIBUTE, which names this same table
    fn attribute(&self, name: &str) -> Result<Option<Attribute<Pool>>, Infallible> {
        if name == KEY_ATTRIBUTE {
            return Ok(self.store.pool.clone().map(Attribute::Model));
        }
        Ok(None)
    }

    #[cfg_attr(test, mutants::skip)]
    fn token_refresh_enabled(&self) -> bool {
        false
    }

    #[cfg_attr(test, mutants::skip)]
    fn token_label(&self) -> &'static str {
        "database token"
    }

    #[cfg_attr(test, mutants::skip)]
    fn minted_url(&self) -> Result<Option<SecretString>, Infallible> {
        Ok(None)
    }
}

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
    client: PostgresKeyDeleteClient<'store>,
    clock: SystemWriteClock,
    jitter: Box<dyn JitterSource>,
    pause: TokioPause,
    sink: SilentFailureSink,
    invalidator: NoParamInvalidation,
}

impl<'store> TokenTableOps<'store> {
    pub(super) fn new(store: &'store PostgresStore) -> Self {
        let jitter: Box<dyn JitterSource> = match SystemJitter::try_new() {
            Ok(jitter) => Box::new(jitter),
            Err(error) => {
                tracing::warn!("the key-delete retry jitter could not be seeded: {error}");
                Box::new(NoJitter)
            }
        };
        Self {
            client: PostgresKeyDeleteClient { store },
            clock: SystemWriteClock,
            jitter,
            pause: TokioPause,
            sink: SilentFailureSink,
            invalidator: NoParamInvalidation,
        }
    }

    pub(super) fn operations(&self) -> TableOps<'_, PostgresKeyDeleteClient<'store>> {
        TableOps {
            database: Some(WriterPinnedClient::Writer(&self.client)),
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
        let tables = TokenTableOps::new(self.store);
        tables.operations().delete_keys_for_teams(team_ids).await?;
        Ok(())
    }
}
