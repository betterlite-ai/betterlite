pub mod commands;
pub mod connection_info;
pub mod credentials;
pub mod open;
pub mod pipeline;
pub mod plans;
pub mod sentinel;
pub mod tls;

pub(crate) mod tests;

use std::time::Duration;

use redis::Value::{Array, Int};
use redis::aio::ConnectionManager;
use redis::aio::{ConnectionLike, MultiplexedConnection as Connection};
use redis::cluster::ClusterClient;
use redis::cluster_async::{ClusterConnection as Driver, Connect};
use redis::{Arg, AsyncConnectionConfig, IntoConnectionInfo, Pipeline, RedisFuture, Value};
use redis::{Client, Cmd, FromRedisValue};
use tokio::task::JoinError;

use self::credentials::{RedisCredentialError, SourceProvider};
use self::sentinel::SentinelConnection;

pub type ClusterConnection = Driver<Discovery>;

pub struct LiveClientFactory {
    credentials: Option<SourceProvider>,
}

#[derive(Clone)]
pub enum LiveAsyncClient {
    Standalone(ConnectionManager),
    Cluster(ClusterConnection),
    Sentinel(SentinelConnection),
}

impl LiveAsyncClient {
    pub async fn query<T>(&self, command: &Cmd) -> Result<T, LiveClientError>
    where
        T: FromRedisValue,
    {
        match self {
            Self::Standalone(manager) => {
                let mut connection = manager.clone();
                Ok(command.query_async(&mut connection).await?)
            }
            Self::Cluster(cluster) => {
                let mut connection = cluster.clone();
                Ok(command.query_async(&mut connection).await?)
            }
            Self::Sentinel(sentinel) => sentinel.query(command).await,
        }
    }
}

#[derive(Clone)]
pub struct LiveEndpoint {
    pub target: LiveTarget,
    pub connect_timeout: Duration,
    pub response_timeout: Duration,
}

#[derive(Clone)]
pub enum LiveTarget {
    Standalone(Box<Client>),
    Cluster(Box<ClusterClient>),
}

#[derive(Debug, thiserror::Error)]
pub enum LiveClientError {
    #[error(transparent)]
    Redis(#[from] redis::RedisError),
    #[error("the redis setting '{field}' is invalid")]
    InvalidSetting { field: &'static str },
    #[error("a redis credential provider is configured but no credential source was injected")]
    CredentialSourceMissing,
    #[error(transparent)]
    Credential(#[from] RedisCredentialError),
    #[error("the TLS file for '{key}' could not be read")]
    TlsFile { key: &'static str },
    #[error("no sentinel monitor knows the master for service '{service_name}'")]
    NoSentinelMaster { service_name: String },
    #[error("the redis connection task failed")]
    Join(#[from] JoinError),
}

// Reserve a driver-local route outside Redis's key space so sorting the ranges preserves the first advertised primary.
pub(crate) const DEFAULT_ROUTE: u16 = 0x4000;

#[derive(Clone)]
pub struct Discovery(Connection);

impl Connect for Discovery {
    fn connect_with_config<'io, T>(info: T, config: AsyncConnectionConfig) -> RedisFuture<'io, Self>
    where
        T: IntoConnectionInfo + Send + 'io,
    {
        let opening = Connection::connect_with_config(info, config);
        Box::pin(async move { opening.await.map(Self) })
    }
}

impl ConnectionLike for Discovery {
    fn req_packed_command<'io>(&'io mut self, cmd: &'io Cmd) -> RedisFuture<'io, Value> {
        let response = self.0.req_packed_command(cmd);
        let args = [b"CLUSTER".as_slice(), b"SLOTS"].map(Arg::Simple);
        if !cmd.args_iter().eq(args) {
            return response;
        }
        Box::pin(async move {
            let mut reply = response.await?;
            if let Array(slots) = &mut reply
                && let Some([Int(_), Int(_), owner, ..]) =
                    slots.first().and_then(Value::as_sequence)
            {
                let route = Int(i64::from(DEFAULT_ROUTE));
                slots.push(Array(vec![route.clone(), route, owner.clone()]));
            }
            Ok(reply)
        })
    }

    fn req_packed_commands<'io>(
        &'io mut self,
        pipeline: &'io Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'io, Vec<Value>> {
        self.0.req_packed_commands(pipeline, offset, count)
    }

    fn get_db(&self) -> i64 {
        self.0.get_db()
    }
}
