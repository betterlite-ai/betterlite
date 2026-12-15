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
    pub(super) fn matches_name(&self, name: &str) -> bool {
        if self.name == name {
            return true;
        }
        let previous = self
            .slot
            .previous
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.slot
            .current
            .get()
            .unwrap_or(&previous)
            .iter()
            .any(|callback| callback.base.settings.guardrail_name.as_deref() == Some(name))
    }

    pub(in crate::guardrail_dispatch) async fn resolve(self) -> Callbacks {
        if let Some(ready) = self.slot.current.get() {
            return ready.clone();
        }
        // Publish the entire group together, including the fallback for a rejected revision.
        let result = self
            .slot
            .current
            .get_or_try_init(|| self.slot.initialize(&self.name, self.builds))
            .await;
        let Ok(ready) = result else {
            return Vec::new();
        };
        self.slot
            .previous
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        ready.clone()
    }
}

impl Slot {
    async fn initialize(
        &self,
        name: &str,
        builds: Vec<BuildCallback<'_>>,
    ) -> Result<Callbacks, DispatchError> {
        let mut callbacks = Vec::with_capacity(builds.len());
        for build in builds {
            let error = match build.await {
                Ok(callback) => {
                    callbacks.push(callback);
                    continue;
                }
                Err(error) => error,
            };
            tracing::error!(guardrail = %name, %error, "guardrail initialization failed");
            let previous = self.previous.lock().unwrap_or_else(PoisonError::into_inner);
            // A first build may have raced the lifespan installing the embedder.
            if previous.is_empty() {
                return Err(error);
            }
            return Ok(previous.clone());
        }
        Ok(callbacks)
    }
}
