use std::future::Future;
use std::iter::repeat_with;
use std::pin::Pin;

use crate::routing_state_store::RoutingStateStore;
use crate::routing_state_store::error::{Observed, StateStoreError, StoreWarning};
use crate::routing_value_store::{RouteKey, RouteValue, StoreRead};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadWarning {
    Unavailable,
    CircuitOpen,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchRead<V> {
    pub values: Vec<Option<V>>,
    pub warning: Option<ReadWarning>,
}

pub type BatchReadFuture<'store, V> = Pin<Box<dyn Future<Output = BatchRead<V>> + Send + 'store>>;

pub trait BatchReadStore {
    type Value: Clone + PartialEq + Send + Sync;

    fn batch_read<'store>(
        &'store self,
        keys: &'store [RouteKey],
    ) -> BatchReadFuture<'store, Self::Value>;
}

impl BatchReadStore for RoutingStateStore {
    type Value = RouteValue;

    fn batch_read<'store>(
        &'store self,
        keys: &'store [RouteKey],
    ) -> BatchReadFuture<'store, RouteValue> {
        Box::pin(async move {
            let outcome: Result<Observed<Vec<Option<RouteValue>>>, StateStoreError> =
                self.batch_get(keys).await.map(|observed| Observed {
                    value: observed
                        .value
                        .into_iter()
                        .map(|read| match read {
                            StoreRead::Missing => None,
                            StoreRead::Value(stored) => Some(stored),
                        })
                        .collect(),
                    warning: observed.warning,
                });
            batch_read_outcome(keys.len(), outcome)
        })
    }
}

// one shared read outcome over any value type: a breaker event on a completed read means its half-open probe succeeded, so its values are usable
pub(crate) fn batch_read_outcome<V>(
    key_count: usize,
    outcome: Result<Observed<Vec<Option<V>>>, StateStoreError>,
) -> BatchRead<V> {
    match outcome {
        Ok(Observed { value, warning }) => BatchRead {
            values: value,
            warning: match warning {
                Some(StoreWarning::Unavailable { .. }) => Some(ReadWarning::Unavailable),
                Some(StoreWarning::Breaker(_)) | None => None,
            },
        },
        Err(error) => BatchRead {
            values: repeat_with(|| None).take(key_count).collect(),
            warning: Some(if matches!(error, StateStoreError::CircuitOpen { .. }) {
                ReadWarning::CircuitOpen
            } else {
                ReadWarning::Unavailable
            }),
        },
    }
}
