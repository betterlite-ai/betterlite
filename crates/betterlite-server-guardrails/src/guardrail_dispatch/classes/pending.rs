use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use super::super::callback::LiveCallback;
use super::super::error::DispatchError;

type Callbacks = Vec<Arc<LiveCallback>>;
pub(in crate::guardrail_dispatch) type BuildCallback<'ports> =
    BoxFuture<'ports, Result<Arc<LiveCallback>, DispatchError>>;

pub(in crate::guardrail_dispatch) struct Slot {
    pub(in crate::guardrail_dispatch) current: OnceCell<Callbacks>,
    pub(in crate::guardrail_dispatch) previous: Mutex<Callbacks>,
}

pub(in crate::guardrail_dispatch) struct Pending<'ports> {
    pub(in crate::guardrail_dispatch) name: String,
    pub(in crate::guardrail_dispatch) slot: Arc<Slot>,
    pub(in crate::guardrail_dispatch) builds: Vec<BuildCallback<'ports>>,
}

impl Pending<'_> {
    pub(in crate::guardrail_dispatch) async fn resolve(self) -> Callbacks {
        if let Some(ready) = self.slot.current.get() {
            return ready.clone();
        }
        // Presidio's primary and output hooks must become visible in the same generation.
        let result = self
            .slot
            .current
            .get_or_try_init(|| async move {
                let mut callbacks = Vec::with_capacity(self.builds.len());
                for build in self.builds {
                    callbacks.push(build.await?);
                }
                Ok::<_, DispatchError>(callbacks)
            })
            .await;
        match result {
            Ok(ready) => {
                self.slot
                    .previous
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
                ready.clone()
            }
            Err(error) => {
                tracing::error!(guardrail = %self.name, %error, "guardrail initialization failed");
                // A concurrent retry may have published a new set and cleared the fallback.
                let previous = self
                    .slot
                    .previous
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                self.slot.current.get().unwrap_or(&previous).clone()
            }
        }
    }
}
