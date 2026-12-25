use std::convert::Infallible;
use std::time::Duration;

use deadpool_postgres::Pool;
use secrecy::SecretString;

use crate::database_refresh::handle::{PoolFuture, PoolTransport};
use crate::database_replica::client::{Attribute, DatabaseClient, DatabaseLifecycle};

use super::session::PostgresStore;

// the repositories only read through attribute(), so the lifecycle steps never run
pub struct StoreTableClient<'store> {
    pub store: &'store PostgresStore,
    pub attributes: &'static [&'static str],
}

impl DatabaseLifecycle for StoreTableClient<'_> {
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

impl DatabaseClient for StoreTableClient<'_> {
    type Attribute = Pool;

    fn attribute(&self, name: &str) -> Result<Option<Attribute<Pool>>, Infallible> {
        if !self.attributes.contains(&name) {
            return Ok(None);
        }
        Ok(self.store.pool.clone().map(Attribute::Model))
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
