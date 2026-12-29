use tokio::time::error::Elapsed;

use crate::redis_client_factories::error::FactoryError;
use crate::redis_live_client::LiveClientError;

#[derive(Debug, thiserror::Error)]
#[error("Redis async client settings could not be resolved")]
pub struct InitializationError;

#[derive(Debug, thiserror::Error)]
pub enum ClientReuseError {
    #[error("{0}")]
    Initialization(#[from] InitializationError),
    #[error(transparent)]
    Live(#[from] LiveClientError),
    #[error(transparent)]
    Factory(#[from] FactoryError),
    #[error(
        "cannot derive a pub/sub client: redis cluster has no default node and no startup nodes"
    )]
    NoPubSubNode,
    #[error("redis cluster connections do not carry a pub/sub client")]
    ClusterPubSub,
    #[error("the redis connection could not be established in time")]
    Timeout(#[from] Elapsed),
}

pub(super) fn needs_reconnect(error: &redis::RedisError) -> bool {
    match error.code().unwrap_or_default() {
        "NOAUTH" | "WRONGPASS" | "LOADING" => true,
        "ERR" => matches!(
            error.detail().unwrap_or_default(),
            "max number of clients reached"
                | "invalid password"
                | "Client sent AUTH, but no password is set"
                | "AUTH <password> called without any password configured for the default user. Are you sure your configuration is correct?"
                | "problem with LDAP service"
        ),
        _ => error.is_io_error(),
    }
}
