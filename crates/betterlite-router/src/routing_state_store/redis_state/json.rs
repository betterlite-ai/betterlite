use serde::de::DeserializeOwned;

use super::super::error::StateStoreError;
use super::RedisState;
use super::codec::{Expiry, reply_bytes, set_command};

pub(crate) async fn write_json(
    state: &RedisState,
    namespaced: &str,
    bytes: &[u8],
    ttl: i64,
) -> Result<(), StateStoreError> {
    let client = state.transport.async_client().await?;
    let command = set_command(namespaced, bytes, Expiry::Seconds(ttl));
    client
        .query::<redis::Value>(&command)
        .await
        .map_err(|source| StateStoreError::Redis {
            operation: "async_set_cache",
            source,
        })?;
    Ok(())
}

pub(crate) async fn read_json_batch<T>(
    state: &RedisState,
    namespaced: &[String],
) -> Result<Vec<Option<T>>, StateStoreError>
where
    T: DeserializeOwned,
{
    let replies = state.transport.async_mget(namespaced).await?;
    let mut values = Vec::with_capacity(replies.len());
    for (key, reply) in namespaced.iter().zip(replies) {
        let Some(bytes) = reply_bytes("async_batch_get_cache", reply)? else {
            values.push(None);
            continue;
        };
        match serde_json::from_slice::<T>(&bytes) {
            Ok(value) => values.push(Some(value)),
            Err(error) => {
                tracing::warn!(
                    key = key.as_str(),
                    %error,
                    "a shared routing state entry could not be decoded"
                );
                values.push(None);
            }
        }
    }
    Ok(values)
}
