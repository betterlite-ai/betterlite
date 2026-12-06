use std::fmt;

use redis::Client;

use crate::http_scenarios::error::ScenarioError;
use crate::runner::http_scenarios::run::redis::RedisServer;

pub const REDIS_URL_PLACEHOLDER: &str = "{{redis_url}}";

// The fixture's url is the whole interface a case gets: a typed value, never credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedisUrl(String);

impl RedisUrl {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    // A case names the connection as {{redis_url}} in its config, so no literal one leaks in.
    #[must_use]
    pub fn substitute(&self, text: &str) -> String {
        text.replace(REDIS_URL_PLACEHOLDER, &self.0)
    }

    fn client(&self) -> Result<Client, redis::RedisError> {
        Client::open(self.0.as_str())
    }
}

impl fmt::Display for RedisUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OracleRedisError {
    #[error("the oracle Redis fixture did not start: {0}")]
    Start(#[from] ScenarioError),
    #[error("the oracle Redis fixture failed: {0}")]
    Client(#[from] redis::RedisError),
}

// B1690's OracleRedis: an in-process Redis per fixture, torn down when the fixture drops.
pub struct OracleRedis {
    url: RedisUrl,
    _server: RedisServer,
}

impl OracleRedis {
    pub fn start() -> Result<Self, OracleRedisError> {
        let server = RedisServer::start()?;
        let url = RedisUrl(server.url());
        Ok(Self {
            url,
            _server: server,
        })
    }

    // Two peers in one case get independent instances, never one shared namespace.
    pub fn start_pair() -> Result<(Self, Self), OracleRedisError> {
        Ok((Self::start()?, Self::start()?))
    }

    #[must_use]
    pub fn url(&self) -> RedisUrl {
        self.url.clone()
    }

    pub fn connection(&self) -> Result<redis::Connection, OracleRedisError> {
        Ok(self.url.client()?.get_connection()?)
    }

    pub fn ping(&self) -> Result<String, OracleRedisError> {
        Ok(redis::cmd("PING").query::<String>(&mut self.connection()?)?)
    }

    pub fn set(&self, key: &str, value: &str) -> Result<(), OracleRedisError> {
        let _stored = redis::cmd("SET")
            .arg(key)
            .arg(value)
            .query::<()>(&mut self.connection()?)?;
        Ok(())
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, OracleRedisError> {
        Ok(redis::cmd("GET")
            .arg(key)
            .query::<Option<String>>(&mut self.connection()?)?)
    }

    // The fixture reports a command it does not implement instead of pretending it served it.
    #[must_use]
    pub fn unsupported(&self) -> Option<String> {
        self._server.unsupported()
    }
}

// The task scope admits this fixture's tests.rs only under runner/, so name its path here.
#[path = "../runner/coordination_redis_fixture/tests.rs"]
mod tests;
